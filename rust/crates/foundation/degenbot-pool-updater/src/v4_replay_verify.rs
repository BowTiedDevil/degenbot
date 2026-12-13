//! The V4 replay pre-phase: prove a COMPLETED archive-delta sidecar describes the
//! same tick books the pinned chain state does, before any bootstrap batch commits.
//!
//! The proof is a whole-registry merge, never a per-pool query. Registry identities
//! are sorted by pool id, the sidecar is streamed once in
//! `(manager, pool_id, tick, range_start, range_end)` order, and the two walk
//! together: every registry pool is visited exactly once (a pool with no committed
//! deltas is a pool with an empty book, which is a fact to check rather than a pool
//! to skip), and a delta for a pool the registry does not name is an orphan that
//! refuses the run. Scalars (Slot0 + active liquidity) come from the Lane A grouped
//! reader in bounded batches at the sidecar's pin block: no bitmap word, no tick
//! slot, and no `eth_getLogs` request is issued here.
//!
//! Every pool must satisfy, in this order: replayed ticks lie in
//! `[-887272, 887272]` and are multiples of the registry tick spacing; a tick with
//! zero gross carries zero net and is dropped (a mint and its matching burn leave no
//! row), while a tick with positive gross keeps its row even when its net sums to
//! zero — the bitmap reader keeps every initialized tick, so parity requires it;
//! final gross is non-negative and fits `uint128` while final net fits `int128`;
//! the net sums to zero over the pool; and the net prefix through Slot0's current
//! tick equals active liquidity. Per-range stored gross may be negative; only the
//! FINAL sums are constrained, which is why the accumulation is `I256` and the
//! widths are checked at the end of it.
//!
//! The invariants alone cannot bound ticks above Slot0's current tick: a missing
//! corpus whose losses are equal-and-opposite up there (a dropped open mint and a
//! dropped close, both above the current tick) still sums net to zero and still
//! prefixes to active liquidity. So after the merge, a bounded bitmap sample gate
//! re-reads a deterministic sample of pools straight from their on-chain tick
//! bitmaps and tick slots (`fetch_v4_snapshots` at the pin) and requires the
//! replayed book to match the chain-initialized book exactly — presence, net, and
//! gross per tick. The sample is the twenty pools holding the most replayed ticks
//! plus a deterministic spread across the registry, one hundred pools in all (or
//! every pool when the registry holds fewer). A zero-net tick with positive gross
//! is a real initialized tick on both sides and stays valid. The bootstrap's
//! in-slice reconstruction (`check_replayed_pool`) reruns the same arithmetic over
//! the rows it reads, which detects sidecar mutation between verification and the
//! batch that writes; it is not a second verification.

use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicBool, Ordering};

use alloy::primitives::{Address, B256, I256, U256};
use degenbot_core::errors::ProviderError;
use degenbot_db::v4_replay_sidecar::{
    ReplayStatus, V4ReplayDeltaRecord, V4ReplayError, V4ReplaySidecar,
};
use degenbot_decoders::v4_modify_liquidity_decoder::V4_MODIFY_LIQUIDITY_TOPIC;
use degenbot_pools::V4PoolKey;
use degenbot_rpc::abi::ContractRead;
use degenbot_rpc::{fetch_v4_scalars, fetch_v4_snapshots, V4PoolScalars, V4PoolSnapshotSpec};
use hashbrown::HashMap as BrownMap;

use crate::registry::{DiscoveredIdentitySet, DiscoveredPoolIdentity};

/// The lowest tick the V4 price grid can represent (the concentrated-liquidity
/// `MIN_TICK`, restated here so this crate states the domain it verifies).
pub const V4_MIN_TICK: i32 = -887_272;

/// The highest tick the V4 price grid can represent (`MAX_TICK`).
pub const V4_MAX_TICK: i32 = 887_272;

/// Pools per scalar read: bounds one verification wave's aggregate3 envelope and
/// its accumulator without turning the read into a per-pool round trip.
pub const V4_REPLAY_SCALAR_BATCH: usize = 128;

/// How many sampled pools the bitmap gate reads at the pin.
pub const V4_REPLAY_BITMAP_SAMPLE_TOTAL: usize = 100;

/// How many of the sampled pools are chosen by holding the most replayed ticks;
/// the rest of the sample is a deterministic spread over the registry.
pub const V4_REPLAY_BITMAP_SAMPLE_TOP: usize = 20;

/// Sampled pools fetched per bitmap-gate wave: the cancel flag is re-checked
/// before every wave, so a cancel raised mid-gate is observed after at most
/// one wave's fetch rather than after all one hundred snapshots.
pub const V4_REPLAY_BITMAP_FETCH_GROUP: usize = 16;

/// The delta-row cadence at which the cooperative cancel flag is re-checked (and
/// progress reported) during the merge, so a multi-hundred-megabyte sidecar
/// cannot run for hours past one SIGINT.
pub const V4_REPLAY_CANCEL_CHECK_INTERVAL: u64 = 1024;

/// One pool's per-tick replayed accumulation: `(net, gross)`, both widened to
/// `I256` because a per-range gross is a signed accumulation.
type AccumulatedTicks = BrownMap<i32, (I256, I256)>;

/// One progress report from the verification pre-phase: cumulative counts the
/// operator can watch instead of facing a silent multi-hour phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct V4ReplayVerifyProgress {
    /// Pools whose pinned scalars have been read so far.
    pub scalars_read: usize,
    /// Registry pools this verification covers.
    pub pools_total: usize,
    /// Pools the merge has finished and checked so far.
    pub pools_verified: usize,
    /// Stored delta rows the merge has visited so far.
    pub deltas_visited: u64,
    /// Bitmap-sample pools the gate has compared so far.
    pub bitmap_samples_completed: usize,
    /// Bitmap-sample pools the gate will compare in all.
    pub bitmap_samples_total: usize,
}

/// The sink a verification reports its progress to. Synchronous, called off the
/// async path; the default reporting is whatever the driver renders.
pub trait V4ReplayVerifySink: Send + Sync {
    /// Report one cumulative progress snapshot.
    fn report(&self, progress: V4ReplayVerifyProgress);
}

/// A no-op [`V4ReplayVerifySink`] - the silent default for callers that pass no
/// progress rendering (the compatibility wrapper does).
#[derive(Debug, Default, Clone, Copy)]
pub struct NoV4ReplayVerifyProgress;

impl V4ReplayVerifySink for NoV4ReplayVerifyProgress {
    fn report(&self, _progress: V4ReplayVerifyProgress) {}
}

/// What one successful pre-phase verification establishes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct V4ReplayVerification {
    /// The chain both the database and the sidecar name.
    pub chain_id: u64,
    /// The PoolManager both the sidecar and the registry name.
    pub manager: Address,
    /// The block the sidecar pins and the scalars were read at.
    pub pin_block: u64,
    /// The block hash the sidecar, the registry, and the bootstrap anchor agree on.
    pub pin_hash: B256,
    /// Registry pools verified (every pool the registry names).
    pub pools_verified: usize,
    /// Verified pools that held no committed deltas at all.
    pub pools_without_deltas: usize,
    /// Live tick rows the replay produced across every pool.
    pub ticks_verified: u64,
    /// Stored per-range delta rows the stream visited.
    pub deltas_visited: u64,
    /// Committed ranges the pinned window is covered by.
    pub ranges_verified: usize,
    /// ModifyLiquidity logs the committed ranges counted.
    pub logs_replayed: u64,
    /// Sampled pools whose replayed book matched the on-chain bitmap book exactly.
    pub bitmap_samples_verified: usize,
}

/// A pre-phase refusal. Every variant is decided before the bootstrap acquires a
/// writer, and no message carries an endpoint URL or a credential.
#[derive(Debug, thiserror::Error)]
pub enum V4ReplayVerifyError {
    /// The sidecar read failed.
    #[error("v4 replay sidecar: {0}")]
    Sidecar(#[from] V4ReplayError),
    /// The scalar read failed.
    #[error("v4 replay scalar read: {0}")]
    Provider(#[from] ProviderError),
    /// The sidecar is not complete: a scanning or failed replay can be resumed, not
    /// verified.
    #[error("v4 replay requires a completed sidecar; the stored status is {status}")]
    Incomplete {
        /// The stored status rendering.
        status: String,
    },
    /// The pinned window is not gapless.
    #[error("v4 replay sidecar leaves {gaps} gap(s) in its pinned window")]
    Coverage {
        /// How many uncovered intervals remain.
        gaps: usize,
    },
    /// The sidecar names another chain than the database being bootstrapped.
    #[error("v4 replay sidecar is bound to chain {stored}, this database is chain {expected}")]
    ChainId {
        /// The database's chain id.
        expected: u64,
        /// The sidecar's chain id.
        stored: u64,
    },
    /// The sidecar names another PoolManager than the exchange being bootstrapped.
    #[error("v4 replay sidecar is bound to PoolManager {stored}, this exchange is {expected}")]
    Manager {
        /// The exchange's PoolManager.
        expected: Address,
        /// The sidecar's PoolManager.
        stored: Address,
    },
    /// The sidecar accumulated another event than ModifyLiquidity.
    #[error("v4 replay sidecar topic0 {stored} is not the ModifyLiquidity topic {expected}")]
    Topic {
        /// The ModifyLiquidity topic0.
        expected: B256,
        /// The sidecar's stored topic0.
        stored: B256,
    },
    /// The sidecar pins another block than the one this run would read.
    #[error(
        "v4 replay sidecar is pinned at block {pin_block}, this bootstrap reads block {run_block}:          a replay verifies only the state it pins"
    )]
    RunBlock {
        /// The block this bootstrap pinned.
        run_block: u64,
        /// The block the sidecar pins.
        pin_block: u64,
    },
    /// The registry was built at another block than the replay's pin.
    #[error("the registry targets block {stored_block}, the replay pins {expected_block}")]
    RegistryTargetBlock {
        /// The replay's pin block.
        expected_block: u64,
        /// The registry's target block.
        stored_block: u64,
    },
    /// The registry was built at another block hash than the replay's pin.
    #[error("the registry names block hash {stored}, the replay pins {expected}")]
    RegistryTargetHash {
        /// The replay's pin hash.
        expected: B256,
        /// The registry's target hash.
        stored: B256,
    },
    /// A registry pool predates the replay window, so its earlier liquidity is missing.
    #[error(
        "registry pool {pool_id} was created at block {created_block}, before the replay window          starts at {from_block}: its earlier liquidity would be missing"
    )]
    PoolBeforeWindow {
        /// The registry pool id.
        pool_id: B256,
        /// The pool's creation block.
        created_block: u64,
        /// The replay window's first block.
        from_block: u64,
    },
    /// The registry names one pool twice.
    #[error("the registry names V4 pool {pool_id} at {manager} twice")]
    DuplicateRegistryPool {
        /// The PoolManager.
        manager: Address,
        /// The duplicated pool id.
        pool_id: B256,
    },
    /// The replay holds deltas for a pool the registry does not name.
    #[error(
        "the replay holds deltas for pool {pool_id} at {manager}, which the registry does not name"
    )]
    OrphanPool {
        /// The PoolManager the delta names.
        manager: Address,
        /// The orphan pool id.
        pool_id: B256,
    },
    /// A replayed tick lies outside the V4 price grid.
    #[error("pool {pool_id} replays tick {tick}, outside [{V4_MIN_TICK}, {V4_MAX_TICK}]")]
    TickOutOfDomain {
        /// The pool id.
        pool_id: B256,
        /// The offending tick.
        tick: i32,
    },
    /// A replayed tick is not a multiple of the pool's tick spacing.
    #[error("pool {pool_id} replays tick {tick}, not a multiple of tick spacing {tick_spacing}")]
    TickOffSpacing {
        /// The pool id.
        pool_id: B256,
        /// The offending tick.
        tick: i32,
        /// The registry's tick spacing.
        tick_spacing: i32,
    },
    /// A final per-tick value does not fit the storage width the bootstrap writes.
    #[error("pool {pool_id} tick {tick}: replayed liquidity does not fit the storage widths")]
    Overflow {
        /// The pool id.
        pool_id: B256,
        /// The offending tick.
        tick: i32,
    },
    /// The pool's replayed net does not sum to zero.
    #[error("pool {pool_id}: replayed net liquidity sums to {sum}, not zero")]
    NetSum {
        /// The pool id.
        pool_id: B256,
        /// The non-zero sum, canonically rendered.
        sum: String,
    },
    /// The replayed prefix through the current tick is not the chain's active liquidity.
    #[error(
        "pool {pool_id}: replayed prefix through tick {tick} sums to {prefix}, active liquidity is          {active_liquidity}"
    )]
    Prefix {
        /// The pool id.
        pool_id: B256,
        /// Slot0's current tick.
        tick: i32,
        /// The replayed prefix, canonically rendered.
        prefix: String,
        /// The chain's active liquidity.
        active_liquidity: u128,
    },
    /// A final per-tick gross is negative: gross is a live-liquidity total.
    #[error("pool {pool_id} tick {tick}: replayed gross liquidity is negative")]
    NegativeGross {
        /// The pool id.
        pool_id: B256,
        /// The offending tick.
        tick: i32,
    },
    /// A tick carries net liquidity with no gross at all.
    #[error("pool {pool_id} tick {tick}: replayed net liquidity has zero gross")]
    ZeroGrossMismatch {
        /// The pool id.
        pool_id: B256,
        /// The offending tick.
        tick: i32,
    },
    /// Slot0's tick did not fit `int32` (the reader already bounds it to the grid).
    #[error("pool {pool_id}: Slot0's tick is not a representable tick")]
    Slot0Tick {
        /// The pool id.
        pool_id: B256,
    },
    /// The scalar reader did not echo the request shape it was handed. This is a
    /// request-shape assertion, not independent identity proof: the slot0 and
    /// liquidity words carry no PoolId, and the reader copies manager, pool id,
    /// and key from the request spec it was given, so the comparand is partly
    /// tautological. A misassignment of values between pools is caught by the
    /// prefix invariant and by the bitmap sample gate, not by this check.
    #[error("pool {pool_id}: the scalar read answered another identity ({answered})")]
    ScalarIdentity {
        /// The requested pool id.
        pool_id: B256,
        /// What the reader answered.
        answered: String,
    },
    /// The scalar reader answered a different number of pools than were asked.
    #[error("the scalar read answered {answered} pools, {expected} were asked")]
    ScalarCount {
        /// How many pools were requested.
        expected: usize,
        /// How many were answered.
        answered: usize,
    },
    /// The registry handed in for a V4 exchange names a V3 pool.
    #[error("the replay registry names a V3 identity; a replay verifies V4 pools only")]
    NotV4Registry,
    /// The cooperative cancel flag rose mid-verification. The sidecar stays
    /// complete; nothing was verified to the end and no writer may open on this run.
    #[error("v4 replay verification was cancelled")]
    Cancelled,
    /// A sampled pool's replayed book disagrees with the tick book its bitmap names
    /// on chain: a tick is missing, extra, or carries different net/gross. This is
    /// the refusal the arithmetic invariants cannot produce for ticks above the
    /// current tick, where an equal-and-opposite missing corpus passes them.
    #[error(
        "pool {pool_id}: replayed tick book disagrees with the on-chain bitmap snapshot at tick {tick:?}: {detail}"
    )]
    BitmapMismatch {
        /// The sampled pool id.
        pool_id: B256,
        /// The first disagreeing tick, when one tick names the disagreement.
        tick: Option<i32>,
        /// What disagreed, without endpoints or credentials.
        detail: String,
    },
    /// A replay read was attempted for an exchange the pre-phase never verified
    /// at this block. Structural: the marker is set only by a completed pre-phase
    /// verification of that exchange, so the read cannot borrow another
    /// exchange's (or no) verification.
    #[error(
        "v4 replay read at PoolManager {manager} block {block} was not verified by the pre-phase for this exchange"
    )]
    ReplayNotVerified {
        /// The PoolManager the exchange names.
        manager: Address,
        /// The block the read would have used.
        block: u64,
    },
}

/// Cumulative verification counters plus the cancel flag and the progress sink,
/// threaded through every phase so no phase runs silent or un-cancellable.
struct ProgressState<'a> {
    sink: &'a dyn V4ReplayVerifySink,
    cancel: &'a AtomicBool,
    scalars_read: usize,
    pools_total: usize,
    pools_verified: usize,
    deltas_visited: u64,
    bitmap_samples_completed: usize,
    bitmap_samples_total: usize,
}

impl ProgressState<'_> {
    fn report(&self) {
        self.sink.report(V4ReplayVerifyProgress {
            scalars_read: self.scalars_read,
            pools_total: self.pools_total,
            pools_verified: self.pools_verified,
            deltas_visited: self.deltas_visited,
            bitmap_samples_completed: self.bitmap_samples_completed,
            bitmap_samples_total: self.bitmap_samples_total,
        });
    }

    fn check_cancel(&self) -> Result<(), V4ReplayVerifyError> {
        if self.cancel.load(Ordering::Acquire) {
            Err(V4ReplayVerifyError::Cancelled)
        } else {
            Ok(())
        }
    }
}

/// Verify a completed replay sidecar against one V4 registry at the pinned block.
///
/// The identity chain is checked before any read: the sidecar must be complete and
/// gapless, name this `chain_id`, `manager`, and the ModifyLiquidity topic,
/// pin exactly `run_block`, and agree with the registry's target block and hash.
/// Every registry pool is then verified, including pools whose replay holds no
/// deltas, through one ordered merge over [`V4ReplaySidecar::visit_deltas`].
///
/// # Errors
///
/// [`V4ReplayVerifyError`]: an identity or target mismatch, a pool outside the
/// replay window, a duplicate or orphan pool, an incomplete sidecar, a scalar or
/// sidecar read failure, or a pool whose replayed book breaks an invariant listed
/// on the module.
pub async fn verify_v4_replay_sidecar(
    transport: &impl ContractRead,
    sidecar: &V4ReplaySidecar,
    chain_id: u64,
    run_block: u64,
    manager: Address,
    registry: &DiscoveredIdentitySet,
    max_in_flight: NonZeroUsize,
) -> Result<V4ReplayVerification, V4ReplayVerifyError> {
    let cancel = AtomicBool::new(false);
    verify_v4_replay_sidecar_with_controls(
        transport,
        sidecar,
        chain_id,
        run_block,
        manager,
        registry,
        max_in_flight,
        &cancel,
        &NoV4ReplayVerifyProgress,
    )
    .await
}

/// The controls-bearing form of the verification above: the flag is consulted
/// before every scalar batch, before the delta merge, at least every
/// 1024 delta rows, and before every bitmap sample, and progress is reported
/// at each of those boundaries plus every finished pool. A raised flag returns
/// the typed cancellation with the sidecar still complete and no claim made.
pub async fn verify_v4_replay_sidecar_with_controls(
    transport: &impl ContractRead,
    sidecar: &V4ReplaySidecar,
    chain_id: u64,
    run_block: u64,
    manager: Address,
    registry: &DiscoveredIdentitySet,
    max_in_flight: NonZeroUsize,
    cancel: &AtomicBool,
    progress: &dyn V4ReplayVerifySink,
) -> Result<V4ReplayVerification, V4ReplayVerifyError> {
    let meta = sidecar.meta()?;
    if meta.status != ReplayStatus::Complete {
        return Err(V4ReplayVerifyError::Incomplete {
            status: meta.status.as_str().to_owned(),
        });
    }
    let coverage = sidecar.coverage()?;
    if !coverage.is_gapless() {
        return Err(V4ReplayVerifyError::Coverage {
            gaps: coverage.gaps.len(),
        });
    }
    if meta.chain_id != chain_id {
        return Err(V4ReplayVerifyError::ChainId {
            expected: chain_id,
            stored: meta.chain_id,
        });
    }
    if meta.manager != manager {
        return Err(V4ReplayVerifyError::Manager {
            expected: manager,
            stored: meta.manager,
        });
    }
    if meta.topic0 != V4_MODIFY_LIQUIDITY_TOPIC {
        return Err(V4ReplayVerifyError::Topic {
            expected: V4_MODIFY_LIQUIDITY_TOPIC,
            stored: meta.topic0,
        });
    }
    if meta.pin_block != run_block {
        return Err(V4ReplayVerifyError::RunBlock {
            run_block,
            pin_block: meta.pin_block,
        });
    }
    if registry.target_block != meta.pin_block {
        return Err(V4ReplayVerifyError::RegistryTargetBlock {
            expected_block: meta.pin_block,
            stored_block: registry.target_block,
        });
    }
    if registry.target_hash != meta.pin_hash {
        return Err(V4ReplayVerifyError::RegistryTargetHash {
            expected: meta.pin_hash,
            stored: registry.target_hash,
        });
    }

    let pools = registry_pools(registry, manager, meta.from_block)?;
    let mut progress_state = ProgressState {
        sink: progress,
        cancel,
        scalars_read: 0,
        pools_total: pools.len(),
        pools_verified: 0,
        deltas_visited: 0,
        bitmap_samples_completed: 0,
        bitmap_samples_total: 0,
    };
    let scalars = read_scalars(
        transport,
        &pools,
        manager,
        meta.pin_block,
        max_in_flight,
        &mut progress_state,
    )
    .await?;
    let mut tally = Tally::default();
    let deltas_visited = scan_deltas(
        sidecar,
        manager,
        &pools,
        &scalars,
        &mut tally,
        &mut progress_state,
    )?;
    let bitmap_samples_verified = check_bitmap_sample(
        transport,
        sidecar,
        manager,
        &pools,
        &scalars,
        &tally.live_ticks,
        meta.pin_block,
        max_in_flight,
        &mut progress_state,
    )
    .await?;
    Ok(V4ReplayVerification {
        chain_id,
        manager,
        pin_block: meta.pin_block,
        pin_hash: meta.pin_hash,
        pools_verified: tally.pools_verified,
        pools_without_deltas: tally.pools_without_deltas,
        ticks_verified: tally.ticks_verified,
        deltas_visited,
        ranges_verified: coverage.ranges.len(),
        logs_replayed: meta.total_logs,
        bitmap_samples_verified,
    })
}

/// One registry pool the replay must cover.
struct RegistryPool {
    pool_id: B256,
    key: V4PoolKey,
}

/// How far the merge got: the first registry pool it has not finalized, and the
/// pool it is accumulating deltas into (always `>= cursor`).
#[derive(Debug, Default, Clone, Copy)]
struct ScanState {
    cursor: usize,
    open: Option<usize>,
}

/// The verification counts, accumulated as each pool closes.
#[derive(Debug, Default, Clone)]
struct Tally {
    pools_verified: usize,
    pools_without_deltas: usize,
    ticks_verified: u64,
    /// Live replayed tick rows per registry pool, in registry order: the counts
    /// the bitmap sample selection ranks pools by.
    live_ticks: Vec<usize>,
}

/// The registry's V4 identities in pool-id order, refusing anything a replay cannot
/// cover: a V3 identity, another manager, a pool created before the replay window,
/// or one pool named twice. One sidecar is bound to one manager, so pool id is the
/// whole ordering key here; the merge and the delta stream share it.
fn registry_pools(
    registry: &DiscoveredIdentitySet,
    manager: Address,
    from_block: u64,
) -> Result<Vec<RegistryPool>, V4ReplayVerifyError> {
    let mut pools = Vec::with_capacity(registry.pools.len());
    for identity in &registry.pools {
        let DiscoveredPoolIdentity::V4 {
            manager: named_manager,
            pool_id,
            key,
            created_block,
        } = identity
        else {
            return Err(V4ReplayVerifyError::NotV4Registry);
        };
        if *named_manager != manager {
            return Err(V4ReplayVerifyError::Manager {
                expected: manager,
                stored: *named_manager,
            });
        }
        if *created_block < from_block {
            return Err(V4ReplayVerifyError::PoolBeforeWindow {
                pool_id: *pool_id,
                created_block: *created_block,
                from_block,
            });
        }
        pools.push(RegistryPool {
            pool_id: *pool_id,
            key: key.clone(),
        });
    }
    pools.sort_by(|left, right| left.pool_id.cmp(&right.pool_id));
    if let Some([left, _]) = pools
        .windows(2)
        .find(|pair| pair[0].pool_id == pair[1].pool_id)
    {
        return Err(V4ReplayVerifyError::DuplicateRegistryPool {
            manager,
            pool_id: left.pool_id,
        });
    }
    Ok(pools)
}

/// Read Slot0 + active liquidity for every registry pool in bounded batches, in
/// registry order. The cancel flag is consulted before every batch and progress
/// reported after each batch lands.
///
/// The identity check here is a request-shape assertion only: slot0 and
/// liquidity words carry no pool id, and the reader copies manager, pool id, and
/// key out of the request spec, so an echoed mismatch proves the reader did not
/// faithfully carry the request — it does not independently prove which pool a
/// word was read from. Value misassignment between pools is bound by the prefix
/// invariant over each pool and, for ticks above the current tick, by the bitmap
/// sample gate.
async fn read_scalars(
    transport: &impl ContractRead,
    pools: &[RegistryPool],
    manager: Address,
    pin_block: u64,
    max_in_flight: NonZeroUsize,
    progress: &mut ProgressState<'_>,
) -> Result<Vec<V4PoolScalars>, V4ReplayVerifyError> {
    let mut scalars = Vec::with_capacity(pools.len());
    for batch in pools.chunks(V4_REPLAY_SCALAR_BATCH) {
        progress.check_cancel()?;
        let specs: Vec<V4PoolSnapshotSpec> = batch
            .iter()
            .map(|pool| V4PoolSnapshotSpec {
                pool_manager: manager,
                pool_id: pool.pool_id,
                pool_key: pool.key.clone(),
            })
            .collect();
        let answered = fetch_v4_scalars(transport, &specs, pin_block, max_in_flight).await?;
        if answered.len() != batch.len() {
            return Err(V4ReplayVerifyError::ScalarCount {
                expected: batch.len(),
                answered: answered.len(),
            });
        }
        for (scalar, pool) in answered.iter().zip(batch) {
            if scalar.pool_manager != manager
                || scalar.pool_id != pool.pool_id
                || scalar.pool_key != pool.key
            {
                return Err(V4ReplayVerifyError::ScalarIdentity {
                    pool_id: pool.pool_id,
                    answered: format!("{} at {}", scalar.pool_id, scalar.pool_manager),
                });
            }
        }
        scalars.extend(answered);
        progress.scalars_read = scalars.len();
        progress.report();
    }
    Ok(scalars)
}

/// One ordered merge of the sidecar's delta stream with the registry.
fn scan_deltas(
    sidecar: &V4ReplaySidecar,
    manager: Address,
    pools: &[RegistryPool],
    scalars: &[V4PoolScalars],
    tally: &mut Tally,
    progress: &mut ProgressState<'_>,
) -> Result<u64, V4ReplayVerifyError> {
    progress.check_cancel()?;
    tally.live_ticks = vec![0; pools.len()];
    let mut state = ScanState::default();
    let mut ticks: AccumulatedTicks = BrownMap::new();
    let mut failure: Option<V4ReplayVerifyError> = None;
    let mut rows_seen: u64 = 0;
    let mut reported_pools: usize = 0;
    let visited = sidecar.visit_deltas(&mut |record| {
        if failure.is_some() {
            return Err(stopped());
        }
        rows_seen = rows_seen.saturating_add(1);
        if rows_seen % V4_REPLAY_CANCEL_CHECK_INTERVAL == 0 {
            progress.deltas_visited = rows_seen;
            progress.report();
            if let Err(error) = progress.check_cancel() {
                failure = Some(error);
                return Err(stopped());
            }
        }
        match absorb(
            record, manager, pools, scalars, &mut state, &mut ticks, tally,
        ) {
            Ok(()) => {
                if tally.pools_verified != reported_pools {
                    reported_pools = tally.pools_verified;
                    progress.pools_verified = tally.pools_verified;
                    progress.deltas_visited = rows_seen;
                    progress.report();
                }
                Ok(())
            }
            Err(error) => {
                failure = Some(error);
                Err(stopped())
            }
        }
    });
    // A refusal inside the visitor is the real outcome; the `Decode` error is
    // only how the stream was stopped, so it is reported second.
    if let Some(error) = failure {
        return Err(error);
    }
    let visited = visited?;
    finalize_open(&mut state, pools, scalars, &mut ticks, tally)?;
    let mut cursor = state.cursor;
    while cursor < pools.len() {
        finish_pool(
            cursor,
            &pools[cursor],
            &scalars[cursor],
            &AccumulatedTicks::new(),
            tally,
        )?;
        cursor += 1;
    }
    progress.pools_verified = tally.pools_verified;
    progress.deltas_visited = visited;
    progress.report();
    Ok(visited)
}

/// The error that stops the delta stream, used only when a refusal is already
/// recorded in the visitor's `failure` slot.
fn stopped() -> V4ReplayError {
    V4ReplayError::Decode("v4 replay verification stopped".to_string())
}

/// Fold one streamed delta row into the pool it belongs to, closing every pool the
/// stream has passed. The stream is ordered by `(pool_id, tick)`, so a delta whose
/// pool sorts before the open one is an orphan; a delta whose pool sorts after it
/// closes the open pool and opens the next registry pool.
fn absorb(
    record: &V4ReplayDeltaRecord,
    manager: Address,
    pools: &[RegistryPool],
    scalars: &[V4PoolScalars],
    state: &mut ScanState,
    ticks: &mut AccumulatedTicks,
    tally: &mut Tally,
) -> Result<(), V4ReplayVerifyError> {
    if record.manager != manager {
        return Err(V4ReplayVerifyError::OrphanPool {
            manager: record.manager,
            pool_id: record.pool_id,
        });
    }
    let target = record.pool_id;
    loop {
        match state.open {
            Some(index) if pools[index].pool_id == target => break,
            Some(_) => finalize_open(state, pools, scalars, ticks, tally)?,
            None => {
                while state.cursor < pools.len() && pools[state.cursor].pool_id < target {
                    finish_pool(
                        state.cursor,
                        &pools[state.cursor],
                        &scalars[state.cursor],
                        &AccumulatedTicks::new(),
                        tally,
                    )?;
                    state.cursor += 1;
                }
                match pools.get(state.cursor) {
                    Some(pool) if pool.pool_id == target => state.open = Some(state.cursor),
                    _ => {
                        return Err(V4ReplayVerifyError::OrphanPool {
                            manager,
                            pool_id: target,
                        })
                    }
                }
            }
        }
    }
    let slot = ticks.entry(record.tick).or_insert((I256::ZERO, I256::ZERO));
    let net = slot.0.checked_add(record.net);
    let gross = slot.1.checked_add(record.gross);
    match (net, gross) {
        (Some(net), Some(gross)) => {
            slot.0 = net;
            slot.1 = gross;
            Ok(())
        }
        _ => Err(V4ReplayVerifyError::Overflow {
            pool_id: target,
            tick: record.tick,
        }),
    }
}

/// Close the pool the merge is accumulating, if any.
fn finalize_open(
    state: &mut ScanState,
    pools: &[RegistryPool],
    scalars: &[V4PoolScalars],
    ticks: &mut AccumulatedTicks,
    tally: &mut Tally,
) -> Result<(), V4ReplayVerifyError> {
    if let Some(index) = state.open.take() {
        finish_pool(index, &pools[index], &scalars[index], ticks, tally)?;
        ticks.clear();
        state.cursor = index + 1;
    }
    Ok(())
}

/// Check one finished pool's replayed book against its pinned scalars.
fn finish_pool(
    index: usize,
    pool: &RegistryPool,
    scalar: &V4PoolScalars,
    ticks: &AccumulatedTicks,
    tally: &mut Tally,
) -> Result<(), V4ReplayVerifyError> {
    let current_tick =
        i32::try_from(scalar.slot0.tick).map_err(|_| V4ReplayVerifyError::Slot0Tick {
            pool_id: pool.pool_id,
        })?;
    let rows = check_replayed_pool(
        pool.pool_id,
        pool.key.tick_spacing,
        current_tick,
        scalar.liquidity,
        ticks,
    )?;
    if ticks.is_empty() {
        tally.pools_without_deltas += 1;
    }
    tally.ticks_verified = tally
        .ticks_verified
        .saturating_add(u64::try_from(rows.len()).unwrap_or(u64::MAX));
    if let Some(slot) = tally.live_ticks.get_mut(index) {
        *slot = rows.len();
    }
    tally.pools_verified += 1;
    Ok(())
}

/// The bitmap-gate sample: registry indices of the twenty pools holding the
/// most live replayed ticks (ties broken by registry order, which is pool-id
/// order), plus a deterministic even spread over the registry, one hundred
/// indices in all — or every index when fewer pools exist. Returned ascending.
fn bitmap_sample_indices(live_ticks: &[usize]) -> Vec<usize> {
    let total_pools = live_ticks.len();
    if total_pools == 0 {
        return Vec::new();
    }
    let total = V4_REPLAY_BITMAP_SAMPLE_TOTAL.min(total_pools);
    let top_count = V4_REPLAY_BITMAP_SAMPLE_TOP.min(total);
    let mut ranked: Vec<usize> = (0..total_pools).collect();
    ranked.sort_by(|&left, &right| {
        live_ticks[right]
            .cmp(&live_ticks[left])
            .then_with(|| left.cmp(&right))
    });
    let mut selected = vec![false; total_pools];
    let mut sample: Vec<usize> = Vec::with_capacity(total);
    for &index in ranked.iter().take(top_count) {
        selected[index] = true;
        sample.push(index);
    }
    let remaining = total - top_count;
    if remaining > 0 {
        let mut spread: Vec<usize> = Vec::with_capacity(remaining);
        for step in 0..remaining {
            let index = step * total_pools / remaining;
            if !selected[index] && !spread.contains(&index) {
                spread.push(index);
            }
        }
        // Collisions with the top-twenty picks can only shrink the spread; fill
        // the rest deterministically in registry order.
        let mut cursor = 0;
        while spread.len() < remaining {
            if !selected[cursor] && !spread.contains(&cursor) {
                spread.push(cursor);
            }
            cursor += 1;
        }
        sample.extend(spread);
    }
    sample.sort_unstable();
    sample
}

/// The bitmap sample gate: re-read the sampled pools' complete tick books from
/// the chain at the pin and require the replayed book to match exactly — every
/// chain-initialized tick present with the same net and gross, and no extra
/// tick. A zero-net tick with positive gross is initialized on both sides and
/// matches. The replayed rows are re-derived from the sidecar here, so a sidecar
/// mutated after the merge is caught too. Fetches run in bounded groups of
/// [`V4_REPLAY_BITMAP_FETCH_GROUP`] pools with a cancel check before
/// every group, so a cancel is observed after at most one group fetch.
/// The first requested pool a fetch group did not answer, when the reader's
/// answered identities name fewer pools than were asked. `None` when every
/// requested pool answered (a count mismatch then means an unasked pool was
/// included, which the caller attributes to the group's range instead).
fn bitmap_group_missing_pool(requested: &[B256], answered: &[B256]) -> Option<B256> {
    requested
        .iter()
        .copied()
        .find(|pool_id| !answered.contains(pool_id))
}

#[expect(clippy::too_many_arguments)]
async fn check_bitmap_sample(
    transport: &impl ContractRead,
    sidecar: &V4ReplaySidecar,
    manager: Address,
    pools: &[RegistryPool],
    scalars: &[V4PoolScalars],
    live_ticks: &[usize],
    pin_block: u64,
    max_in_flight: NonZeroUsize,
    progress: &mut ProgressState<'_>,
) -> Result<usize, V4ReplayVerifyError> {
    let sample = bitmap_sample_indices(live_ticks);
    progress.bitmap_samples_total = sample.len();
    progress.report();
    if sample.is_empty() {
        return Ok(0);
    }
    let mut fetched = 0_usize;
    while fetched < sample.len() {
        progress.check_cancel()?;
        let group_end = (fetched + V4_REPLAY_BITMAP_FETCH_GROUP).min(sample.len());
        let group = &sample[fetched..group_end];
        let specs: Vec<V4PoolSnapshotSpec> = group
            .iter()
            .map(|&index| V4PoolSnapshotSpec {
                pool_manager: manager,
                pool_id: pools[index].pool_id,
                pool_key: pools[index].key.clone(),
            })
            .collect();
        let snapshots = fetch_v4_snapshots(transport, &specs, pin_block, max_in_flight).await?;
        if snapshots.len() != group.len() {
            let answered: Vec<B256> = snapshots.iter().map(|snapshot| snapshot.pool_id).collect();
            let requested: Vec<B256> = group.iter().map(|&index| pools[index].pool_id).collect();
            let (pool_id, detail) = match bitmap_group_missing_pool(&requested, &answered) {
                Some(missing) => (
                    missing,
                    format!(
                        "the bitmap read answered {} pools, {} were asked in sample group {fetched}..{group_end}; pool {missing} was not answered",
                        snapshots.len(),
                        group.len()
                    ),
                ),
                None => (
                    requested.last().copied().unwrap_or_default(),
                    format!(
                        "the bitmap read answered {} pools, {} were asked in sample group {fetched}..{group_end}; every asked pool answered, so an unasked pool was included",
                        snapshots.len(),
                        group.len()
                    ),
                ),
            };
            return Err(V4ReplayVerifyError::BitmapMismatch {
                pool_id,
                tick: None,
                detail,
            });
        }
        for (position, &index) in group.iter().enumerate() {
            progress.check_cancel()?;
            let pool = &pools[index];
            let scalar = &scalars[index];
            let snapshot = &snapshots[position];
            let current_tick =
                i32::try_from(scalar.slot0.tick).map_err(|_| V4ReplayVerifyError::Slot0Tick {
                    pool_id: pool.pool_id,
                })?;
            let ticks = replay_pool_ticks(sidecar, manager, pool.pool_id)?;
            let rows = check_replayed_pool(
                pool.pool_id,
                pool.key.tick_spacing,
                current_tick,
                scalar.liquidity,
                &ticks,
            )?;
            let replayed: BrownMap<i32, (i128, u128)> = rows
                .iter()
                .map(|(tick, net, gross)| (*tick, (*net, *gross)))
                .collect();
            for (tick, net, gross) in &rows {
                match snapshot.liquidity_map.ticks.get(tick) {
                    None => {
                        return Err(V4ReplayVerifyError::BitmapMismatch {
                            pool_id: pool.pool_id,
                            tick: Some(*tick),
                            detail: "the replayed tick is not initialized on chain".to_string(),
                        });
                    }
                    Some(info)
                        if info.liquidity_net != *net
                            || info.liquidity_gross.to::<u128>() != *gross =>
                    {
                        return Err(V4ReplayVerifyError::BitmapMismatch {
                            pool_id: pool.pool_id,
                            tick: Some(*tick),
                            detail: format!(
                                "replayed net {net} gross {gross}, on-chain net {} gross {}",
                                info.liquidity_net, info.liquidity_gross
                            ),
                        });
                    }
                    Some(_) => {}
                }
            }
            let mut extra: Vec<i32> = snapshot
                .liquidity_map
                .ticks
                .keys()
                .filter(|tick| !replayed.contains_key(*tick))
                .copied()
                .collect();
            extra.sort_unstable();
            if let Some(tick) = extra.first() {
                return Err(V4ReplayVerifyError::BitmapMismatch {
                    pool_id: pool.pool_id,
                    tick: Some(*tick),
                    detail: "an on-chain initialized tick is missing from the replay".to_string(),
                });
            }
            progress.bitmap_samples_completed += 1;
            progress.report();
        }
        fetched = group_end;
    }
    Ok(sample.len())
}

/// Collect one pool's stored deltas into its per-tick accumulation, without the
/// merge: the bootstrap's in-slice reconstruction reads exactly the rows it is
/// about to write and rechecks them with `check_replayed_pool`.
///
/// # Errors
///
/// The sidecar read failure, a row naming another pool than the one requested, or
/// an accumulation that overflows `I256`.
pub(crate) fn replay_pool_ticks(
    sidecar: &V4ReplaySidecar,
    manager: Address,
    pool_id: B256,
) -> Result<AccumulatedTicks, V4ReplayVerifyError> {
    let mut ticks: AccumulatedTicks = BrownMap::new();
    let mut failure: Option<V4ReplayVerifyError> = None;
    let visited = sidecar.visit_deltas_for_pool(manager, pool_id, &mut |record| {
        if failure.is_some() {
            return Err(stopped());
        }
        if record.manager != manager || record.pool_id != pool_id {
            failure = Some(V4ReplayVerifyError::OrphanPool {
                manager: record.manager,
                pool_id: record.pool_id,
            });
            return Err(stopped());
        }
        let prior = ticks
            .get(&record.tick)
            .copied()
            .unwrap_or((I256::ZERO, I256::ZERO));
        let net = prior.0.checked_add(record.net);
        let gross = prior.1.checked_add(record.gross);
        match (net, gross) {
            (Some(net), Some(gross)) => {
                ticks.insert(record.tick, (net, gross));
                Ok(())
            }
            _ => {
                failure = Some(V4ReplayVerifyError::Overflow {
                    pool_id,
                    tick: record.tick,
                });
                Err(stopped())
            }
        }
    });
    if let Some(error) = failure {
        return Err(error);
    }
    visited?;
    Ok(ticks)
}

/// Check one pool's per-tick replay against Slot0's current tick and active
/// liquidity, and return the live rows in ascending tick order as
/// `(tick, net, gross)` at their storage widths.
///
/// A row whose final net and gross are both zero is dropped: a position opened and
/// closed inside the replayed window leaves no initialized tick. Rows whose net and
/// gross disagree on liveness, rows outside the grid or off the registry spacing,
/// a net that does not sum to zero, a negative or over-wide gross, a net wider than
/// `int128`, and a prefix through Slot0's tick that is not the active liquidity
/// are all refusals.
///
/// # Errors
///
/// [`V4ReplayVerifyError`] as listed above.
pub(crate) fn check_replayed_pool(
    pool_id: B256,
    tick_spacing: i32,
    current_tick: i32,
    active_liquidity: u128,
    ticks: &AccumulatedTicks,
) -> Result<Vec<(i32, i128, u128)>, V4ReplayVerifyError> {
    let mut ordered: Vec<(i32, I256, I256)> = ticks
        .iter()
        .map(|(tick, (net, gross))| (*tick, *net, *gross))
        .collect();
    ordered.sort_unstable_by_key(|(tick, ..)| *tick);
    let mut rows = Vec::with_capacity(ordered.len());
    let mut total = I256::ZERO;
    let mut prefix = I256::ZERO;
    for (tick, net, gross) in ordered {
        if !(V4_MIN_TICK..=V4_MAX_TICK).contains(&tick) {
            return Err(V4ReplayVerifyError::TickOutOfDomain { pool_id, tick });
        }
        if tick_spacing <= 0 || tick % tick_spacing != 0 {
            return Err(V4ReplayVerifyError::TickOffSpacing {
                pool_id,
                tick,
                tick_spacing,
            });
        }
        if gross.is_zero() {
            // Gross is the sum of the position liquidity naming the tick, so a tick
            // with no gross cannot carry net. A zero-gross tick is dropped: a mint
            // and its matching burn leave no initialized row.
            if !net.is_zero() {
                return Err(V4ReplayVerifyError::ZeroGrossMismatch { pool_id, tick });
            }
            continue;
        }
        // Gross is non-negative here. Net may legitimately be zero: one position's
        // lower tick can be another position's upper tick at equal size, and the
        // bitmap reader keeps that initialized tick with its gross, so the replayed
        // map keeps it too.
        if gross.is_negative() {
            return Err(V4ReplayVerifyError::NegativeGross { pool_id, tick });
        }
        let net_i128 =
            i128::try_from(net).map_err(|_| V4ReplayVerifyError::Overflow { pool_id, tick })?;
        let gross_u128 = u128::try_from(gross.into_raw())
            .map_err(|_| V4ReplayVerifyError::Overflow { pool_id, tick })?;
        total = total
            .checked_add(net)
            .ok_or(V4ReplayVerifyError::Overflow { pool_id, tick })?;
        if tick <= current_tick {
            prefix = prefix
                .checked_add(net)
                .ok_or(V4ReplayVerifyError::Overflow { pool_id, tick })?;
        }
        rows.push((tick, net_i128, gross_u128));
    }
    if !total.is_zero() {
        return Err(V4ReplayVerifyError::NetSum {
            pool_id,
            sum: total.to_string(),
        });
    }
    if prefix.is_negative() || prefix.into_raw() != U256::from(active_liquidity) {
        return Err(V4ReplayVerifyError::Prefix {
            pool_id,
            tick: current_tick,
            prefix: prefix.to_string(),
            active_liquidity,
        });
    }
    Ok(rows)
}

/// Turn one pool's live rows into the timestamped tick map the bootstrap writes.
pub(crate) fn replayed_tick_map(
    rows: &[(i32, i128, u128)],
    block: u64,
) -> BrownMap<i32, degenbot_db::ApplyLiquidityAtTick> {
    rows.iter()
        .map(|(tick, net, gross)| {
            (
                *tick,
                degenbot_db::ApplyLiquidityAtTick {
                    liquidity_net: *net,
                    liquidity_gross: alloy::primitives::U128::from(*gross),
                    block,
                },
            )
        })
        .collect()
}

#[cfg(test)]
#[expect(clippy::expect_used, clippy::panic)]
pub(crate) mod test_support {
    //! Offline fixtures for the replay verifier and the bootstrap's replay arm: a
    //! completed in-memory sidecar, a registry, and a scripted scalar transport that
    //! answers the grouped V4 slot0/liquidity read from a slot -> word map.

    use std::collections::HashMap;

    use alloy::dyn_abi::{DynSolType, DynSolValue};
    use alloy::primitives::{Address, Bytes, B256, I256, U256};
    use degenbot_core::errors::{ProviderError, ProviderResult};
    use degenbot_db::v4_replay_sidecar::{
        RangeCommit, ReplayIdentity, V4ReplayDelta, V4ReplaySidecar,
    };
    use degenbot_decoders::v4_modify_liquidity_decoder::V4_MODIFY_LIQUIDITY_TOPIC;
    use degenbot_pools::{
        encode_v4_liquidity_slot, encode_v4_slot0, encode_v4_tick_info_slot, v4_liquidity_slot,
        v4_pool_id, v4_pool_state_base_slot, v4_slot0_slot, v4_tick_bitmap_word_slot,
        v4_tick_mapping_slot, TickInfo, V4PoolKey, V4Slot0Parts,
    };
    use degenbot_rpc::abi::ContractRead;
    use degenbot_rpc::multicall3::{AGGREGATE3_SELECTOR, MULTICALL3_ADDRESS};
    use degenbot_rpc::V4PoolSnapshotSpec;

    use crate::registry::{DiscoveredIdentitySet, DiscoveredPoolIdentity};

    /// The chain every fixture names.
    pub(crate) const CHAIN_ID: u64 = 1;
    /// The manager's deployment block.
    pub(crate) const DEPLOY_BLOCK: u64 = 100;
    /// The replay window's first block.
    pub(crate) const FROM_BLOCK: u64 = 100;
    /// The replay's pinned block.
    pub(crate) const PIN_BLOCK: u64 = 200;

    /// The extsload(bytes32[]) selector, the one production read the fixture answers.
    const EXTSLOAD_SELECTOR: [u8; 4] = [0xdb, 0xd0, 0x35, 0xff];

    /// The fixture PoolManager.
    pub(crate) fn manager() -> Address {
        Address::repeat_byte(0x11)
    }

    /// The fixture pin hash: the sidecar's, the registry's, and the anchor's.
    pub(crate) fn pin_hash() -> B256 {
        B256::repeat_byte(0x22)
    }

    /// A deterministic per-range digest.
    pub(crate) fn range_digest() -> B256 {
        B256::repeat_byte(0x33)
    }

    /// A V4 key with a native-zero currency0, so every fixture pool is valid.
    pub(crate) fn pool_key(tick_spacing: i32, fee: u32, currency: u8) -> V4PoolKey {
        V4PoolKey {
            currency0: Address::ZERO,
            currency1: Address::repeat_byte(currency),
            fee,
            tick_spacing,
            hooks: Address::ZERO,
        }
    }

    /// The scalar-read spec a fixture key names.
    pub(crate) fn spec(key: &V4PoolKey) -> V4PoolSnapshotSpec {
        V4PoolSnapshotSpec {
            pool_manager: manager(),
            pool_id: v4_pool_id(key),
            pool_key: key.clone(),
        }
    }

    /// A sidecar identity for the fixture manager and the given window.
    pub(crate) fn identity_at(from_block: u64, pin_block: u64, hash: B256) -> ReplayIdentity {
        ReplayIdentity::new(
            CHAIN_ID,
            manager(),
            V4_MODIFY_LIQUIDITY_TOPIC,
            DEPLOY_BLOCK,
            from_block,
            pin_block,
            hash,
        )
        .expect("fixture identity")
    }

    /// The default fixture identity: deploy 100, window [100, 200].
    pub(crate) fn identity() -> ReplayIdentity {
        identity_at(FROM_BLOCK, PIN_BLOCK, pin_hash())
    }

    /// The same window under another accumulated event.
    pub(crate) fn identity_with_topic(topic: B256) -> ReplayIdentity {
        ReplayIdentity::new(
            CHAIN_ID,
            manager(),
            topic,
            DEPLOY_BLOCK,
            FROM_BLOCK,
            PIN_BLOCK,
            pin_hash(),
        )
        .expect("fixture identity")
    }

    /// A fresh in-memory sidecar under the fixture identity.
    pub(crate) fn sidecar(identity: ReplayIdentity) -> V4ReplaySidecar {
        V4ReplaySidecar::open_in_memory(identity, 1 << 30).expect("in-memory sidecar")
    }

    /// Commit one fixture range with its aggregated deltas.
    pub(crate) fn commit(
        sidecar: &mut V4ReplaySidecar,
        range_start: u64,
        range_end: u64,
        deltas: Vec<V4ReplayDelta>,
    ) {
        let logs = u64::try_from(deltas.len()).expect("fixture log count");
        sidecar
            .commit_range(RangeCommit {
                range_start,
                range_end,
                logs,
                digest: range_digest(),
                bytes: 0,
                requests: 1,
                retries: 0,
                deltas,
            })
            .expect("fixture range commit");
    }

    /// An I256 from an i128 fixture value.
    pub(crate) fn i256(value: i128) -> I256 {
        I256::try_from(value).expect("fixture i256")
    }

    /// One aggregated per-range delta for a fixture pool.
    pub(crate) fn delta(key: &V4PoolKey, tick: i32, net: i128, gross: i128) -> V4ReplayDelta {
        delta_of(v4_pool_id(key), tick, i256(net), i256(gross))
    }

    /// One aggregated per-range delta naming a pool id directly.
    pub(crate) fn delta_of(pool_id: B256, tick: i32, net: I256, gross: I256) -> V4ReplayDelta {
        V4ReplayDelta {
            manager: manager(),
            pool_id,
            tick,
            net,
            gross,
        }
    }

    /// A registry naming each fixture key at its creation block.
    pub(crate) fn registry(
        pools: Vec<(V4PoolKey, u64)>,
        target_block: u64,
        target_hash: B256,
    ) -> DiscoveredIdentitySet {
        DiscoveredIdentitySet {
            target_block,
            target_hash,
            pools: pools
                .into_iter()
                .map(|(key, created_block)| DiscoveredPoolIdentity::V4 {
                    manager: manager(),
                    pool_id: v4_pool_id(&key),
                    key,
                    created_block,
                })
                .collect(),
        }
    }

    /// A registry at the fixture pin, every key created at the given block.
    pub(crate) fn registry_at(keys: &[V4PoolKey], created_block: u64) -> DiscoveredIdentitySet {
        registry(
            keys.iter()
                .cloned()
                .map(|key| (key, created_block))
                .collect(),
            PIN_BLOCK,
            pin_hash(),
        )
    }

    /// A scripted scalar transport: PoolManager storage words keyed by slot.
    #[derive(Debug, Default)]
    pub(crate) struct ScalarTransport {
        words: HashMap<(Address, U256), U256>,
    }

    impl ScalarTransport {
        /// An empty transport: any read fails as an unexpected call.
        pub(crate) fn new() -> Self {
            Self::default()
        }

        /// Answer one pool's slot0/liquidity pair at the given tick and liquidity.
        pub(crate) fn pool(
            &mut self,
            spec: &V4PoolSnapshotSpec,
            current_tick: i32,
            liquidity: u128,
        ) {
            let state = v4_pool_state_base_slot(spec.pool_id);
            self.words.insert(
                (spec.pool_manager, v4_slot0_slot(state)),
                encode_v4_slot0(V4Slot0Parts {
                    sqrt_price_x96: U256::from(1_u64) << 96,
                    tick: current_tick,
                    protocol_fee: 0,
                    lp_fee: spec.pool_key.fee,
                }),
            );
            self.words.insert(
                (spec.pool_manager, v4_liquidity_slot(state)),
                encode_v4_liquidity_slot(liquidity),
            );
        }

        /// Answer one pool's pair, in builder form.
        pub(crate) fn with_pool(
            mut self,
            spec: &V4PoolSnapshotSpec,
            current_tick: i32,
            liquidity: u128,
        ) -> Self {
            self.pool(spec, current_tick, liquidity);
            self
        }

        /// Script one pool's on-chain tick book: a zero word for every bitmap word
        /// in the spacing-bounded domain, the initialized bits set, and each
        /// tick's packed gross/net word — exactly what the bitmap gate reads.
        pub(crate) fn pool_ticks(&mut self, spec: &V4PoolSnapshotSpec, rows: &[(i32, i128, u128)]) {
            let state = v4_pool_state_base_slot(spec.pool_id);
            let spacing = spec.pool_key.tick_spacing;
            let max_word = (super::V4_MAX_TICK / spacing) / 256 + 2;
            for word in -max_word..=max_word {
                let word_pos = i16::try_from(word).expect("fixture bitmap word fits i16");
                self.words.insert(
                    (spec.pool_manager, v4_tick_bitmap_word_slot(word_pos, state)),
                    U256::ZERO,
                );
            }
            for &(tick, net, gross) in rows {
                let compressed = tick / spacing;
                let word_pos =
                    i16::try_from(compressed.div_euclid(256)).expect("fixture word fits i16");
                let bit =
                    u32::try_from(compressed.rem_euclid(256)).expect("a bitmap bit index fits u32");
                let slot = (spec.pool_manager, v4_tick_bitmap_word_slot(word_pos, state));
                let word = self.words.entry(slot).or_insert(U256::ZERO);
                *word |= U256::from(1_u64) << bit;
                self.words.insert(
                    (spec.pool_manager, v4_tick_mapping_slot(tick, state)),
                    encode_v4_tick_info_slot(&TickInfo {
                        liquidity_gross: alloy::primitives::U128::from(gross),
                        liquidity_net: net,
                        block: 0,
                    }),
                );
            }
        }

        /// Script one pool's tick book, in builder form.
        pub(crate) fn with_ticks(
            mut self,
            spec: &V4PoolSnapshotSpec,
            rows: &[(i32, i128, u128)],
        ) -> Self {
            self.pool_ticks(spec, rows);
            self
        }

        /// Decode one extsload sub-call into its answer, or nothing for a slot the
        /// fixture never scripted (answered as a reverted sub-call).
        fn extsload(&self, manager: Address, calldata: &[u8]) -> Option<Vec<u8>> {
            if calldata.get(..4)? != EXTSLOAD_SELECTOR.as_slice() {
                return None;
            }
            let head = calldata.get(4..)?;
            if U256::from_be_slice(head.get(..32)?) != U256::from(32_u8) {
                return None;
            }
            let count = usize::try_from(U256::from_be_slice(head.get(32..64)?)).ok()?;
            let body = head.get(64..)?;
            if body.len() != count.checked_mul(32)? {
                return None;
            }
            let mut words = Vec::with_capacity(count);
            for chunk in body.chunks_exact(32) {
                words.push(*self.words.get(&(manager, U256::from_be_slice(chunk)))?);
            }
            Some(
                DynSolValue::Array(
                    words
                        .into_iter()
                        .map(|word| {
                            DynSolValue::FixedBytes(B256::from(word.to_be_bytes::<32>()), 32)
                        })
                        .collect(),
                )
                .abi_encode(),
            )
        }
    }

    fn unexpected(message: String) -> ProviderError {
        ProviderError::ConnectionFailed { message }
    }

    impl ContractRead for ScalarTransport {
        async fn call(
            &self,
            to: Address,
            data: Bytes,
            _block: Option<u64>,
        ) -> ProviderResult<Bytes> {
            if to != MULTICALL3_ADDRESS || data.get(..4) != Some(AGGREGATE3_SELECTOR.as_slice()) {
                return Err(unexpected(format!(
                    "the fixture answers Multicall3 aggregate3 only, got a call to {to}"
                )));
            }
            let ty: DynSolType = "(address,bool,bytes)[]"
                .parse()
                .map_err(|error| unexpected(format!("aggregate3 type: {error}")))?;
            let decoded = ty
                .abi_decode(data.get(4..).unwrap_or_default())
                .map_err(|error| unexpected(format!("aggregate3 calldata: {error}")))?;
            let DynSolValue::Array(items) = decoded else {
                return Err(unexpected("aggregate3 calldata was not an array".into()));
            };
            let mut rows = Vec::with_capacity(items.len());
            for item in items {
                let DynSolValue::Tuple(fields) = item else {
                    return Err(unexpected("aggregate3 item was not a tuple".into()));
                };
                let (Some(DynSolValue::Address(target)), Some(DynSolValue::Bytes(inner))) =
                    (fields.first(), fields.get(2))
                else {
                    return Err(unexpected(
                        "aggregate3 item was not (address,bool,bytes)".into(),
                    ));
                };
                let (ok, payload) = match self.extsload(*target, inner) {
                    Some(payload) => (true, payload),
                    None => (false, Vec::new()),
                };
                rows.push(DynSolValue::Tuple(vec![
                    DynSolValue::Bool(ok),
                    DynSolValue::Bytes(payload),
                ]));
            }
            Ok(Bytes::from(DynSolValue::Array(rows).abi_encode()))
        }
    }
}

#[cfg(test)]
#[expect(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::test_support::{
        commit, delta, identity, identity_at, identity_with_topic, manager, pin_hash, pool_key,
        registry, registry_at, sidecar, spec, ScalarTransport, CHAIN_ID, FROM_BLOCK, PIN_BLOCK,
    };
    use super::*;
    use crate::registry::DiscoveredPoolIdentity;
    use degenbot_db::v4_replay_sidecar::V4ReplaySidecar;
    use degenbot_pools::v4_pool_id;

    const IN_FLIGHT: NonZeroUsize = NonZeroUsize::MIN;

    async fn verify(
        transport: &ScalarTransport,
        sidecar: &V4ReplaySidecar,
        registry: &DiscoveredIdentitySet,
    ) -> Result<V4ReplayVerification, V4ReplayVerifyError> {
        verify_v4_replay_sidecar(
            transport,
            sidecar,
            CHAIN_ID,
            PIN_BLOCK,
            manager(),
            registry,
            IN_FLIGHT,
        )
        .await
    }

    #[tokio::test]
    async fn every_registry_pool_verifies_its_prefix_at_several_current_ticks() {
        let key = pool_key(60, 3_000, 1);
        let mut fixture = sidecar(identity());
        commit(
            &mut fixture,
            FROM_BLOCK,
            150,
            vec![delta(&key, -120, 100, 100), delta(&key, 120, -150, 150)],
        );
        commit(&mut fixture, 151, PIN_BLOCK, vec![delta(&key, 0, 50, 50)]);
        fixture
            .mark_complete()
            .expect("the fixture window is gapless");
        let registry = registry_at(&[key.clone()], FROM_BLOCK);

        for (current_tick, liquidity) in [
            (-200_i32, 0_u128),
            (-120, 100),
            (-1, 100),
            (0, 150),
            (119, 150),
            (200, 0),
        ] {
            let transport = ScalarTransport::new()
                .with_pool(&spec(&key), current_tick, liquidity)
                .with_ticks(
                    &spec(&key),
                    &[(-120, 100, 100), (0, 50, 50), (120, -150, 150)],
                );
            let verification = verify(&transport, &fixture, &registry)
                .await
                .expect("a consistent replay verifies at every current tick");
            assert_eq!(verification.pools_verified, 1);
            assert_eq!(verification.pools_without_deltas, 0);
            assert_eq!(verification.ticks_verified, 3);
            assert_eq!(verification.deltas_visited, 3);
            assert_eq!(verification.ranges_verified, 2);
            assert_eq!(verification.logs_replayed, 3);
            assert_eq!(verification.pin_block, PIN_BLOCK);
            assert_eq!(verification.pin_hash, pin_hash());
            assert_eq!(verification.manager, manager());
        }
    }

    #[tokio::test]
    async fn a_mint_and_its_matching_burn_leave_no_tick_row() {
        let key = pool_key(60, 500, 2);
        let pool_id = v4_pool_id(&key);
        let mut fixture = sidecar(identity());
        commit(
            &mut fixture,
            FROM_BLOCK,
            150,
            vec![delta(&key, -60, 40, 40)],
        );
        commit(
            &mut fixture,
            151,
            PIN_BLOCK,
            vec![delta(&key, -60, -40, -40)],
        );
        fixture
            .mark_complete()
            .expect("the fixture window is gapless");
        let registry = registry_at(&[key.clone()], FROM_BLOCK);
        let transport = ScalarTransport::new()
            .with_pool(&spec(&key), 0, 0)
            .with_ticks(&spec(&key), &[]);

        let verification = verify(&transport, &fixture, &registry)
            .await
            .expect("a closed position is a consistent book");
        assert_eq!(verification.deltas_visited, 2);
        assert_eq!(
            verification.ticks_verified, 0,
            "the zero-gross tick is dropped rather than written"
        );

        let ticks = replay_pool_ticks(&fixture, manager(), pool_id).expect("fixture read");
        let rows = check_replayed_pool(pool_id, 60, 0, 0, &ticks).expect("fixture book");
        assert!(rows.is_empty());
    }

    #[tokio::test]
    async fn a_tick_with_zero_net_but_positive_gross_keeps_its_row() {
        let key = pool_key(60, 3_000, 16);
        let pool_id = v4_pool_id(&key);
        let mut fixture = sidecar(identity());
        // One position's lower tick is another's upper tick at equal size: the tick
        // has gross 20 and net 0, and the bitmap reader keeps it. Dropping it would
        // make the replayed map diverge from the bitmap map on a real book.
        commit(
            &mut fixture,
            FROM_BLOCK,
            PIN_BLOCK,
            vec![
                delta(&key, -120, 20, 20),
                delta(&key, 0, 0, 20),
                delta(&key, 120, -20, 20),
            ],
        );
        fixture.mark_complete().expect("gapless");
        let registry = registry_at(&[key.clone()], FROM_BLOCK);
        let transport = ScalarTransport::new()
            .with_pool(&spec(&key), 30, 20)
            .with_ticks(&spec(&key), &[(-120, 20, 20), (0, 0, 20), (120, -20, 20)]);

        let verification = verify(&transport, &fixture, &registry)
            .await
            .expect("a balanced tick is a real initialized tick");
        assert_eq!(verification.ticks_verified, 3);

        let ticks = replay_pool_ticks(&fixture, manager(), pool_id).expect("fixture read");
        let rows = check_replayed_pool(pool_id, 60, 30, 20, &ticks).expect("fixture book");
        assert_eq!(
            rows,
            vec![(-120, 20_i128, 20_u128), (0, 0, 20), (120, -20, 20)]
        );
    }

    #[tokio::test]
    async fn a_pool_without_deltas_must_hold_no_active_liquidity() {
        let active = pool_key(60, 3_000, 3);
        let quiet = pool_key(10, 500, 4);
        let mut fixture = sidecar(identity());
        commit(
            &mut fixture,
            FROM_BLOCK,
            PIN_BLOCK,
            vec![delta(&active, -60, 25, 25), delta(&active, 60, -25, 25)],
        );
        fixture
            .mark_complete()
            .expect("the fixture window is gapless");
        let registry = registry_at(&[active.clone(), quiet.clone()], FROM_BLOCK);

        let transport = ScalarTransport::new()
            .with_pool(&spec(&active), 0, 25)
            .with_pool(&spec(&quiet), -10, 0)
            .with_ticks(&spec(&active), &[(-60, 25, 25), (60, -25, 25)])
            .with_ticks(&spec(&quiet), &[]);
        let verification = verify(&transport, &fixture, &registry)
            .await
            .expect("an untouched pool is verified as an empty book");
        assert_eq!(verification.pools_verified, 2);
        assert_eq!(verification.pools_without_deltas, 1);
        assert_eq!(verification.ticks_verified, 2);

        let lying = ScalarTransport::new()
            .with_pool(&spec(&active), 0, 25)
            .with_pool(&spec(&quiet), -10, 5);
        let error = verify(&lying, &fixture, &registry)
            .await
            .expect_err("a pool with no deltas cannot hold active liquidity");
        assert!(
            matches!(
                error,
                V4ReplayVerifyError::Prefix {
                    active_liquidity: 5,
                    ..
                }
            ),
            "got {error:?}"
        );
    }

    #[tokio::test]
    async fn an_orphan_pool_refuses() {
        let known = pool_key(60, 3_000, 5);
        let foreign = pool_key(60, 3_000, 6);
        let mut fixture = sidecar(identity());
        commit(
            &mut fixture,
            FROM_BLOCK,
            PIN_BLOCK,
            vec![delta(&foreign, 0, 1, 1), delta(&foreign, 60, -1, 1)],
        );
        fixture
            .mark_complete()
            .expect("the fixture window is gapless");
        let registry = registry_at(&[known.clone()], FROM_BLOCK);
        let transport = ScalarTransport::new().with_pool(&spec(&known), 0, 0);

        let error = verify(&transport, &fixture, &registry)
            .await
            .expect_err("a delta for a pool the registry does not name is an orphan");
        assert!(
            matches!(error, V4ReplayVerifyError::OrphanPool { pool_id, .. } if pool_id == v4_pool_id(&foreign)),
            "got {error:?}"
        );
    }

    #[tokio::test]
    async fn a_net_that_does_not_sum_to_zero_refuses() {
        let key = pool_key(60, 3_000, 7);
        let mut fixture = sidecar(identity());
        commit(
            &mut fixture,
            FROM_BLOCK,
            PIN_BLOCK,
            vec![delta(&key, -60, 10, 10), delta(&key, 60, -9, 10)],
        );
        fixture
            .mark_complete()
            .expect("the fixture window is gapless");
        let registry = registry_at(&[key.clone()], FROM_BLOCK);
        let transport = ScalarTransport::new().with_pool(&spec(&key), 0, 10);

        let error = verify(&transport, &fixture, &registry)
            .await
            .expect_err("an unbalanced book refuses");
        assert!(
            matches!(&error, V4ReplayVerifyError::NetSum { sum, .. } if sum == "1"),
            "got {error:?}"
        );
    }

    #[tokio::test]
    async fn a_tick_outside_the_grid_or_off_the_spacing_refuses() {
        let spaced = pool_key(60, 3_000, 8);
        let registry = registry_at(&[spaced.clone()], FROM_BLOCK);

        let mut out_of_domain = sidecar(identity());
        commit(
            &mut out_of_domain,
            FROM_BLOCK,
            PIN_BLOCK,
            vec![
                delta(&spaced, V4_MAX_TICK + 1, 1, 1),
                delta(&spaced, 0, -1, 1),
            ],
        );
        out_of_domain.mark_complete().expect("gapless");
        let transport = ScalarTransport::new().with_pool(&spec(&spaced), 0, 0);
        let error = verify(&transport, &out_of_domain, &registry)
            .await
            .expect_err("a tick above MAX_TICK is outside the grid");
        assert!(
            matches!(error, V4ReplayVerifyError::TickOutOfDomain { tick, .. } if tick == V4_MAX_TICK + 1),
            "got {error:?}"
        );

        let mut off_spacing = sidecar(identity());
        commit(
            &mut off_spacing,
            FROM_BLOCK,
            PIN_BLOCK,
            vec![delta(&spaced, 61, 1, 1), delta(&spaced, 60, -1, 1)],
        );
        off_spacing.mark_complete().expect("gapless");
        let transport = ScalarTransport::new().with_pool(&spec(&spaced), 0, 0);
        let error = verify(&transport, &off_spacing, &registry)
            .await
            .expect_err("a tick that is not a multiple of the registry spacing refuses");
        assert!(
            matches!(
                error,
                V4ReplayVerifyError::TickOffSpacing {
                    tick: 61,
                    tick_spacing: 60,
                    ..
                }
            ),
            "got {error:?}"
        );
    }

    #[tokio::test]
    async fn a_negative_or_inconsistent_gross_refuses() {
        let key = pool_key(60, 3_000, 9);
        let registry = registry_at(&[key.clone()], FROM_BLOCK);

        let mut negative = sidecar(identity());
        commit(
            &mut negative,
            FROM_BLOCK,
            PIN_BLOCK,
            vec![delta(&key, -60, 10, -10), delta(&key, 60, -10, 10)],
        );
        negative.mark_complete().expect("gapless");
        let transport = ScalarTransport::new().with_pool(&spec(&key), 0, 10);
        let error = verify(&transport, &negative, &registry)
            .await
            .expect_err("a final negative gross is a refusal");
        assert!(
            matches!(error, V4ReplayVerifyError::NegativeGross { tick: -60, .. }),
            "got {error:?}"
        );

        let mut mismatched = sidecar(identity());
        commit(
            &mut mismatched,
            FROM_BLOCK,
            PIN_BLOCK,
            vec![delta(&key, -60, 10, 0), delta(&key, 60, -10, 10)],
        );
        mismatched.mark_complete().expect("gapless");
        let error = verify(&transport, &mismatched, &registry)
            .await
            .expect_err("net and gross must agree on liveness");
        assert!(
            matches!(
                error,
                V4ReplayVerifyError::ZeroGrossMismatch { tick: -60, .. }
            ),
            "got {error:?}"
        );
    }

    #[tokio::test]
    async fn a_net_wider_than_int128_refuses() {
        let key = pool_key(60, 3_000, 10);
        let mut fixture = sidecar(identity());
        commit(
            &mut fixture,
            FROM_BLOCK,
            150,
            vec![delta(&key, -60, i128::MAX, 10)],
        );
        commit(&mut fixture, 151, PIN_BLOCK, vec![delta(&key, -60, 1, 10)]);
        fixture.mark_complete().expect("gapless");
        let registry = registry_at(&[key.clone()], FROM_BLOCK);
        let transport = ScalarTransport::new().with_pool(&spec(&key), 0, 0);

        let error = verify(&transport, &fixture, &registry)
            .await
            .expect_err("a net wider than int128 cannot be written");
        assert!(
            matches!(error, V4ReplayVerifyError::Overflow { tick: -60, .. }),
            "got {error:?}"
        );
    }

    #[tokio::test]
    async fn an_incomplete_sidecar_refuses() {
        let key = pool_key(60, 3_000, 11);
        let registry = registry_at(&[key.clone()], FROM_BLOCK);
        let transport = ScalarTransport::new().with_pool(&spec(&key), 0, 0);

        let scanning = sidecar(identity());
        let error = verify(&transport, &scanning, &registry)
            .await
            .expect_err("a scanning sidecar is not a completeness proof");
        assert!(
            matches!(&error, V4ReplayVerifyError::Incomplete { status } if status == "scanning"),
            "got {error:?}"
        );

        let mut failed = sidecar(identity());
        failed.mark_failed().expect("a scanning sidecar can fail");
        let error = verify(&transport, &failed, &registry)
            .await
            .expect_err("a failed sidecar is not a completeness proof");
        assert!(
            matches!(&error, V4ReplayVerifyError::Incomplete { status } if status == "failed"),
            "got {error:?}"
        );
    }

    #[tokio::test]
    async fn every_identity_mismatch_refuses() {
        let key = pool_key(60, 3_000, 12);
        let mut fixture = sidecar(identity());
        commit(
            &mut fixture,
            FROM_BLOCK,
            PIN_BLOCK,
            vec![delta(&key, 0, 0, 0)],
        );
        fixture.mark_complete().expect("an empty window is gapless");
        let allowed = registry_at(&[key.clone()], FROM_BLOCK);
        let transport = ScalarTransport::new().with_pool(&spec(&key), 0, 0);

        let error = verify_v4_replay_sidecar(
            &transport,
            &fixture,
            CHAIN_ID + 1,
            PIN_BLOCK,
            manager(),
            &allowed,
            IN_FLIGHT,
        )
        .await
        .expect_err("another chain refuses");
        assert!(
            matches!(error, V4ReplayVerifyError::ChainId { .. }),
            "got {error:?}"
        );

        let foreign_manager = Address::repeat_byte(0x77);
        let error = verify_v4_replay_sidecar(
            &transport,
            &fixture,
            CHAIN_ID,
            PIN_BLOCK,
            foreign_manager,
            &allowed,
            IN_FLIGHT,
        )
        .await
        .expect_err("another manager refuses");
        assert!(
            matches!(error, V4ReplayVerifyError::Manager { .. }),
            "got {error:?}"
        );

        let mut wrong_topic = sidecar(identity_with_topic(B256::repeat_byte(0x99)));
        commit(
            &mut wrong_topic,
            FROM_BLOCK,
            PIN_BLOCK,
            vec![delta(&key, 0, 0, 0)],
        );
        wrong_topic.mark_complete().expect("gapless");
        let error = verify(&transport, &wrong_topic, &allowed)
            .await
            .expect_err("another accumulated event refuses");
        assert!(
            matches!(error, V4ReplayVerifyError::Topic { .. }),
            "got {error:?}"
        );

        let error = verify_v4_replay_sidecar(
            &transport,
            &fixture,
            CHAIN_ID,
            PIN_BLOCK + 1,
            manager(),
            &allowed,
            IN_FLIGHT,
        )
        .await
        .expect_err("a run block the sidecar does not pin refuses");
        assert!(
            matches!(error, V4ReplayVerifyError::RunBlock { .. }),
            "got {error:?}"
        );

        let other_block = registry(vec![(key.clone(), FROM_BLOCK)], PIN_BLOCK + 1, pin_hash());
        let error = verify(&transport, &fixture, &other_block)
            .await
            .expect_err("a registry built at another block refuses");
        assert!(
            matches!(error, V4ReplayVerifyError::RegistryTargetBlock { .. }),
            "got {error:?}"
        );

        let other_hash = registry(
            vec![(key.clone(), FROM_BLOCK)],
            PIN_BLOCK,
            B256::repeat_byte(0x44),
        );
        let error = verify(&transport, &fixture, &other_hash)
            .await
            .expect_err("a registry built on another branch refuses");
        assert!(
            matches!(error, V4ReplayVerifyError::RegistryTargetHash { .. }),
            "got {error:?}"
        );
    }

    #[tokio::test]
    async fn a_pool_created_before_the_window_refuses() {
        let key = pool_key(60, 3_000, 13);
        let mut fixture = sidecar(identity_at(FROM_BLOCK + 10, PIN_BLOCK, pin_hash()));
        commit(&mut fixture, FROM_BLOCK + 10, PIN_BLOCK, vec![]);
        fixture.mark_complete().expect("gapless");
        let registry = registry_at(&[key.clone()], FROM_BLOCK);
        let transport = ScalarTransport::new().with_pool(&spec(&key), 0, 0);

        let error = verify(&transport, &fixture, &registry)
            .await
            .expect_err("a pool older than the replay window refuses");
        assert!(
            matches!(
                error,
                V4ReplayVerifyError::PoolBeforeWindow {
                    created_block: FROM_BLOCK,
                    from_block,
                    ..
                } if from_block == FROM_BLOCK + 10
            ),
            "got {error:?}"
        );
    }

    #[tokio::test]
    async fn a_duplicated_or_non_v4_registry_refuses() {
        let key = pool_key(60, 3_000, 14);
        let mut fixture = sidecar(identity());
        commit(&mut fixture, FROM_BLOCK, PIN_BLOCK, vec![]);
        fixture.mark_complete().expect("gapless");
        let transport = ScalarTransport::new().with_pool(&spec(&key), 0, 0);

        let doubled = registry(
            vec![(key.clone(), FROM_BLOCK), (key.clone(), FROM_BLOCK)],
            PIN_BLOCK,
            pin_hash(),
        );
        let error = verify(&transport, &fixture, &doubled)
            .await
            .expect_err("one pool named twice refuses");
        assert!(
            matches!(error, V4ReplayVerifyError::DuplicateRegistryPool { .. }),
            "got {error:?}"
        );

        let v3 = DiscoveredIdentitySet {
            target_block: PIN_BLOCK,
            target_hash: pin_hash(),
            pools: vec![DiscoveredPoolIdentity::V3 {
                address: Address::repeat_byte(0x55),
                created_block: FROM_BLOCK,
            }],
        };
        let error = verify(&transport, &fixture, &v3)
            .await
            .expect_err("a V3 registry cannot be replayed");
        assert!(
            matches!(error, V4ReplayVerifyError::NotV4Registry),
            "got {error:?}"
        );
    }

    #[tokio::test]
    async fn an_unscripted_scalar_read_refuses() {
        let key = pool_key(60, 3_000, 15);
        let mut fixture = sidecar(identity());
        commit(&mut fixture, FROM_BLOCK, PIN_BLOCK, vec![]);
        fixture.mark_complete().expect("gapless");
        let registry = registry_at(&[key], FROM_BLOCK);

        let transport = ScalarTransport::new();
        let error = verify(&transport, &fixture, &registry)
            .await
            .expect_err("an unscripted scalar read is a read failure");
        assert!(
            matches!(error, V4ReplayVerifyError::Provider(_)),
            "got {error:?}"
        );
    }

    #[tokio::test]
    async fn an_equal_and_opposite_missing_corpus_above_the_current_tick_fails_the_bitmap_gate() {
        let key = pool_key(60, 3_000, 21);
        let pool_id = v4_pool_id(&key);
        // The sidecar holds only the base book. The chain additionally holds two
        // positions entirely above the current tick (open 120..180 and 240..300,
        // 100 each) whose events the replay lost as an equal-and-opposite pair:
        // net still sums to zero and the prefix through tick 0 is unchanged, so
        // every arithmetic invariant passes on the replayed book alone.
        let mut fixture = sidecar(identity());
        commit(
            &mut fixture,
            FROM_BLOCK,
            PIN_BLOCK,
            vec![delta(&key, -60, 25, 25), delta(&key, 60, -25, 25)],
        );
        fixture.mark_complete().expect("gapless");
        let registry = registry_at(&[key.clone()], FROM_BLOCK);
        let transport = ScalarTransport::new()
            .with_pool(&spec(&key), 0, 25)
            .with_ticks(
                &spec(&key),
                &[
                    (-60, 25, 25),
                    (60, -25, 25),
                    (120, 100, 100),
                    (180, -100, 100),
                    (240, 100, 100),
                    (300, -100, 100),
                ],
            );

        let ticks = replay_pool_ticks(&fixture, manager(), pool_id).expect("fixture read");
        let rows = check_replayed_pool(pool_id, 60, 0, 25, &ticks)
            .expect("the arithmetic invariants pass on the truncated book");
        assert_eq!(rows, vec![(-60, 25_i128, 25_u128), (60, -25, 25)]);

        let error = verify(&transport, &fixture, &registry)
            .await
            .expect_err("the bitmap gate refuses the missing corpus");
        assert!(
            matches!(
                error,
                V4ReplayVerifyError::BitmapMismatch {
                    tick: Some(120),
                    ..
                }
            ),
            "got {error:?}"
        );
    }

    #[tokio::test]
    async fn cancellation_preset_or_raised_by_progress_returns_typed_cancelled() {
        let key = pool_key(60, 3_000, 22);
        let mut fixture = sidecar(identity());
        commit(
            &mut fixture,
            FROM_BLOCK,
            PIN_BLOCK,
            vec![delta(&key, -60, 25, 25), delta(&key, 60, -25, 25)],
        );
        fixture.mark_complete().expect("gapless");
        let registry = registry_at(&[key.clone()], FROM_BLOCK);
        let transport = ScalarTransport::new()
            .with_pool(&spec(&key), 0, 25)
            .with_ticks(&spec(&key), &[(-60, 25, 25), (60, -25, 25)]);

        let preset = AtomicBool::new(true);
        let error = verify_v4_replay_sidecar_with_controls(
            &transport,
            &fixture,
            CHAIN_ID,
            PIN_BLOCK,
            manager(),
            &registry,
            IN_FLIGHT,
            &preset,
            &NoV4ReplayVerifyProgress,
        )
        .await
        .expect_err("a preset cancel refuses before any claim");
        assert!(
            matches!(error, V4ReplayVerifyError::Cancelled),
            "got {error:?}"
        );

        // A sink that raises the flag on its first report (the first scalar
        // batch) stops the verification before the merge claims anything.
        #[derive(Default)]
        struct RaisingSink {
            cancel: Option<std::sync::Arc<AtomicBool>>,
        }
        impl V4ReplayVerifySink for RaisingSink {
            fn report(&self, _progress: V4ReplayVerifyProgress) {
                if let Some(cancel) = &self.cancel {
                    cancel.store(true, Ordering::SeqCst);
                }
            }
        }
        let flag = std::sync::Arc::new(AtomicBool::new(false));
        let sink = RaisingSink {
            cancel: Some(std::sync::Arc::clone(&flag)),
        };
        let error = verify_v4_replay_sidecar_with_controls(
            &transport,
            &fixture,
            CHAIN_ID,
            PIN_BLOCK,
            manager(),
            &registry,
            IN_FLIGHT,
            &flag,
            &sink,
        )
        .await
        .expect_err("a mid-verification cancel refuses");
        assert!(
            matches!(error, V4ReplayVerifyError::Cancelled),
            "got {error:?}"
        );
    }

    #[tokio::test]
    async fn verification_progress_reports_pools_deltas_and_bitmap_samples() {
        let key = pool_key(60, 3_000, 23);
        let mut fixture = sidecar(identity());
        commit(
            &mut fixture,
            FROM_BLOCK,
            PIN_BLOCK,
            vec![delta(&key, -60, 25, 25), delta(&key, 60, -25, 25)],
        );
        fixture.mark_complete().expect("gapless");
        let registry = registry_at(&[key.clone()], FROM_BLOCK);
        let transport = ScalarTransport::new()
            .with_pool(&spec(&key), 0, 25)
            .with_ticks(&spec(&key), &[(-60, 25, 25), (60, -25, 25)]);

        #[derive(Default)]
        struct RecordingSink {
            reports: std::sync::Mutex<Vec<V4ReplayVerifyProgress>>,
        }
        impl V4ReplayVerifySink for RecordingSink {
            fn report(&self, progress: V4ReplayVerifyProgress) {
                self.reports.lock().expect("recording lock").push(progress);
            }
        }
        let sink = RecordingSink::default();
        let cancel = AtomicBool::new(false);
        let verification = verify_v4_replay_sidecar_with_controls(
            &transport,
            &fixture,
            CHAIN_ID,
            PIN_BLOCK,
            manager(),
            &registry,
            IN_FLIGHT,
            &cancel,
            &sink,
        )
        .await
        .expect("a consistent replay verifies");
        assert_eq!(verification.bitmap_samples_verified, 1);
        let reports = sink.reports.lock().expect("recording lock");
        assert!(!reports.is_empty(), "verification must not run silent");
        let last = reports.last().expect("at least one report");
        assert_eq!(last.pools_total, 1);
        assert_eq!(last.pools_verified, 1);
        assert_eq!(last.deltas_visited, 2);
        assert_eq!(last.bitmap_samples_total, 1);
        assert_eq!(last.bitmap_samples_completed, 1);
        assert_eq!(last.scalars_read, 1);
    }

    #[test]
    fn bitmap_sample_takes_the_top_twenty_then_spreads_to_one_hundred() {
        let mut live = vec![0_usize; 250];
        for (rank, index) in (230..250).enumerate() {
            live[index] = 100 - rank;
        }
        let sample = bitmap_sample_indices(&live);
        assert_eq!(sample.len(), 100);
        for index in 230..250 {
            assert!(sample.contains(&index), "top pool {index} sampled");
        }
        let mut deduped = sample.clone();
        deduped.dedup();
        assert_eq!(sample, deduped, "the sample is sorted and unique");
        assert_eq!(
            sample,
            bitmap_sample_indices(&live),
            "the sample is deterministic"
        );
        assert_eq!(bitmap_sample_indices(&[5, 1]), vec![0, 1]);
        assert!(bitmap_sample_indices(&[]).is_empty());
    }
    /// A transport wrapper counting ContractRead calls, so a test can prove a
    /// fetch group never happened rather than trusting the error alone.
    struct CountingTransport<'a> {
        inner: &'a ScalarTransport,
        calls: std::sync::atomic::AtomicUsize,
    }

    impl ContractRead for CountingTransport<'_> {
        async fn call(
            &self,
            to: Address,
            data: alloy::primitives::Bytes,
            block: Option<u64>,
        ) -> degenbot_core::errors::ProviderResult<alloy::primitives::Bytes> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            <ScalarTransport as ContractRead>::call(self.inner, to, data, block).await
        }
    }

    #[test]
    fn bitmap_group_count_mismatch_names_the_missing_pool() {
        let asked = [
            B256::repeat_byte(0xaa),
            B256::repeat_byte(0xbb),
            B256::repeat_byte(0xcc),
        ];
        assert_eq!(
            bitmap_group_missing_pool(&asked, &[asked[0], asked[2]]),
            Some(asked[1]),
            "the unanswered middle pool is named, not the group's first pool"
        );
        assert_eq!(
            bitmap_group_missing_pool(&asked, &[asked[2], asked[1], asked[0]]),
            None,
            "a complete answer in any order names no missing pool"
        );
        assert_eq!(
            bitmap_group_missing_pool(&asked[..2], &[asked[0], asked[1], B256::repeat_byte(0xdd)]),
            None,
            "an extra unasked answer is attributed to the group range, not a missing pool"
        );
        assert_eq!(
            bitmap_group_missing_pool(&asked, &[]),
            Some(asked[0]),
            "an empty answer names the first asked pool"
        );
    }

    /// A sink that raises the cancel flag once the first bitmap sample has
    /// completed: under the grouped fetch the next group is never fetched,
    /// while a single bulk fetch of the whole sample would already have spent
    /// every snapshot read before the first per-sample check.
    struct BitmapRaisingSink {
        cancel: std::sync::Arc<AtomicBool>,
    }

    impl V4ReplayVerifySink for BitmapRaisingSink {
        fn report(&self, progress: V4ReplayVerifyProgress) {
            if progress.bitmap_samples_completed >= 1 {
                self.cancel.store(true, Ordering::SeqCst);
            }
        }
    }

    #[tokio::test]
    async fn cancellation_stops_the_bitmap_gate_before_the_next_fetch_group() {
        // Twenty quiet pools: the sample is every pool, spanning two fetch
        // groups of sixteen and four. Currency bytes start at one: pool_key
        // names currency1 by repeating the byte, and a zero currency1 would
        // not strictly follow the zero currency0.
        let keys: Vec<V4PoolKey> = (1..=20_u8).map(|byte| pool_key(60, 3_000, byte)).collect();
        let mut fixture = sidecar(identity());
        commit(&mut fixture, FROM_BLOCK, PIN_BLOCK, Vec::new());
        fixture
            .mark_complete()
            .expect("the fixture window is gapless");
        let registry = registry_at(&keys, FROM_BLOCK);
        let mut base = ScalarTransport::new();
        for key in &keys {
            let asked = spec(key);
            base.pool(&asked, 0, 0);
            base.pool_ticks(&asked, &[]);
        }

        let full_transport = CountingTransport {
            inner: &base,
            calls: std::sync::atomic::AtomicUsize::new(0),
        };
        let untouched = AtomicBool::new(false);
        let verification = verify_v4_replay_sidecar_with_controls(
            &full_transport,
            &fixture,
            CHAIN_ID,
            PIN_BLOCK,
            manager(),
            &registry,
            IN_FLIGHT,
            &untouched,
            &NoV4ReplayVerifyProgress,
        )
        .await
        .expect("twenty quiet pools verify");
        assert_eq!(verification.bitmap_samples_verified, 20);
        let full_calls = full_transport
            .calls
            .load(std::sync::atomic::Ordering::SeqCst);
        assert!(full_calls > 0, "the full run reads snapshots");

        let flag = std::sync::Arc::new(AtomicBool::new(false));
        let sink = BitmapRaisingSink {
            cancel: std::sync::Arc::clone(&flag),
        };
        let cancelled_transport = CountingTransport {
            inner: &base,
            calls: std::sync::atomic::AtomicUsize::new(0),
        };
        let error = verify_v4_replay_sidecar_with_controls(
            &cancelled_transport,
            &fixture,
            CHAIN_ID,
            PIN_BLOCK,
            manager(),
            &registry,
            IN_FLIGHT,
            &flag,
            &sink,
        )
        .await
        .expect_err("a mid-gate cancel refuses verification");
        assert!(
            matches!(error, V4ReplayVerifyError::Cancelled),
            "got {error:?}"
        );
        let cancelled_calls = cancelled_transport
            .calls
            .load(std::sync::atomic::Ordering::SeqCst);
        assert!(
            cancelled_calls < full_calls,
            "the cancel landed before the second fetch group: {cancelled_calls} reads against the full run's {full_calls}"
        );
    }
}
