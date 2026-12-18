//! The pose-independent Verify lifecycle — one family-free operation over a
//! pool key and an optional snapshot block.
//!
//! `quarantine → seed verify → drain + pin → post-drain verify → live` is one
//! machine ([`crate::bot_core::run_verify_lifecycle`]) over one [`PoolLookup`],
//! and the *policy* around entering it — the at-most-once claim, the
//! verify-duty decision, the durable verified-pool fact, and the bounded retry
//! of transient failures — is the capability's, not the session driver's. It is
//! not a pump property: a process that never subscribes still verifies pools.
//!
//! The duty decision is the ONE answer to "does this call owe work": only a
//! durable `Verified` fact over an entry that is already `Live` may skip, so a
//! registered entry that is not `Live` is verified again — ADR-022's tripwire
//! that a `Tracked` pool is always verified.
//!
//! So the provider, the `StateView` address, and the retry policy are
//! CONSTRUCTION values (one [`VerifyLifecycleConfig`], installed once), and the
//! interface is one operation: [`VerifyLifecycle::run`]. There is no `_sync` /
//! `_with_retry` verb lattice and no per-family key argument — the key is a
//! value and the retry lives inside the one body, so a rule learned here holds
//! for V3 and V4 callers alike (ADR-022 D1/D3, ADR-093 D4).

use std::sync::Arc;

use alloy::primitives::Address;
use parking_lot::Mutex;
use tracing::Instrument as _;

use degenbot_core::errors::ProviderError;
use degenbot_core::{diag, op_warn};
use degenbot_rpc::provider::AlloyProvider;
use degenbot_substrate::state_lock::LockSite;
use degenbot_substrate::state_lock::StateLock;
use degenbot_substrate::{BotState, PoolLookup, RegistrationLifecycle};

use super::registration_ledger::{PreBuildIdentity, RefusalKind, RegistrationLedgerHandle};
use super::registration_lifecycle::LifecycleOutcome;
use super::verification_retry::{retry_verification_call, RetryPolicy};
use super::verify_claims::PoolVerifications;

/// The three construction values the lifecycle enters with.
///
/// They are configuration, never a per-call argument: a caller cannot re-point
/// a live lifecycle's provider between two attempts, so a retry re-verifies
/// against the same chain view the first attempt used.
#[derive(Clone)]
pub struct VerifyLifecycleConfig {
    /// The bot's ONE RPC provider (ADR-022 D3). `None` fails a tracked pool fast
    /// with the missing-provider precondition; sparse pools never need one.
    pub provider: Option<AlloyProvider>,
    /// The V4 `StateView` contract address the deployment resolved.
    pub state_view: Option<Address>,
    /// The bounded retry policy for transient failures.
    pub retry: RetryPolicy,
}

impl Default for VerifyLifecycleConfig {
    fn default() -> Self {
        Self {
            provider: None,
            state_view: None,
            retry: RetryPolicy::verification_default(),
        }
    }
}

/// What one call owes the pool it names.
///
/// The ONE verify-duty decision. The registered entry's own lifecycle and the
/// durable pool standing answer together; neither is an authority alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VerifyDuty {
    /// The key names no registered pool: nothing to verify and nothing to
    /// promote, so no fact is recorded and a later registration still owes it.
    NotOwed,
    /// A `Live` entry whose lifecycle already completed: the durable fact
    /// excuses the work that entry already paid for.
    AlreadyVerified,
    /// A registered entry that is not `Live`, or a `Live` one with no durable
    /// fact yet: the verification is owed, whatever an earlier registration
    /// settled.
    Owed,
}

/// The one owner of the verify lifecycle's policy: the claim window, the
/// durable verified-pool standing it settles in the shared store, and the
/// bounded retry.
pub struct VerifyLifecycle {
    /// The shared state owner the machine runs over.
    core: Arc<StateLock<BotState>>,
    /// The construction values (see [`VerifyLifecycleConfig`]).
    config: Mutex<VerifyLifecycleConfig>,
    /// The at-most-once claim window plus the completed-lifecycle standing.
    verifications: PoolVerifications<RefusalKind>,
    /// Test-only scripted attempt outcomes: each attempt pops one, and an empty
    /// script runs the real lifecycle.
    #[cfg(test)]
    script: Mutex<Vec<Result<LifecycleOutcome, RefusalKind>>>,
}

impl VerifyLifecycle {
    /// A lifecycle over the shared state owner and the shared standings store.
    #[must_use]
    pub fn new(
        core: Arc<StateLock<BotState>>,
        config: VerifyLifecycleConfig,
        ledgers: RegistrationLedgerHandle,
    ) -> Self {
        Self {
            core,
            config: Mutex::new(config),
            verifications: PoolVerifications::new(ledgers),
            #[cfg(test)]
            script: Mutex::new(Vec::new()),
        }
    }

    /// The standings store this lifecycle settles completed pools in.
    ///
    /// Admission holds the same handle, so the pool a verify completed is the
    /// pool admission observes as verified.
    #[must_use]
    pub fn ledger(&self) -> RegistrationLedgerHandle {
        self.verifications.ledger()
    }

    /// Install the construction values — the one configuration door.
    pub fn configure(&self, config: VerifyLifecycleConfig) {
        *self.config.lock() = config;
    }

    /// The construction values in force (for a caller merging one field).
    #[must_use]
    pub fn config(&self) -> VerifyLifecycleConfig {
        self.config.lock().clone()
    }

    /// How many claim windows are live (the at-most-once witness).
    #[must_use]
    pub fn live_claim_count(&self) -> usize {
        self.verifications.live_claim_count()
    }

    /// Run one pool's verify lifecycle: at most once per live claim window, and
    /// only while the pool owes it, under the configured bounded retry.
    ///
    /// The claim is keyed by the same identity the registration ledger memos on
    /// ([`PreBuildIdentity`]), so an admission ledger and this claim table share
    /// one fact instead of three private string formats. Whether this call owes
    /// any work is [`Self::verify_duty`]'s answer, and THAT (never the durable
    /// standing alone) is what decides a skip — see [`VerifyDuty`] for the
    /// precedence.
    ///
    /// The retry runs INSIDE the claim window: concurrent callers share one
    /// attempt sequence and its final outcome, and a failed sequence releases
    /// the window so a later caller retries.
    ///
    /// # Returns
    ///
    /// [`LifecycleOutcome::Completed`] when the lifecycle finished (a verified
    /// `Tracked` pool, a `Sparse` pool that owed no verification, or a
    /// `Verified` fact over an entry that is already `Live` — the only outcomes
    /// that settle the durable verified-pool fact),
    /// [`LifecycleOutcome::Deferred`] when the post-drain pin was incomplete (the
    /// pool is parked with its verification still owed), or
    /// [`LifecycleOutcome::NotOwed`] when the key names no registered pool.
    /// Neither of the last two records a fact, and both stay retriable.
    ///
    /// # Errors
    ///
    /// The lifecycle's [`RefusalKind`]: a fatal one immediately (a mismatch is
    /// the tripwire, never retried), a transient one once the policy is
    /// exhausted.
    pub async fn run(
        &self,
        key: PoolLookup,
        snapshot_block: Option<u64>,
    ) -> Result<LifecycleOutcome, RefusalKind> {
        let claim_key = claim_key(key);
        match self.verify_duty(key, &claim_key) {
            VerifyDuty::NotOwed => return Ok(LifecycleOutcome::NotOwed),
            VerifyDuty::AlreadyVerified => return Ok(LifecycleOutcome::Completed),
            VerifyDuty::Owed => {}
        }
        let config = self.config.lock().clone();
        self.verifications
            .run_exclusive(&claim_key, || async move {
                let span = tracing::info_span!(
                    "degenbot.pool.verify_lifecycle",
                    pool.version = key.family().tag(),
                    pool.address = %key,
                );
                let result = retry_verification_call(&config.retry, |_attempt| {
                    #[cfg(test)]
                    let scripted = self.script.lock().pop();
                    let provider = config.provider.clone();
                    let core = Arc::clone(&self.core);
                    async move {
                        #[cfg(test)]
                        if let Some(scripted) = scripted {
                            return scripted;
                        }
                        crate::bot_core::run_registration_lifecycle(
                            &core,
                            provider.as_ref(),
                            key,
                            snapshot_block,
                        )
                        .await
                    }
                })
                .instrument(span)
                .await;
                match &result {
                    Ok(LifecycleOutcome::Completed) => {
                        diag!(domain = pump, version = %key.family().tag(), pool = %key, "registration verify-lifecycle complete");
                    }
                    Ok(LifecycleOutcome::Deferred) => {
                        diag!(domain = pump, version = %key.family().tag(), pool = %key, "registration verify-lifecycle deferred: the drain was incomplete, so the pool is parked and stays retriable");
                    }
                    Ok(LifecycleOutcome::NotOwed) => {
                        diag!(domain = pump, version = %key.family().tag(), pool = %key, "registration verify-lifecycle verified nothing: the key names no registered tracked pool, so nothing is promoted or recorded");
                    }
                    Err(_) => {
                        op_warn!(domain = pump, version = %key.family().tag(), pool = %key, "registration verify-lifecycle FAILED");
                    }
                }
                result
            })
            .await
    }

    /// The ONE verify-duty decision.
    ///
    /// Registration generations, not the durable standing alone, decide the
    /// work: a `Verified` fact excuses a pool only while its registered entry is
    /// already `Live`, so a quarantined (or verification-deferred) replacement
    /// entry is verified again (ADR-022's state tripwire: a Tracked pool is
    /// always verified). An absent entry answers `NotOwed` even when the
    /// standing outlives it — unregistering a pool retracts no fact, and a fact
    /// alone is never a registration.
    fn verify_duty(&self, key: PoolLookup, claim_key: &PreBuildIdentity) -> VerifyDuty {
        let registered = {
            let state = self.core.read_at(LockSite::Registration);
            key.lifecycle(&state)
        };
        match registered {
            None => VerifyDuty::NotOwed,
            Some(RegistrationLifecycle::Live) if self.verifications.is_verified(claim_key) => {
                VerifyDuty::AlreadyVerified
            }
            Some(_) => VerifyDuty::Owed,
        }
    }

    /// Script the next attempt outcomes: each attempt pops one entry, and an
    /// empty script runs the real lifecycle. The seam a suite needs to observe
    /// the retry bound, the fatal-vs-transient split, and a deferred answer
    /// without a live node.
    #[cfg(test)]
    pub(crate) fn script_attempts_for_test(
        &self,
        attempts: Vec<Result<LifecycleOutcome, RefusalKind>>,
    ) {
        // Attempts answer in the order the caller scripted them (the pop reads
        // the tail).
        *self.script.lock() = attempts.into_iter().rev().collect();
    }

    /// How many scripted attempts are still unconsumed.
    #[cfg(test)]
    pub(crate) fn remaining_script_for_test(&self) -> usize {
        self.script.lock().len()
    }
}

/// Build the bot's ONE verify provider from a node endpoint (ADR-022 D3).
///
/// The one home of "make a provider for verification": the session boot and
/// every verify-home configuration call it, so a provider cannot be built two
/// different ways. A construction failure is the CALLER's to refuse at once
/// (`Result`, never a swallowed `Option`): a refused URL/transport — an
/// unsupported scheme, a malformed URL, or a WS/IPC connect that failed at
/// build time — fails the configuration door loudly instead of leaving the
/// verify home silently unconfigured, where the tracked pool would only later
/// trip the missing-provider precondition. Construction is not a liveness
/// verdict: the HTTP transport is lazy (it dials on the first call), so a
/// successful construction says nothing about whether the endpoint answers,
/// and a valid-but-unresponsive endpoint is not a construction failure.
///
/// # Errors
///
/// The transport's own [`ProviderError`] when construction refuses the
/// URL/transport: an unsupported scheme, a malformed URL, or a WS/IPC connect
/// that failed at build time (HTTP construction dials nothing).
pub async fn build_verify_provider(rpc_url: &str) -> Result<AlloyProvider, ProviderError> {
    AlloyProvider::new(rpc_url, degenbot_rpc::provider::DEFAULT_MAX_RETRIES).await
}

/// The claim key for a pool key: the identity the ledger memos on.
fn claim_key(key: PoolLookup) -> PreBuildIdentity {
    match key {
        PoolLookup::Address(address) => PreBuildIdentity::Address(address),
        PoolLookup::V4 {
            pool_manager,
            pool_id,
        } => PreBuildIdentity::V4 {
            pool_manager,
            pool_id,
        },
    }
}

#[expect(clippy::expect_used)]
#[cfg(test)]
mod tests {
    use super::*;
    use crate::bot_core::registration_ledger::{
        PoolStanding, RegistrationOutcome, RegistrationPhase, Settlement, UnregistrableRecord,
        VerifyOrigin,
    };
    use alloy::primitives::{U128, U256};
    use degenbot_pools::{
        PoolTickCoverage, RegisterV3PoolParams, RegisterV4PoolParams, RegistrationLifecycle,
        TickInfo, V4PoolKey,
    };
    use hashbrown::HashMap;

    const SNAPSHOT: u64 = 42;

    fn lifecycle() -> VerifyLifecycle {
        VerifyLifecycle::new(
            Arc::new(StateLock::new(BotState::new())),
            VerifyLifecycleConfig {
                provider: None,
                state_view: None,
                retry: policy(3),
            },
            RegistrationLedgerHandle::new(),
        )
    }

    /// A lifecycle whose provider answers nothing: an empty tick map verifies
    /// with no on-chain read, so a Tracked registration can run the whole
    /// ladder offline.
    fn lifecycle_with_mock_provider() -> VerifyLifecycle {
        lifecycle_with_attempts(3)
    }

    /// [`Self::lifecycle_with_mock_provider`] bounded to `max_attempts`
    /// attempts, so a scripted attempt is the only one a call can spend.
    fn lifecycle_with_attempts(max_attempts: u32) -> VerifyLifecycle {
        VerifyLifecycle::new(
            Arc::new(StateLock::new(BotState::new())),
            VerifyLifecycleConfig {
                provider: Some(mock_provider()),
                state_view: None,
                retry: policy(max_attempts),
            },
            RegistrationLedgerHandle::new(),
        )
    }

    fn mock_provider() -> AlloyProvider {
        use alloy::network::Ethereum as NetEth;
        use alloy::providers::{Provider, ProviderBuilder};
        use alloy::rpc::client::ClientBuilder;
        use alloy::transports::mock::{Asserter, MockTransport};

        let client = ClientBuilder::default().transport(MockTransport::new(Asserter::new()), true);
        let dyn_provider = ProviderBuilder::new().connect_client(client).erased();
        AlloyProvider::from_provider(Arc::new(dyn_provider) as Arc<dyn Provider<NetEth>>)
    }

    /// The registered entry's own registration lifecycle (what the verify-duty
    /// decision reads, observed through the same key-shaped projection).
    fn entry_lifecycle(
        core: &StateLock<BotState>,
        key: PoolLookup,
    ) -> Option<RegistrationLifecycle> {
        key.lifecycle(&core.read_at(LockSite::Registration))
    }

    fn policy(max_attempts: u32) -> RetryPolicy {
        RetryPolicy {
            max_attempts,
            base_delay: 0.0,
            max_delay: 0.0,
            jitter: 0.0,
        }
    }

    /// A transient verify failure: a per-call transport refusal.
    fn transient() -> RefusalKind {
        RefusalKind::verify_failed(
            RegistrationPhase::Verify,
            false,
            VerifyOrigin::Transport,
            "transport blip".to_owned(),
        )
    }

    /// A fatal verify failure: the on-chain divergence tripwire.
    fn mismatch() -> RefusalKind {
        RefusalKind::verify_failed(
            RegistrationPhase::Verify,
            true,
            VerifyOrigin::Mismatch,
            "snapshot mismatch".to_owned(),
        )
    }

    /// Register a V3 pool at `address` with `coverage`; a Tracked pool starts
    /// with one initialized tick.
    fn register_v3(
        core: &StateLock<BotState>,
        address: Address,
        coverage: PoolTickCoverage,
    ) -> u64 {
        let mut tick_data = HashMap::new();
        if coverage == PoolTickCoverage::Tracked {
            tick_data.insert(
                60,
                TickInfo {
                    liquidity_gross: U128::from(100),
                    liquidity_net: 100i128,
                    block: 0,
                },
            );
        }
        register_v3_with(core, address, coverage, tick_data)
    }

    /// Register a V3 pool at `address` with `coverage` and `tick_data`.
    fn register_v3_with(
        core: &StateLock<BotState>,
        address: Address,
        coverage: PoolTickCoverage,
        tick_data: HashMap<i32, TickInfo>,
    ) -> u64 {
        core.write_at(LockSite::Registration)
            .register_v3_pool(&RegisterV3PoolParams {
                address,
                token0: Address::ZERO,
                token1: Address::from([1u8; 20]),
                fee: 3000,
                tick_spacing: 60,
                factory: Address::ZERO,
                sqrt_price_x96: U256::from(1u128) << 96,
                liquidity: 1_000_000,
                tick: 0,
                tick_data,
                update_block: 0,
                tick_data_block: None,
                coverage,
                fetcher: None,
                ..Default::default()
            })
            .expect("test setup: V3 registration")
    }

    /// Register a Sparse V4 pool under `(pool_manager, pool_id)`.
    fn register_v4(core: &StateLock<BotState>, pool_manager: Address, pool_id: [u8; 32]) -> u64 {
        core.write_at(LockSite::Registration)
            .register_v4_pool(&RegisterV4PoolParams {
                pool_manager,
                pool_id,
                pool_key: V4PoolKey {
                    currency0: Address::ZERO,
                    currency1: Address::from([1u8; 20]),
                    fee: 500,
                    tick_spacing: 10,
                    hooks: Address::ZERO,
                },
                state_view: Address::ZERO,
                protocol_fee: 0,
                sqrt_price_x96: U256::from(1u128) << 96,
                liquidity: 1_000_000,
                tick: 0,
                tick_data: HashMap::new(),
                update_block: 0,
                tick_data_block: None,
                coverage: PoolTickCoverage::Sparse,
                fetcher: None,
                known_bitmap_words: Vec::new(),
            })
            .expect("test setup: V4 registration")
    }

    /// A sparse pool completes with no provider and no verify RPC: it is Live
    /// the moment it is registered, and the lifecycle records that as the fact.
    #[tokio::test]
    async fn a_sparse_pool_completes_without_a_provider() {
        let lifecycle = lifecycle();
        let address = Address::from([0x11u8; 20]);
        register_v3(&lifecycle.core, address, PoolTickCoverage::Sparse);

        lifecycle
            .run(PoolLookup::from_address(address), Some(SNAPSHOT))
            .await
            .expect("a sparse pool verifies without a provider");
        assert!(lifecycle
            .ledger()
            .pool_verified(&PreBuildIdentity::Address(address)));
        assert_eq!(lifecycle.ledger().verified_pool_count(), 1);
        assert_eq!(
            lifecycle.live_claim_count(),
            0,
            "the claim window released on settlement"
        );
    }

    /// Preservation: a durable `Verified` fact over an entry that is already
    /// `Live` is the one skip. The second run answers `Completed` without
    /// consuming a scripted attempt, so no work was spent.
    #[tokio::test]
    async fn a_verified_live_pool_answers_completed_without_work() {
        let lifecycle = lifecycle();
        let address = Address::from([0x12u8; 20]);
        let key = PoolLookup::from_address(address);
        register_v3(&lifecycle.core, address, PoolTickCoverage::Sparse);
        lifecycle
            .run(key, Some(SNAPSHOT))
            .await
            .expect("first lifecycle");
        assert_eq!(
            entry_lifecycle(&lifecycle.core, key),
            Some(RegistrationLifecycle::Live)
        );

        lifecycle.script_attempts_for_test(vec![Err(transient())]);
        let outcome = lifecycle
            .run(key, Some(SNAPSHOT))
            .await
            .expect("a verified Live pool is not re-verified");
        assert_eq!(outcome, LifecycleOutcome::Completed);
        assert_eq!(
            lifecycle.remaining_script_for_test(),
            1,
            "the skip spent no attempt"
        );
        assert_eq!(lifecycle.ledger().verified_pool_count(), 1);
    }

    /// The duty precedence: a durable `Verified` standing never short-circuits a
    /// registered entry that is not `Live`. The replacement entry owes its
    /// verification, so the attempt runs (the scripted failure is returned) and
    /// no new fact is recorded by it.
    #[tokio::test]
    async fn a_verified_standing_never_short_circuits_a_non_live_entry() {
        let lifecycle = lifecycle_with_attempts(1);
        let address = Address::from([0x1cu8; 20]);
        let key = PoolLookup::from_address(address);
        let identity = PreBuildIdentity::Address(address);
        register_v3(&lifecycle.core, address, PoolTickCoverage::Sparse);
        lifecycle
            .run(key, Some(SNAPSHOT))
            .await
            .expect("first lifecycle");

        lifecycle
            .core
            .write_at(LockSite::Registration)
            .unregister_pool(key);
        register_v3(&lifecycle.core, address, PoolTickCoverage::Tracked);
        assert_eq!(
            lifecycle.verify_duty(key, &identity),
            VerifyDuty::Owed,
            "a quarantined replacement entry always owes its verification"
        );

        lifecycle.script_attempts_for_test(vec![Err(transient())]);
        let err = lifecycle
            .run(key, Some(SNAPSHOT))
            .await
            .expect_err("the owed verification ran and failed");
        assert_eq!(err, transient());
        assert_eq!(
            lifecycle.remaining_script_for_test(),
            0,
            "the attempt proves the lifecycle body ran"
        );
    }

    /// Precedence, stated: an absent entry answers `NotOwed` even while a
    /// durable `Verified` standing outlives it. Nothing is registered, so
    /// nothing is verified and nothing is recorded.
    #[tokio::test]
    async fn verified_with_absent_entry_answers_not_owed() {
        let lifecycle = lifecycle();
        let address = Address::from([0x1du8; 20]);
        let key = PoolLookup::from_address(address);
        let identity = PreBuildIdentity::Address(address);
        register_v3(&lifecycle.core, address, PoolTickCoverage::Sparse);
        lifecycle
            .run(key, Some(SNAPSHOT))
            .await
            .expect("first lifecycle");
        assert!(lifecycle.ledger().pool_verified(&identity));

        lifecycle
            .core
            .write_at(LockSite::Registration)
            .unregister_pool(key);
        assert_eq!(lifecycle.verify_duty(key, &identity), VerifyDuty::NotOwed);

        lifecycle.script_attempts_for_test(vec![Err(transient())]);
        let outcome = lifecycle
            .run(key, Some(SNAPSHOT))
            .await
            .expect("an absent entry is a no-op, not a refusal");
        assert_eq!(outcome, LifecycleOutcome::NotOwed);
        assert_eq!(
            lifecycle.remaining_script_for_test(),
            1,
            "an absent entry spends no attempt"
        );
        assert_eq!(
            lifecycle.ledger().verified_pool_count(),
            1,
            "the standing survives the unregistration; it is not a new fact"
        );
    }

    /// ADR-022's state tripwire: a Tracked pool is always verified. A durable
    /// `Verified` standing excuses work only for the entry that earned it, so a
    /// re-registration of the same key — a fresh quarantined entry — owes its
    /// verification and must be promoted by it.
    #[tokio::test]
    async fn re_registered_tracked_pool_after_unregister_is_verified_again() {
        let lifecycle = lifecycle_with_mock_provider();
        let address = Address::from([0x1bu8; 20]);
        let key = PoolLookup::from_address(address);
        register_v3(&lifecycle.core, address, PoolTickCoverage::Sparse);
        lifecycle
            .run(key, Some(SNAPSHOT))
            .await
            .expect("a sparse pool owes no verification work");
        assert_eq!(
            entry_lifecycle(&lifecycle.core, key),
            Some(RegistrationLifecycle::Live)
        );
        assert!(lifecycle
            .ledger()
            .pool_verified(&PreBuildIdentity::Address(address)));

        lifecycle
            .core
            .write_at(LockSite::Registration)
            .unregister_pool(key);
        assert!(
            lifecycle
                .ledger()
                .pool_verified(&PreBuildIdentity::Address(address)),
            "unregistering a pool does not retract its durable standing"
        );

        register_v3_with(
            &lifecycle.core,
            address,
            PoolTickCoverage::Tracked,
            HashMap::new(),
        );
        assert_eq!(
            entry_lifecycle(&lifecycle.core, key),
            Some(RegistrationLifecycle::Quarantined),
            "a fresh Tracked entry is quarantined and owes its verification"
        );

        let outcome = lifecycle
            .run(key, Some(SNAPSHOT))
            .await
            .expect("the re-registered tracked pool owes a verification");
        assert_eq!(outcome, LifecycleOutcome::Completed);
        assert_eq!(
            entry_lifecycle(&lifecycle.core, key),
            Some(RegistrationLifecycle::Live),
            "the verification ran and promoted the replacement entry"
        );
        assert_eq!(lifecycle.ledger().verified_pool_count(), 1);
    }

    /// An unregistered pool verified nothing: the lifecycle answers
    /// [`LifecycleOutcome::NotOwed`] — never `Completed` — and records NO fact,
    /// so the verify it is owed still happens when it is finally registered.
    #[tokio::test]
    async fn an_unregistered_pool_records_no_fact() {
        let lifecycle = lifecycle();
        let address = Address::from([0x13u8; 20]);
        let outcome = lifecycle
            .run(PoolLookup::from_address(address), Some(SNAPSHOT))
            .await
            .expect("an unregistered pool is a no-op, not a refusal");
        assert_eq!(
            outcome,
            LifecycleOutcome::NotOwed,
            "nothing was there to verify"
        );
        assert!(!outcome.records_verified_fact());
        assert!(!lifecycle
            .ledger()
            .pool_verified(&PreBuildIdentity::Address(address)));
        assert_eq!(lifecycle.ledger().verified_pool_count(), 0);
    }

    /// A DEFERRED answer is not a pool fact: nothing is recorded, and the next
    /// call re-enters the lifecycle, which then completes and records it.
    #[tokio::test]
    async fn a_deferred_answer_records_no_fact_and_stays_retriable() {
        let lifecycle = lifecycle();
        let address = Address::from([0x18u8; 20]);
        register_v3(&lifecycle.core, address, PoolTickCoverage::Sparse);
        lifecycle.script_attempts_for_test(vec![Ok(LifecycleOutcome::Deferred)]);

        let outcome = lifecycle
            .run(PoolLookup::from_address(address), Some(SNAPSHOT))
            .await
            .expect("a deferred answer is not an error");
        assert_eq!(outcome, LifecycleOutcome::Deferred);
        assert!(
            !lifecycle
                .ledger()
                .pool_verified(&PreBuildIdentity::Address(address)),
            "a deferred lifecycle records no durable verified-pool fact"
        );
        assert_eq!(lifecycle.ledger().verified_pool_count(), 0);

        // An empty script runs the real lifecycle: the retry completes it.
        let retried = lifecycle
            .run(PoolLookup::from_address(address), Some(SNAPSHOT))
            .await
            .expect("the deferred pool is retried");
        assert_eq!(retried, LifecycleOutcome::Completed);
        assert!(lifecycle
            .ledger()
            .pool_verified(&PreBuildIdentity::Address(address)));
        assert_eq!(lifecycle.ledger().verified_pool_count(), 1);
    }

    /// A transient failure is retried until the lifecycle answers; the policy's
    /// attempt bound is what decides how many times.
    #[tokio::test]
    async fn a_transient_failure_is_retried_up_to_the_policy() {
        let lifecycle = lifecycle();
        let address = Address::from([0x14u8; 20]);
        register_v3(&lifecycle.core, address, PoolTickCoverage::Sparse);
        // Two transient failures, then the real (successful) lifecycle.
        lifecycle.script_attempts_for_test(vec![Err(transient()), Err(transient())]);

        lifecycle
            .run(PoolLookup::from_address(address), Some(SNAPSHOT))
            .await
            .expect("the third attempt runs the real lifecycle");
        assert_eq!(lifecycle.remaining_script_for_test(), 0);
        assert!(lifecycle
            .ledger()
            .pool_verified(&PreBuildIdentity::Address(address)));
    }

    /// The same transient failure under a one-attempt policy is returned at
    /// once: the retry is bounded by the policy, not by the classification.
    #[tokio::test]
    async fn an_exhausted_policy_returns_the_last_transient_failure() {
        let lifecycle = VerifyLifecycle::new(
            Arc::new(StateLock::new(BotState::new())),
            VerifyLifecycleConfig {
                provider: None,
                state_view: None,
                retry: policy(1),
            },
            RegistrationLedgerHandle::new(),
        );
        let address = Address::from([0x15u8; 20]);
        register_v3(&lifecycle.core, address, PoolTickCoverage::Sparse);
        lifecycle.script_attempts_for_test(vec![Err(transient()), Err(transient())]);

        let err = lifecycle
            .run(PoolLookup::from_address(address), Some(SNAPSHOT))
            .await
            .expect_err("the policy admitted one attempt");
        assert_eq!(err, transient());
        assert_eq!(
            lifecycle.remaining_script_for_test(),
            1,
            "a one-attempt policy never re-tries"
        );
        assert_eq!(
            lifecycle.ledger().verified_pool_count(),
            0,
            "a failure records no fact"
        );
    }

    /// A fatal mismatch is the tripwire: it is never retried, however wide the
    /// policy, and it records no fact (the pool stays quarantined and a later
    /// caller retries the whole lifecycle).
    #[tokio::test]
    async fn a_fatal_failure_is_never_retried() {
        let lifecycle = lifecycle();
        let address = Address::from([0x16u8; 20]);
        register_v3(&lifecycle.core, address, PoolTickCoverage::Sparse);
        lifecycle.script_attempts_for_test(vec![Err(mismatch()), Err(transient())]);

        let err = lifecycle
            .run(PoolLookup::from_address(address), Some(SNAPSHOT))
            .await
            .expect_err("a mismatch fails the lifecycle");
        assert_eq!(err, mismatch());
        assert_eq!(
            lifecycle.remaining_script_for_test(),
            1,
            "a fatal failure is not retried"
        );
        assert_eq!(lifecycle.ledger().verified_pool_count(), 0);
    }

    /// The verified fact is key-scoped, never address-scoped: a V3 pool at an
    /// address does not verify a V4 pool under the same manager address.
    #[tokio::test]
    async fn the_verified_fact_is_key_scoped_not_address_scoped() {
        let lifecycle = lifecycle();
        let shared = Address::from([0x17u8; 20]);
        let sibling = [0x5au8; 32];
        register_v3(&lifecycle.core, shared, PoolTickCoverage::Sparse);
        register_v4(&lifecycle.core, shared, sibling);

        lifecycle
            .run(PoolLookup::from_address(shared), Some(SNAPSHOT))
            .await
            .expect("V3 lifecycle");
        assert!(lifecycle
            .ledger()
            .pool_verified(&PreBuildIdentity::Address(shared)));
        assert!(
            !lifecycle.ledger().pool_verified(&PreBuildIdentity::V4 {
                pool_manager: shared,
                pool_id: sibling,
            }),
            "a V3 fact is not a V4 fact at the same address"
        );

        lifecycle
            .run(
                PoolLookup::V4 {
                    pool_manager: shared,
                    pool_id: sibling,
                },
                Some(SNAPSHOT),
            )
            .await
            .expect("V4 lifecycle");
        assert_eq!(lifecycle.ledger().verified_pool_count(), 2);
    }

    /// A V4 pool id is unique only within its `PoolManager`: verifying the same
    /// id under one manager must not excuse the other manager's pool.
    #[tokio::test]
    async fn v4_pools_with_the_same_id_under_different_managers_verify_independently() {
        let lifecycle = lifecycle();
        let pool_id = [0x5au8; 32];
        let manager_a = Address::from([0x21u8; 20]);
        let manager_b = Address::from([0x22u8; 20]);
        register_v4(&lifecycle.core, manager_a, pool_id);
        register_v4(&lifecycle.core, manager_b, pool_id);
        let key_a = PoolLookup::V4 {
            pool_manager: manager_a,
            pool_id,
        };
        let key_b = PoolLookup::V4 {
            pool_manager: manager_b,
            pool_id,
        };

        lifecycle
            .run(key_a, Some(SNAPSHOT))
            .await
            .expect("manager A's lifecycle");
        assert_eq!(lifecycle.ledger().verified_pool_count(), 1);
        assert_eq!(
            lifecycle.verify_duty(key_b, &claim_key(key_b)),
            VerifyDuty::Owed,
            "manager A's verified fact does not excuse manager B's pool"
        );
        lifecycle
            .run(key_b, Some(SNAPSHOT))
            .await
            .expect("manager B's lifecycle");
        assert_eq!(lifecycle.ledger().verified_pool_count(), 2);
        assert_eq!(
            lifecycle.verify_duty(key_a, &claim_key(key_a)),
            VerifyDuty::AlreadyVerified
        );
        assert_eq!(
            lifecycle.verify_duty(key_b, &claim_key(key_b)),
            VerifyDuty::AlreadyVerified
        );
    }

    /// The completed-lifecycle standing lands in the store injected at
    /// construction: the admission that shares the handle reads the same fact.
    #[tokio::test]
    async fn the_lifecycle_settles_its_fact_in_the_injected_store() {
        let ledgers = RegistrationLedgerHandle::new();
        let lifecycle = VerifyLifecycle::new(
            Arc::new(StateLock::new(BotState::new())),
            VerifyLifecycleConfig {
                provider: None,
                state_view: None,
                retry: policy(3),
            },
            ledgers.clone(),
        );
        let address = Address::from([0x19u8; 20]);
        register_v3(&lifecycle.core, address, PoolTickCoverage::Sparse);

        lifecycle
            .run(PoolLookup::from_address(address), Some(SNAPSHOT))
            .await
            .expect("a sparse pool verifies without a provider");

        assert_eq!(
            ledgers.pool_standing(&PreBuildIdentity::Address(address)),
            Some(PoolStanding::Verified),
            "the injected store holds the standing"
        );
        assert_eq!(lifecycle.ledger().verified_pool_count(), 1);
    }

    /// A settled stable refusal for a pool the registry does hold is stale: the
    /// lifecycle completes over the registered pool, and the completed fact's
    /// evidence displaces the refusal.
    #[tokio::test]
    async fn a_completed_lifecycle_retracts_a_stale_refusal() {
        let ledgers = RegistrationLedgerHandle::new();
        let lifecycle = VerifyLifecycle::new(
            Arc::new(StateLock::new(BotState::new())),
            VerifyLifecycleConfig {
                provider: None,
                state_view: None,
                retry: policy(3),
            },
            ledgers.clone(),
        );
        let address = Address::from([0x1au8; 20]);
        register_v3(&lifecycle.core, address, PoolTickCoverage::Sparse);
        let key = PreBuildIdentity::Address(address);
        assert_eq!(
            ledgers.record_stable_build_refusal(
                key,
                UnregistrableRecord {
                    outcome: RegistrationOutcome::V4HookRejected,
                    counts_as_skip: false,
                }
            ),
            Ok(Settlement::Settled)
        );

        let outcome = lifecycle
            .run(PoolLookup::from_address(address), Some(SNAPSHOT))
            .await
            .expect("a registered sparse pool verifies without a provider");
        assert_eq!(outcome, LifecycleOutcome::Completed);
        assert!(
            ledgers.pool_verified(&key),
            "the completed lifecycle settles Verified over the stale refusal"
        );
        assert!(
            ledgers.unregistrable_record(Some(&key)).is_none(),
            "the stale refusal is retracted"
        );
    }
}
