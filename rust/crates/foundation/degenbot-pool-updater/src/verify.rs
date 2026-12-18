//! Updater adapters for the shared contract-facing liquidity-map verifier.
//!
//! The updater owns only its typed divergence projection and its rollback
//! policy. The V3/V4 reads, slot derivation, and map comparison live in
//! `degenbot-rpc` so CLI, updater, and bot cannot drift into parallel
//! implementations.

use alloy::primitives::{Address, B256, U128, U256};
use degenbot_core::errors::ProviderError;
use degenbot_db::{ComputedLiquidityUpdate, PoolUpdaterDb};
use degenbot_rpc::liquidity_verifier::{
    bitmap_word_domain, verify_liquidity_map, LiquidityMap, LiquidityMapDivergence,
    LiquidityMapTarget, LiquidityMapVerifyError,
};
use degenbot_rpc::provider::AlloyProvider;
use hashbrown::HashMap;
use std::str::FromStr;

use crate::run::RunError;

/// A named, deterministic fact proving that an updater map differs from chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LiquidityDivergence {
    /// A tick exists on only one side of the map.
    TickPresence {
        /// Tick index.
        tick: i32,
        /// Whether the updater map contains the tick.
        stored: bool,
        /// Whether chain state contains the tick.
        observed: bool,
    },
    /// Gross liquidity differs for a tick present on both sides.
    TickGross {
        /// Tick index.
        tick: i32,
        /// Supplied gross liquidity.
        expected: U128,
        /// Chain gross liquidity.
        actual: U128,
    },
    /// Net liquidity differs for a tick present on both sides.
    TickNet {
        /// Tick index.
        tick: i32,
        /// Supplied net liquidity.
        expected: alloy::primitives::I256,
        /// Chain net liquidity.
        actual: alloy::primitives::I256,
    },
    /// A bitmap word differs from chain state.
    BitmapWord {
        /// Signed bitmap word position.
        word: i32,
        /// Supplied bitmap.
        expected: U256,
        /// Chain bitmap.
        actual: U256,
    },
}

impl TryFrom<LiquidityMapDivergence> for LiquidityDivergence {
    type Error = RunError;

    fn try_from(value: LiquidityMapDivergence) -> Result<Self, Self::Error> {
        match value {
            LiquidityMapDivergence::TickPresence {
                tick,
                stored,
                observed,
            } => Ok(Self::TickPresence {
                tick,
                stored,
                observed,
            }),
            LiquidityMapDivergence::TickGross {
                tick,
                expected,
                actual,
            } => Ok(Self::TickGross {
                tick,
                expected,
                actual,
            }),
            LiquidityMapDivergence::TickNet {
                tick,
                expected,
                actual,
            } => {
                let expected = alloy::primitives::I256::try_from(expected).map_err(|_| {
                    RunError::Provider(ProviderError::DecodingError {
                        message: format!("tick {tick} net value {expected} does not fit I256"),
                    })
                })?;
                let actual = alloy::primitives::I256::try_from(actual).map_err(|_| {
                    RunError::Provider(ProviderError::DecodingError {
                        message: format!("tick {tick} net value {actual} does not fit I256"),
                    })
                })?;
                Ok(Self::TickNet {
                    tick,
                    expected,
                    actual,
                })
            }
            LiquidityMapDivergence::BitmapWord {
                word,
                expected,
                actual,
            } => Ok(Self::BitmapWord {
                word,
                expected,
                actual,
            }),
        }
    }
}

fn shared_map(computed: &ComputedLiquidityUpdate) -> Result<LiquidityMap, RunError> {
    let mut ticks = HashMap::with_capacity(computed.tick_data.len());
    for (&tick, value) in &computed.tick_data {
        let gross = U128::try_from(value.liquidity_gross).map_err(|_| {
            RunError::Provider(ProviderError::DecodingError {
                message: format!("tick {tick} gross does not fit uint128"),
            })
        })?;
        ticks.insert(
            tick,
            degenbot_pools::TickInfo {
                liquidity_gross: gross,
                liquidity_net: value.liquidity_net,
                block: value.block,
            },
        );
    }
    Ok(LiquidityMap::tracked_with_spacing(
        ticks,
        derive_bitmaps(&computed.tick_data, computed.tick_spacing)?,
        computed.tick_spacing,
    ))
}

/// Derive the tick-bitmap words the chain verifier reads from the LOCAL tick
/// rows, claiming the FULL spacing-bounded word domain: every word starts zero
/// and each initialized tick sets its bit. Seeding the whole domain keeps an
/// on-chain-only word (one with no local row) inside the comparison instead of
/// being an unasked question, and makes an empty local map a bitmap-bearing
/// claim rather than a vacuous rows-only pass.
///
/// # Errors
///
/// Returns [`RunError::Provider`] when `tick_spacing` is outside the valid
/// bitmap-domain range.
fn derive_bitmaps(
    tick_data: &HashMap<i32, degenbot_db::ApplyLiquidityAtTick>,
    tick_spacing: i32,
) -> Result<HashMap<i32, U256>, RunError> {
    let (lowest, highest) = bitmap_word_domain(tick_spacing).map_err(|error| {
        RunError::Provider(ProviderError::DecodingError {
            message: format!("invalid tick spacing {tick_spacing}: {error}"),
        })
    })?;
    let mut bitmaps: HashMap<i32, U256> =
        (lowest..=highest).map(|word| (word, U256::ZERO)).collect();
    for &tick in tick_data.keys() {
        let compressed = tick.div_euclid(tick_spacing);
        let word = compressed >> 8;
        let bit = compressed.rem_euclid(256) as u32;
        let entry = bitmaps.entry(word).or_insert(U256::ZERO);
        *entry |= U256::from(1u8) << bit;
    }
    Ok(bitmaps)
}

fn map_error(error: &LiquidityMapVerifyError) -> RunError {
    let message = error.to_string();
    let provider = match error {
        LiquidityMapVerifyError::Decode { .. } | LiquidityMapVerifyError::SparseInput => {
            ProviderError::DecodingError { message }
        }
        LiquidityMapVerifyError::Read { .. } => ProviderError::Other { message },
    };
    RunError::Provider(provider)
}

fn project(
    result: Result<Vec<LiquidityMapDivergence>, LiquidityMapVerifyError>,
) -> Result<Vec<LiquidityDivergence>, RunError> {
    let facts = result.map_err(|error| map_error(&error))?;
    facts
        .into_iter()
        .map(LiquidityDivergence::try_from)
        .collect()
}

/// Verify a computed map against on-chain truth through the shared verifier.
///
/// `target` names the contract identity: a V3 pool's address, or a V4
/// `PoolManager` and `PoolId` (`StateView` is intentionally not an input).
///
/// # Errors
///
/// Returns [`RunError::Provider`] for shared read/decode failures. A non-empty
/// fact list is returned to the caller for its rollback policy.
pub async fn verify_liquidity_map_on_chain(
    provider: &AlloyProvider,
    target: LiquidityMapTarget,
    computed: &ComputedLiquidityUpdate,
    block_number: u64,
) -> Result<Vec<LiquidityDivergence>, RunError> {
    project(
        verify_liquidity_map(provider, target, &shared_map(computed)?, Some(block_number)).await,
    )
}

/// Verify one map and turn a non-empty fact list into the caller's rollback
/// signal, naming the pool by `identifier` (its V3 checksummed address or its
/// V4 `pool_hash`). An empty fact list is the only GREEN outcome.
///
/// # Errors
///
/// Propagates [`verify_liquidity_map_on_chain`]'s failures, and returns
/// [`RunError::Verification`] carrying the divergences when facts are
/// non-empty.
pub(crate) fn gate_liquidity_map_on_chain(
    rt: &'static tokio::runtime::Runtime,
    provider: &AlloyProvider,
    identifier: &str,
    target: LiquidityMapTarget,
    computed: &ComputedLiquidityUpdate,
    block_number: u64,
) -> Result<(), RunError> {
    let divergences = rt.block_on(verify_liquidity_map_on_chain(
        provider,
        target,
        computed,
        block_number,
    ))?;
    if divergences.is_empty() {
        return Ok(());
    }
    Err(RunError::Verification {
        pool: identifier.to_string(),
        block_number,
        divergences,
    })
}

/// One pool's named differences from chain truth.
///
/// The inherited-map pass reports EVERY diverging pool rather than the first:
/// a mismatch over rows this run did not write is suspect state, and the person
/// who decides what happens to it needs the whole report (ADR-111 D14/Q18).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolMapDivergence {
    /// The diverging pool's identifier — V3 checksummed address, V4 `pool_hash`
    /// hex.
    pub pool: String,
    /// The named, bisect-able differences.
    pub divergences: Vec<LiquidityDivergence>,
}

/// Whether a run owes the one full pass over the map it inherited: the trust
/// mark is absent, the run actually inherited rows (`inherited_block` is above
/// the cold boot), and the chain holds committed maps to read.
///
/// This is the whole re-run rule (Q16): the mark's presence is what stops a
/// second run from paying the pass again, so no run can re-take it by
/// coincidence and none can skip it while it is unearned.
#[must_use]
pub fn inherited_pass_due(
    trust_mark_recorded: bool,
    inherited_block: u64,
    map_present: bool,
) -> bool {
    !trust_mark_recorded && inherited_block > 0 && map_present
}

/// Whether the chain holds committed liquidity maps a run would inherit: a V3
/// pool row or a managed V4 pool. An empty map owes no pass — there is nothing
/// to compare, so nothing is recorded.
///
/// # Errors
///
/// [`RunError::Db`] when the committed pool lists cannot be read.
pub fn inherited_map_present(db: &PoolUpdaterDb<'_>, chain_id: i64) -> Result<bool, RunError> {
    Ok(!db.v3_pool_addresses(chain_id)?.is_empty() || !db.v4_pool_hashes(chain_id)?.is_empty())
}

/// Everything the inherited-map pass needs, and NOTHING the read pass plans:
/// the pass judges rows a previous run wrote, so a planned map has no place in
/// its context (ADR-111 D13/Q16).
pub struct InheritedMapCtx<'a> {
    /// The run's write handle: the inherited maps are read through the same
    /// connection the run commits on, in short synchronous read windows.
    pub db: &'a PoolUpdaterDb<'a>,
    /// The chain whose inherited map is compared.
    pub chain_id: i64,
    /// Chain key used to resolve V4 manager rows.
    pub pool_manager_chain: i64,
    /// The inherited tip: the last block a previous run committed.
    pub block_number: u64,
    /// HTTP provider used for on-chain reads.
    pub provider: &'a AlloyProvider,
    /// Runtime used by the synchronous updater boundary.
    pub rt: &'static tokio::runtime::Runtime,
    /// V4 `pool_hash` hex -> the `PoolManager` address.
    pub v4_manager_addresses: &'a std::collections::HashMap<String, Address>,
    /// Exchange ids whose maps belong to the current run's selected scopes.
    pub scope_cursors: &'a std::collections::HashMap<i64, u64>,
}

/// Context for the pre-transaction market-wide gate (Perf A): everything the
/// hoisted full verify needs, bundled so the hoist adds no new wide fn
/// signatures.
pub struct PreCommitFullVerifyCtx<'a> {
    /// The run's write handle: the committed maps are read through the same
    /// connection the chunk commits on, in short synchronous read windows.
    pub db: &'a PoolUpdaterDb<'a>,
    /// Chain containing V3 pools.
    pub chain_id: i64,
    /// Chain key used to resolve V4 manager rows.
    pub pool_manager_chain: i64,
    /// Block at which committed maps are compared.
    pub block_number: u64,
    /// HTTP provider used for on-chain reads.
    pub provider: &'a AlloyProvider,
    /// Runtime used by the synchronous updater boundary.
    pub rt: &'static tokio::runtime::Runtime,
    /// The read pass's planned maps (the touched pools' post-apply state).
    pub preverified: &'a crate::run::PreVerifiedLiquidity,
    /// V4 `pool_hash` hex -> the `PoolManager` address (chunk-new pools ride
    /// this - they have no committed manager row yet).
    pub v4_manager_addresses: &'a std::collections::HashMap<String, Address>,
    /// Selected exchange ids for inherited verification; ordinary full-map
    /// verification leaves this unset.
    pub scope_cursors: Option<&'a std::collections::HashMap<i64, u64>>,
}

/// The check set for [`verify_all_pools_pre_commit`]: one
/// `(identifier, target, map)` triple per pool, collected in short synchronous
/// read windows
/// (committed maps + the planned-map overlays), so the RPC runs with the
/// lock long dropped.
type PoolCheck = (String, Address, ComputedLiquidityUpdate);

fn collect_pre_commit_checks(
    ctx: &PreCommitFullVerifyCtx<'_>,
) -> Result<(Vec<PoolCheck>, Vec<PoolCheck>), RunError> {
    let mut v3_checks: Vec<PoolCheck> = Vec::new();
    let mut v4_checks: Vec<PoolCheck> = Vec::new();
    let v3_addresses = ctx.db.v3_pool_addresses(ctx.chain_id)?;
    for addr in &v3_addresses {
        let addr_str = addr.to_checksum(None);
        if let Some(plan) = ctx.preverified.v3.get(addr) {
            // Touched pool: the planned map IS the post-apply map.
            v3_checks.push((addr_str, *addr, plan.computed.clone()));
            continue;
        }
        let Some(state) = ctx.db.v3_pool_update_state(ctx.chain_id, &addr_str)? else {
            continue;
        };
        // A later out-of-scope snapshot cannot be evidence at this run's earlier
        // verification height. Mixed cold starts legitimately create that shape.
        if state.snapshot_block() > ctx.block_number
            && !staged_ahead_of_scope(ctx, *addr, state.snapshot_block())?
        {
            continue;
        }
        let tick_data = ctx
            .db
            .v3_liquidity_map(state.pool_id, state.snapshot_block())?;
        v3_checks.push((
            addr_str,
            *addr,
            ComputedLiquidityUpdate {
                pool_id: state.pool_id,
                tick_spacing: state.tick_spacing,
                tick_data,
                last_event: None,
            },
        ));
    }
    // Chunk-new pools: minted from this chunk's creation set (the read pass
    // plans them from an empty base, keyed to the id their upsert assigns),
    // so the DB address list read above cannot name them. The `contains`
    // guard keeps one check per pool.
    for (addr, plan) in &ctx.preverified.v3 {
        if plan.is_new_pool && !v3_addresses.contains(addr) {
            v3_checks.push((addr.to_checksum(None), *addr, plan.computed.clone()));
        }
    }

    let v4_hashes = ctx.db.v4_pool_hashes(ctx.chain_id)?;
    for (pool_hash, manager) in &v4_hashes {
        if let Some(plan) = ctx.preverified.v4.get(pool_hash) {
            v4_checks.push((pool_hash.clone(), *manager, plan.computed.clone()));
            continue;
        }
        let Some(state) = ctx
            .db
            .v4_pool_update_state(pool_hash, ctx.pool_manager_chain)?
        else {
            continue;
        };
        if state.snapshot_block() > ctx.block_number {
            continue;
        }
        let tick_data = ctx
            .db
            .v4_liquidity_map(state.pool_id, state.snapshot_block())?;
        v4_checks.push((
            pool_hash.clone(),
            *manager,
            ComputedLiquidityUpdate {
                pool_id: state.pool_id,
                tick_spacing: state.tick_spacing,
                tick_data,
                last_event: None,
            },
        ));
    }
    // Chunk-new V4 pools: planned, not yet in the DB hash list; their
    // PoolManager rides the fetch-time map (same source the per-pool
    // gate uses).
    for (pool_hash, plan) in &ctx.preverified.v4 {
        if plan.is_new_pool && !v4_hashes.iter().any(|(h, _)| h == pool_hash) {
            let manager = ctx
                .v4_manager_addresses
                .get(pool_hash)
                .copied()
                .ok_or_else(|| {
                    RunError::Provider(ProviderError::DecodingError {
                        message: format!(
                        "v4 full-verify: chunk-new pool {pool_hash:?} has no PoolManager address"
                    ),
                    })
                })?;
            v4_checks.push((pool_hash.clone(), manager, plan.computed.clone()));
        }
    }
    Ok((v3_checks, v4_checks))
}

/// The first-run full pass over the map a run INHERITED (ADR-111 D13/Q16).
///
/// The committed maps are read through the run handle's typed doors and compared
/// through the SAME shared verifier the per-commit gate reads
/// ([`verify_liquidity_map_on_chain`]), so the pass and the gate cannot disagree
/// about what chain truth is. `ctx.block_number` must be the INHERITED tip — the
/// last block a previous run committed — not the chunk this run is about to
/// write: the whole point is to judge rows this run did not write.
///
/// Unlike [`verify_all_pools_pre_commit`], this pass collects every diverging
/// pool instead of stopping at the first, because its failure is suspect state
/// and its report is what an operator acts on.
///
/// [`ctx.preverified`](PreCommitFullVerifyCtx::preverified) must be empty: the
/// read pass plans THIS chunk's maps, and those are not inherited.
///
/// # Errors
///
/// [`RunError::Db`] when a committed map read fails, and [`RunError::Provider`]
/// when an on-chain read or decode fails. A non-empty fact list is returned to
/// the caller for its suspect-state policy.
pub fn verify_inherited_map(ctx: &InheritedMapCtx<'_>) -> Result<Vec<PoolMapDivergence>, RunError> {
    let planned = crate::run::PreVerifiedLiquidity::default();
    let full = PreCommitFullVerifyCtx {
        db: ctx.db,
        chain_id: ctx.chain_id,
        pool_manager_chain: ctx.pool_manager_chain,
        block_number: ctx.block_number,
        provider: ctx.provider,
        rt: ctx.rt,
        preverified: &planned,
        v4_manager_addresses: ctx.v4_manager_addresses,
        scope_cursors: Some(ctx.scope_cursors),
    };
    let (v3_checks, v4_checks) = collect_pre_commit_checks(&full)?;
    let mut report: Vec<PoolMapDivergence> = Vec::new();
    for (identifier, address, computed) in &v3_checks {
        let divergences = full.rt.block_on(verify_liquidity_map_on_chain(
            ctx.provider,
            LiquidityMapTarget::V3(*address),
            computed,
            ctx.block_number,
        ))?;
        if !divergences.is_empty() {
            report.push(PoolMapDivergence {
                pool: identifier.clone(),
                divergences,
            });
        }
    }
    for (identifier, manager, computed) in &v4_checks {
        let target = v4_target(identifier, *manager)?;
        let divergences = full.rt.block_on(verify_liquidity_map_on_chain(
            ctx.provider,
            target,
            computed,
            ctx.block_number,
        ))?;
        if !divergences.is_empty() {
            report.push(PoolMapDivergence {
                pool: identifier.clone(),
                divergences,
            });
        }
    }
    Ok(report)
}

/// Whether a future V3 map is ahead of its selected owner's cursor. Settled
/// snapshots at or below that cursor are not inheritance at an older run height;
/// staged-ahead maps must remain visible to the typed refusal.
fn staged_ahead_of_scope(
    ctx: &PreCommitFullVerifyCtx<'_>,
    pool: Address,
    snapshot: u64,
) -> Result<bool, RunError> {
    let Some(cursors) = ctx.scope_cursors else {
        return Ok(false);
    };
    Ok(ctx
        .db
        .pool_owners(ctx.chain_id, &[pool])?
        .into_iter()
        .any(|(_, owner)| cursors.get(&owner).is_some_and(|cursor| snapshot > *cursor)))
}

/// The V4 verifier target a `pool_hash` names: the managed pool's `PoolId` at
/// its `PoolManager`.
fn v4_target(pool_hash: &str, manager: Address) -> Result<LiquidityMapTarget, RunError> {
    let pool_id = B256::from_str(pool_hash).map_err(|e| {
        RunError::Provider(ProviderError::DecodingError {
            message: format!("v4 verify: bad pool_hash {pool_hash:?}: {e}"),
        })
    })?;
    Ok(LiquidityMapTarget::V4 {
        pool_manager: manager,
        pool_id,
    })
}

/// The market-wide full-verify gate (Perf A): it runs before the chunk's
/// transaction opens, so its RPC runs with NO lock held. The verified
/// state is the committed DB maps (read through the run handle's typed doors, one
/// short synchronous read window each - a WAL reader takes no write lock)
/// OVERLAID with the
/// read pass's planned maps for this chunk's touched pools, plus the
/// chunk-new planned pools - the same state the in-transaction gate saw
/// post-apply (a touched pool's post-apply map IS its planned map; an
/// untouched pool's map is its committed map; a chunk-new pool's map is its
/// planned map). A divergence surfaces [`RunError::Verification`] and the
/// chunk transaction never opens - the observable RED contract (error
/// raised, zero rows written, stamp unadvanced) is unchanged.
///
/// # Errors
///
/// [`RunError::Db`] when a committed map read fails, [`RunError::Provider`]
/// when an on-chain read or decode fails (including a chunk-new V4 pool with
/// no `PoolManager` address), and [`RunError::Verification`] carrying the
/// named divergences when a pool's verified map differs from chain truth.
pub fn verify_all_pools_pre_commit(ctx: &PreCommitFullVerifyCtx<'_>) -> Result<(), RunError> {
    let (v3_checks, v4_checks) = collect_pre_commit_checks(ctx)?;
    for (addr_str, addr, computed) in &v3_checks {
        gate_liquidity_map_on_chain(
            ctx.rt,
            ctx.provider,
            addr_str,
            LiquidityMapTarget::V3(*addr),
            computed,
            ctx.block_number,
        )?;
    }
    for (pool_hash, manager, computed) in &v4_checks {
        gate_liquidity_map_on_chain(
            ctx.rt,
            ctx.provider,
            pool_hash,
            v4_target(pool_hash, *manager)?,
            computed,
            ctx.block_number,
        )?;
    }
    Ok(())
}

#[cfg(test)]
#[expect(clippy::unwrap_used)]
mod tests {
    use super::*;
    use degenbot_db::ApplyLiquidityAtTick;
    use hashbrown::HashMap;

    fn computed() -> ComputedLiquidityUpdate {
        let mut tick_data = HashMap::new();
        tick_data.insert(
            0,
            ApplyLiquidityAtTick {
                liquidity_gross: U128::from(1),
                liquidity_net: 1,
                block: 0,
            },
        );
        ComputedLiquidityUpdate {
            pool_id: 1,
            tick_spacing: 1,
            tick_data,
            last_event: None,
        }
    }

    #[test]
    fn updater_projection_preserves_shared_typed_facts() {
        let facts = vec![
            LiquidityMapDivergence::TickPresence {
                tick: 1,
                stored: true,
                observed: false,
            },
            LiquidityMapDivergence::TickGross {
                tick: 2,
                expected: U128::from(3),
                actual: U128::from(4),
            },
            LiquidityMapDivergence::TickNet {
                tick: 3,
                expected: -1,
                actual: 2,
            },
            LiquidityMapDivergence::BitmapWord {
                word: 4,
                expected: U256::from(5),
                actual: U256::from(6),
            },
        ];
        let projected: Vec<LiquidityDivergence> = facts
            .into_iter()
            .map(|fact| LiquidityDivergence::try_from(fact).unwrap())
            .collect();
        assert_eq!(
            projected[0],
            LiquidityDivergence::TickPresence {
                tick: 1,
                stored: true,
                observed: false
            }
        );
        assert_eq!(projected.len(), 4);
    }

    #[test]
    fn empty_computed_map_claims_the_full_bitmap_domain() {
        let map = shared_map(&ComputedLiquidityUpdate {
            tick_data: HashMap::new(),
            ..computed()
        })
        .unwrap();
        assert!(map.ticks.is_empty());
        let (lowest, highest) = bitmap_word_domain(1).unwrap();
        assert_eq!(
            map.bitmaps.len(),
            usize::try_from(highest - lowest + 1).unwrap(),
            "every domain word is in the comparison, not only words local rows imply"
        );
        assert!(map.bitmaps.values().all(|word| *word == U256::ZERO));
    }

    #[test]
    fn an_invalid_tick_spacing_refuses_bitmap_derivation() {
        let error = derive_bitmaps(&HashMap::new(), 0).unwrap_err();
        assert!(
            matches!(
                error,
                RunError::Provider(ProviderError::DecodingError { .. })
            ),
            "invalid spacing must refuse loudly, got {error:?}"
        );
    }

    #[test]
    fn tick_net_extremes_project_without_zero_coercion() {
        let fact = LiquidityMapDivergence::TickNet {
            tick: 1,
            expected: i128::MAX,
            actual: i128::MIN,
        };
        let projected = LiquidityDivergence::try_from(fact).unwrap();
        assert_eq!(
            projected,
            LiquidityDivergence::TickNet {
                tick: 1,
                expected: alloy::primitives::I256::try_from(i128::MAX).unwrap(),
                actual: alloy::primitives::I256::try_from(i128::MIN).unwrap(),
            }
        );
    }

    /// One prefix, EXACTLY: `B256::from_str` already tolerates one, so a manual
    /// `strip_prefix("0x")` in front of it accepted the malformed `0x0x…` — a
    /// pool identity the caller never spelled, keyed into the verify call.
    #[test]
    fn v4_target_accepts_exactly_one_prefix() {
        const BODY: &str = "0102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f20";
        let manager = Address::repeat_byte(0x44);
        let prefixed = v4_target(&format!("0x{BODY}"), manager).unwrap();
        let bare = v4_target(BODY, manager).unwrap();
        assert_eq!(bare, prefixed, "both accepted spellings name one pool");
        assert!(
            v4_target(&format!("0x0x{BODY}"), manager).is_err(),
            "a second prefix is malformed, not an id to trim"
        );
    }
}
