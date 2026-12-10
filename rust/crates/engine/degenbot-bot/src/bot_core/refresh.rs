//! The pool-refresh core entry: fetch -> compare -> apply, per family, keyed
//! by `pool_id`.
//!
//! The update path's ONE core entry. The PyO3 shell's `Pool.refresh_via`
//! pymethod and the Python driver's `Bot.update` are thin calls onto this;
//! the per-family choreography lives here instead of on the retired V2/V3/V4
//! builder `update()` methods (and their Python twins), so
//! a new family is a new arm in this dispatcher — never a new Python branch.
//!
//! Family dispatch keys on [`RegisteredPoolFamily`], read typed from the state
//! owner (`BotState::registered_family`) and matched exhaustively, so adding a
//! family is a compile error here rather than a runtime gap; the
//! fetch half is the one call step's read family (`degenbot_rpc::abi`)
//! over the shared [`ConstructionIo`], and the
//! apply half drives the state owner's typed dispatchers
//! (`apply_sync_by_pool_id` / `apply_swap_by_pool_id` /
//! `apply_balance_update_by_pool_id`).
//!
//! # Block discipline
//!
//! The fetch block defaults to the current chain head (the historical
//! `_update_pool` behaviour). An update whose block is strictly older than the
//! pool's own `update_block` is refused as [`RefreshOutcome::Unchanged`]: the
//! core apply paths stamp the block they are handed, so replaying an older
//! observation would walk a pool's clock backwards. The Python companions'
//! `external_update` raise their historical `ExternalUpdateError` for the same
//! condition; the refresh entry has no journal to rewind and simply declines.

use alloy::primitives::{I256, U256};
use degenbot_core::errors::ProviderError;
use degenbot_pools::narrow_v2_reserve;
use degenbot_pools::RegisteredPoolFamily;
use degenbot_rpc::abi::{
    ContractRead, IBalancerVault, IUniswapV3Pool, IUniswapV4StateView, Slot0Prefix, V2Reserves,
    V4Slot0,
};
use degenbot_substrate::state_lock::{LockSite, StateLock};
use degenbot_substrate::BotState;

use crate::bot_core::construction_io::ConstructionIo;
use crate::bot_core::pool_builder::builder;
use crate::bot_core::pool_builder::curve_choreography;
use crate::bot_core::pool_ops;
#[cfg(test)]
use degenbot_core::fee::fee_ratio;

/// Whether a refresh changed the pool's state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshOutcome {
    /// A differing on-chain state was applied.
    Changed,
    /// The on-chain state matched the pool's state (or the requested block was
    /// older than the pool's clock); nothing was applied.
    Unchanged,
}

/// The block a pool's state was last READ at.
///
/// The pool state stores one `u64` where `0` means "no chain-derived stamp"
/// (every reader treats it as never-advanced, never stale — the `arb_solving`
/// pin). That number cannot tell a never-read pool from a pool read at block 0,
/// so the decision is typed HERE, at the write door: a read is stamped with the
/// block it actually resolved, and [`UpdateBlock::NeverAdvanced`] is reserved
/// for a state that has no chain-derived stamp at all.
// The write door constructs both arms: `At` for a real read, and
// `NeverAdvanced` for the block-0 fold. `UpdateBlock::block` is the READ
// direction, whose production consumer arrives with the pool state's own type
// (the state still stores a bare `u64`), so the tests and the arb pin are its
// only callers today.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpdateBlock {
    /// No chain-derived stamp: the state keeps the `0` every reader treats as
    /// never-advanced.
    NeverAdvanced,
    /// Read at this block.
    ///
    /// Block 0 is the ONE value the state's `u64` cannot hold apart from
    /// [`UpdateBlock::NeverAdvanced`], so the write door folds it there: an
    /// `At(0)` is only reachable by constructing the variant directly, which
    /// this crate never does.
    At(u64),
}

impl UpdateBlock {
    /// The stamp for a read resolved at `block`.
    ///
    /// Block 0 folds to [`UpdateBlock::NeverAdvanced`] HERE, at the write door:
    /// the state stores one `u64` where `0` already means never-advanced, and
    /// no landed state this engine reads is at block 0 — genesis predates every
    /// pool write — so a genesis read carries no chain-derived stamp. This is
    /// the one place that says so, which is why the store's round trip never
    /// renames a value behind the caller's back.
    #[must_use]
    pub const fn read_at(block: u64) -> Self {
        if block == 0 {
            Self::NeverAdvanced
        } else {
            Self::At(block)
        }
    }

    /// The block the state was read at, when it was read at one.
    #[cfg_attr(not(test), expect(dead_code))]
    #[must_use]
    pub const fn block(self) -> Option<u64> {
        match self {
            Self::NeverAdvanced => None,
            Self::At(block) => Some(block),
        }
    }

    /// The `u64` the pool state stores.
    #[must_use]
    pub const fn stamp(self) -> u64 {
        match self {
            Self::NeverAdvanced => 0,
            Self::At(block) => block,
        }
    }
}

/// Why a refresh refused.
#[derive(Debug, thiserror::Error)]
pub enum RefreshError {
    /// The id is not registered.
    #[error("pool {0} is not registered")]
    UnknownPool(u64),
    /// The pool's on-chain identity is missing from its registered state.
    #[error("pool {pool_id} is missing the identity its family refreshes from")]
    MissingIdentity {
        /// The requested pool id.
        pool_id: u64,
    },
    /// A fetched value fell outside its on-chain storage bound.
    #[error("pool {pool_id} refresh read a value outside its spec bound: {message}")]
    Spec {
        /// The requested pool id.
        pool_id: u64,
        /// The spec-bound failure, rendered.
        message: String,
    },
    /// The family-keyed apply door refused the row the refresh had just
    /// compared: the entry is registered, but it is not the family the write
    /// side addresses it by, so nothing was written. A refresh that cannot
    /// prove its write landed is not a change.
    #[error("pool {pool_id} refresh could not apply: {op} refused the row")]
    ApplyRefused {
        /// The requested pool id.
        pool_id: u64,
        /// The apply verb that refused.
        op: &'static str,
    },
    /// The fetch failed.
    #[error(transparent)]
    Provider(#[from] ProviderError),
}

/// The ONE refusal check on the write half.
///
/// Every family-keyed apply verb answers `Some(pool_id)` when it wrote the row
/// and `None` when the row it was handed is not the family it writes. The
/// refresh's write decisions read that answer and nothing else: a discarded
/// `None` reported `Changed` for a state the pool never saw, so the refusal is
/// the caller's, named by the verb that refused.
///
/// # Errors
///
/// [`RefreshError::ApplyRefused`] naming the pool and the verb.
fn applied(pool_id: u64, op: &'static str, applied: Option<u64>) -> Result<u64, RefreshError> {
    applied.ok_or(RefreshError::ApplyRefused { pool_id, op })
}

/// Resolve the fetch block: the caller's explicit block, else the chain head.
///
/// The refresh AND the construction write door resolve through this, so the
/// block a state is stamped with is the block its reads actually used.
pub(crate) async fn resolve_block(
    io: &ConstructionIo,
    block: Option<u64>,
) -> Result<u64, ProviderError> {
    match block {
        Some(block) => Ok(block),
        None => io.get_block_number().await,
    }
}

/// Fetch a pool's current on-chain state and apply it to `BotState` when it
/// differs.
///
/// # Errors
///
/// Returns [`RefreshError`] for an unregistered pool, a missing identity, a
/// refused apply (the write side could not address the row it compared), a
/// spec-bound violation on a fetched reserve, or an RPC/decode failure.
pub async fn refresh_pool(
    state: &StateLock<BotState>,
    pool_id: u64,
    io: &ConstructionIo,
    block: Option<u64>,
) -> Result<RefreshOutcome, RefreshError> {
    // The family comes typed from the state owner — the one reader of record —
    // and this match is exhaustive over `RegisteredPoolFamily`. A family added
    // to the enum is a compile error right here, never a runtime fallthrough.
    let family =
        pool_ops::registered_family(state, pool_id).ok_or(RefreshError::UnknownPool(pool_id))?;
    match family {
        RegisteredPoolFamily::V2 | RegisteredPoolFamily::AerodromeV2 => {
            refresh_reserve_pair(state, pool_id, io, block).await
        }
        RegisteredPoolFamily::V3 => refresh_v3(state, pool_id, io, block).await,
        RegisteredPoolFamily::V4 => refresh_v4(state, pool_id, io, block).await,
        RegisteredPoolFamily::Curve => refresh_curve(state, pool_id, io, block).await,
        RegisteredPoolFamily::BalancerWeighted => {
            refresh_balancer(state, pool_id, io, block, false).await
        }
        RegisteredPoolFamily::BalancerStable => {
            refresh_balancer(state, pool_id, io, block, true).await
        }
    }
}

/// V2 / Aerodrome V2: `getReserves()` against the registered reserve pair.
async fn refresh_reserve_pair(
    state: &StateLock<BotState>,
    pool_id: u64,
    io: &ConstructionIo,
    block: Option<u64>,
) -> Result<RefreshOutcome, RefreshError> {
    let block = resolve_block(io, block).await?;
    let stamp = UpdateBlock::read_at(block);
    let address = {
        let guard = state.read_at(LockSite::Orchestrator);
        guard
            .pool_slice::<degenbot_pools::V2PoolIdentity>(pool_id)
            .map(|identity| identity.address)
            .or_else(|| {
                guard
                    .pool_slice::<degenbot_pools::AerodromeV2PoolIdentity>(pool_id)
                    .map(|identity| identity.address)
            })
            .ok_or(RefreshError::MissingIdentity { pool_id })?
    };
    let v2 = V2Reserves::read(io, address, Some(block)).await?;
    let (reserve0, reserve1) = (v2.reserve0, v2.reserve1);
    let narrow = |value: U256, field: &'static str| {
        narrow_v2_reserve(value, field).map_err(|violation| RefreshError::Spec {
            pool_id,
            message: violation.to_string(),
        })
    };
    let new0 = narrow(reserve0, "reserve0")?;
    let new1 = narrow(reserve1, "reserve1")?;

    let mut guard = state.write_at(LockSite::Orchestrator);
    let (current0, current1, update_block) = guard
        .pool_slice::<degenbot_pools::V2PoolState>(pool_id)
        .map(|s| (s.reserve0, s.reserve1, s.update_block))
        .or_else(|| {
            guard
                .pool_slice::<degenbot_pools::AerodromeV2PoolState>(pool_id)
                .map(|s| (s.reserve0, s.reserve1, s.update_block))
        })
        .ok_or(RefreshError::MissingIdentity { pool_id })?;
    if block < update_block || (current0 == new0 && current1 == new1) {
        return Ok(RefreshOutcome::Unchanged);
    }
    applied(
        pool_id,
        "apply_sync_by_pool_id",
        guard.apply_sync_by_pool_id(pool_id, new0, new1, stamp.stamp()),
    )?;
    Ok(RefreshOutcome::Changed)
}

/// The refresh path's rendering of the ONE tick narrowing
/// ([`builder::narrow_slot0_tick`]): the shared rule decides what a tick the
/// state cannot hold means, and this path names the pool it was reading.
///
/// # Errors
///
/// [`RefreshError::Spec`] naming the pool when `tick` does not fit `i32`.
fn narrow_pool_slot0_tick(pool_id: u64, tick: I256) -> Result<i32, RefreshError> {
    builder::narrow_slot0_tick(tick).map_err(|err| RefreshError::Spec {
        pool_id,
        message: err.to_string(),
    })
}

/// V3: `slot0()` + `liquidity()`.
async fn refresh_v3(
    state: &StateLock<BotState>,
    pool_id: u64,
    io: &ConstructionIo,
    block: Option<u64>,
) -> Result<RefreshOutcome, RefreshError> {
    let block = resolve_block(io, block).await?;
    let stamp = UpdateBlock::read_at(block);
    let address = {
        let guard = state.read_at(LockSite::Orchestrator);
        guard
            .pool_slice::<degenbot_pools::V3PoolIdentity>(pool_id)
            .map(|identity| identity.address)
            .ok_or(RefreshError::MissingIdentity { pool_id })?
    };
    let slot0 = Slot0Prefix::read(io, address, Some(block)).await?;
    let liquidity_raw = io
        .read(address, IUniswapV3Pool::liquidityCall {}, Some(block))
        .await?;
    let (sqrt_price_x96, tick_raw) = (slot0.sqrt_price_x96, slot0.tick);
    let tick = narrow_pool_slot0_tick(pool_id, tick_raw)?;
    let liquidity = liquidity_raw;

    let mut guard = state.write_at(LockSite::Orchestrator);
    let (current_sqrt, current_liquidity, current_tick, update_block) = guard
        .pool_slice::<degenbot_pools::V3PoolState>(pool_id)
        .map(|s| (s.sqrt_price_x96, s.liquidity, s.tick, s.update_block))
        .ok_or(RefreshError::MissingIdentity { pool_id })?;
    if block < update_block
        || (current_sqrt == sqrt_price_x96
            && current_liquidity == liquidity
            && current_tick == tick)
    {
        return Ok(RefreshOutcome::Unchanged);
    }
    applied(
        pool_id,
        "apply_swap_by_pool_id",
        guard.apply_swap_by_pool_id(pool_id, sqrt_price_x96, liquidity, tick, stamp.stamp(), &[]),
    )?;
    Ok(RefreshOutcome::Changed)
}

/// V4: `getSlot0(bytes32)` + `getLiquidity(bytes32)` on the manager's state
/// view.
async fn refresh_v4(
    state: &StateLock<BotState>,
    pool_id: u64,
    io: &ConstructionIo,
    block: Option<u64>,
) -> Result<RefreshOutcome, RefreshError> {
    let block = resolve_block(io, block).await?;
    let stamp = UpdateBlock::read_at(block);
    let (state_view, v4_pool_id) = {
        let guard = state.read_at(LockSite::Orchestrator);
        let identity = guard
            .pool_slice::<degenbot_pools::V4PoolIdentity>(pool_id)
            .ok_or(RefreshError::MissingIdentity { pool_id })?;
        let state_view = guard
            .state_view_for_pool(pool_id)
            .ok_or(RefreshError::MissingIdentity { pool_id })?;
        (state_view, identity.pool_id)
    };
    let slot0 = V4Slot0::read(io, state_view, v4_pool_id, Some(block)).await?;
    let liquidity_raw = io
        .read(
            state_view,
            IUniswapV4StateView::getLiquidityCall {
                poolId: v4_pool_id.into(),
            },
            Some(block),
        )
        .await?;
    let (sqrt_price_x96, tick_raw) = (slot0.sqrt_price_x96, slot0.tick);
    let tick = narrow_pool_slot0_tick(pool_id, tick_raw)?;
    let liquidity = liquidity_raw;

    let mut guard = state.write_at(LockSite::Orchestrator);
    let (current_sqrt, current_liquidity, current_tick, update_block) = guard
        .pool_slice::<degenbot_pools::V4PoolState>(pool_id)
        .map(|s| (s.sqrt_price_x96, s.liquidity, s.tick, s.update_block))
        .ok_or(RefreshError::MissingIdentity { pool_id })?;
    if block < update_block
        || (current_sqrt == sqrt_price_x96
            && current_liquidity == liquidity
            && current_tick == tick)
    {
        return Ok(RefreshOutcome::Unchanged);
    }
    applied(
        pool_id,
        "apply_swap_by_pool_id",
        guard.apply_swap_by_pool_id(pool_id, sqrt_price_x96, liquidity, tick, stamp.stamp(), &[]),
    )?;
    Ok(RefreshOutcome::Changed)
}

/// Curve `StableSwap`: `balances(uint256)` over the pool's coin count.
async fn refresh_curve(
    state: &StateLock<BotState>,
    pool_id: u64,
    io: &ConstructionIo,
    block: Option<u64>,
) -> Result<RefreshOutcome, RefreshError> {
    let block = resolve_block(io, block).await?;
    let (address, coin_count) = {
        let guard = state.read_at(LockSite::Orchestrator);
        guard
            .pool_slice::<degenbot_pools::CurvePoolIdentity>(pool_id)
            .map(|identity| (identity.address, identity.tokens.len()))
            .ok_or(RefreshError::MissingIdentity { pool_id })?
    };
    let balances =
        curve_choreography::fetch_curve_balances(io, address, coin_count, Some(block)).await?;
    apply_balances(
        state,
        pool_id,
        balances,
        UpdateBlock::read_at(block),
        |guard, pool_id| {
            guard
                .pool_slice::<degenbot_pools::CurvePoolState>(pool_id)
                .map(|s| (s.balances.to_vec(), s.update_block))
        },
    )
}

/// Balancer V2 weighted / stable: `getPoolTokens(bytes32)` on the Vault.
async fn refresh_balancer(
    state: &StateLock<BotState>,
    pool_id: u64,
    io: &ConstructionIo,
    block: Option<u64>,
    stable: bool,
) -> Result<RefreshOutcome, RefreshError> {
    let (vault, v4_style_id) = {
        let guard = state.read_at(LockSite::Orchestrator);
        if stable {
            guard
                .pool_slice::<degenbot_pools::BalancerStablePoolIdentity>(pool_id)
                .map(|identity| (identity.vault, identity.pool_id))
        } else {
            guard
                .pool_slice::<degenbot_pools::BalancerWeightedPoolIdentity>(pool_id)
                .map(|identity| (identity.vault, identity.pool_id))
        }
        .ok_or(RefreshError::MissingIdentity { pool_id })?
    };
    // Resolve FIRST, then read at the resolved block: the balances and the
    // stamp must name one block, and a caller who resolved none reads at head
    // and is stamped with the head — never `0`, which readers treat as
    // never-advanced.
    let block = resolve_block(io, block).await?;
    let balances = io
        .read(
            vault,
            IBalancerVault::getPoolTokensCall {
                poolId: v4_style_id.into(),
            },
            Some(block),
        )
        .await?
        .balances;
    apply_balances(
        state,
        pool_id,
        balances,
        UpdateBlock::read_at(block),
        move |guard, pool_id| {
            if stable {
                guard
                    .pool_slice::<degenbot_pools::BalancerStablePoolState>(pool_id)
                    .map(|s| (s.balances.to_vec(), s.update_block))
            } else {
                guard
                    .pool_slice::<degenbot_pools::BalancerWeightedPoolState>(pool_id)
                    .map(|s| (s.balances.to_vec(), s.update_block))
            }
        },
    )
}

/// The shared balance-vector half: compare the fetched vector against the
/// registered one under one write guard and apply it when it differs.
fn apply_balances<F>(
    state: &StateLock<BotState>,
    pool_id: u64,
    balances: Vec<U256>,
    stamp: UpdateBlock,
    read_current: F,
) -> Result<RefreshOutcome, RefreshError>
where
    F: FnOnce(&mut BotState, u64) -> Option<(Vec<U256>, u64)>,
{
    let mut guard = state.write_at(LockSite::Orchestrator);
    let (current, update_block) =
        read_current(&mut guard, pool_id).ok_or(RefreshError::MissingIdentity { pool_id })?;
    let block = stamp.stamp();
    if block < update_block || current == balances {
        return Ok(RefreshOutcome::Unchanged);
    }
    applied(
        pool_id,
        "apply_balance_update_by_pool_id",
        guard.apply_balance_update_by_pool_id(pool_id, balances, block),
    )?;
    Ok(RefreshOutcome::Changed)
}

#[cfg(test)]
mod tests {
    #![expect(clippy::expect_used, clippy::unwrap_used)]

    use alloy::primitives::aliases::U112;
    use alloy::primitives::{Address, Bytes};
    use async_trait::async_trait;
    use degenbot_substrate::RegisterV2PoolParams;

    use super::*;
    use crate::bot_core::construction_io::{ConstructionIo, NoDb, RpcConstruction};

    /// An RPC that refuses every read. The family arms are then observable
    /// without a chain: an arm that runs stops at its fetch, so the failure is
    /// a [`RefreshError::Provider`] — never a family refusal.
    struct RefusingRpc;

    fn unavailable() -> ProviderError {
        ProviderError::ConnectionFailed {
            message: "no node in a unit test".to_string(),
        }
    }

    #[async_trait]
    impl RpcConstruction for RefusingRpc {
        async fn get_block_number(&self) -> Result<u64, ProviderError> {
            Ok(1)
        }

        async fn get_block(
            &self,
            _block_number: u64,
        ) -> Result<Option<degenbot_rpc::provider::EthBlock>, ProviderError> {
            Ok(None)
        }

        async fn get_block_timestamp(
            &self,
            _block_number: u64,
        ) -> Result<Option<u64>, ProviderError> {
            Ok(None)
        }

        async fn get_code(
            &self,
            _address: Address,
            _block_number: Option<u64>,
        ) -> Result<Bytes, ProviderError> {
            Err(unavailable())
        }

        async fn get_balance(
            &self,
            _address: Address,
            _block_number: Option<u64>,
        ) -> Result<U256, ProviderError> {
            Err(unavailable())
        }

        async fn call(
            &self,
            _to: Address,
            _data: Bytes,
            _block_number: Option<u64>,
        ) -> Result<Bytes, ProviderError> {
            Err(unavailable())
        }
    }

    fn io() -> ConstructionIo {
        ConstructionIo::new(std::sync::Arc::new(NoDb), std::sync::Arc::new(RefusingRpc))
    }

    /// A core holding one registered V2 pool, keyed by the id registration
    /// returns (the dispatch reads the family off the registry, never an
    /// argument).
    fn v2_state() -> (StateLock<BotState>, u64) {
        let state = StateLock::new(BotState::new());
        let pool_id = state
            .write_at(LockSite::Orchestrator)
            .register_v2_pool(&RegisterV2PoolParams {
                address: Address::from([0xccu8; 20]),
                token0: Address::from([0xa0u8; 20]),
                token1: Address::from([0xa1u8; 20]),
                reserve0: U112::from(1_000u64),
                reserve1: U112::from(2_000u64),
                fee_token0: fee_ratio(997, 1000),
                fee_token1: fee_ratio(997, 1000),
                factory: Address::from([0xf0u8; 20]),
                update_block: 100,
                variant: degenbot_uniswap::dex_identity::DexVariant::UniswapV2,
                stable_swap: false,
                deployer: Address::ZERO,
                init_hash: alloy::primitives::B256::ZERO,
            })
            .expect("test setup: V2 registration");
        (state, pool_id)
    }

    #[tokio::test]
    async fn an_unregistered_id_is_refused_by_the_typed_family_read() {
        // The family read is the dispatch's admission gate: `None` is the
        // unregistered pool, not a family the dispatcher cannot name.
        let state = StateLock::new(BotState::new());
        let error = refresh_pool(&state, 7, &io(), Some(1))
            .await
            .expect_err("an unregistered id has nothing to refresh");
        assert!(matches!(error, RefreshError::UnknownPool(7)));
    }

    #[tokio::test]
    async fn the_dispatch_reaches_the_registered_familys_fetch() {
        // The V2 arm runs: the refusing node fails the `getReserves()` fetch.
        let (state, pool_id) = v2_state();
        let error = refresh_pool(&state, pool_id, &io(), Some(1))
            .await
            .expect_err("the refusing node fails the fetch");
        assert!(
            matches!(error, RefreshError::Provider(_)),
            "expected the V2 fetch to run, got {error:?}"
        );
    }

    /// An RPC serving one canned `getReserves()` return for every call — the
    /// compare half needs only the fetched pair to be scripted per case.
    struct ReservesRpc {
        reserve0: u64,
        reserve1: u64,
    }

    #[async_trait]
    impl RpcConstruction for ReservesRpc {
        async fn get_block_number(&self) -> Result<u64, ProviderError> {
            Ok(100)
        }

        async fn get_block(
            &self,
            _block_number: u64,
        ) -> Result<Option<degenbot_rpc::provider::EthBlock>, ProviderError> {
            Ok(None)
        }

        async fn get_block_timestamp(
            &self,
            _block_number: u64,
        ) -> Result<Option<u64>, ProviderError> {
            Ok(None)
        }

        async fn get_code(
            &self,
            _address: Address,
            _block_number: Option<u64>,
        ) -> Result<Bytes, ProviderError> {
            Ok(Bytes::new())
        }

        async fn get_balance(
            &self,
            _address: Address,
            _block_number: Option<u64>,
        ) -> Result<U256, ProviderError> {
            Ok(U256::ZERO)
        }

        async fn call(
            &self,
            _to: Address,
            _data: Bytes,
            _block_number: Option<u64>,
        ) -> Result<Bytes, ProviderError> {
            // getReserves() head: reserve0, reserve1, blockTimestampLast.
            let mut bytes = Vec::with_capacity(96);
            bytes.extend_from_slice(&U256::from(self.reserve0).to_be_bytes::<32>());
            bytes.extend_from_slice(&U256::from(self.reserve1).to_be_bytes::<32>());
            bytes.extend_from_slice(&[0u8; 32]);
            Ok(Bytes::from(bytes))
        }
    }

    fn reserves_io(reserve0: u64, reserve1: u64) -> ConstructionIo {
        ConstructionIo::new(
            std::sync::Arc::new(NoDb),
            std::sync::Arc::new(ReservesRpc { reserve0, reserve1 }),
        )
    }

    /// The `I256` -> `i32` narrowing exists ONCE, with one refusal type: the
    /// construction path and the refresh path read the same rule, so a tick the
    /// pool state cannot hold is named the same way whoever reads it — and never
    /// becomes a zero.
    #[test]
    fn a_slot0_tick_wider_than_the_state_stores_is_a_refusal_not_a_zero() {
        let refusal = crate::bot_core::pool_builder::builder::narrow_slot0_tick(
            I256::try_from(1i64 << 40).unwrap(),
        )
        .expect_err("a tick past i32 is not a tick");
        assert_eq!(
            refusal.to_string(),
            "slot0 tick 1099511627776 does not fit the stored tick width"
        );
        assert_eq!(
            crate::bot_core::pool_builder::builder::narrow_slot0_tick(
                I256::try_from(-60i32).unwrap()
            )
            .unwrap(),
            -60,
            "a negative tick inside the range narrows with its sign"
        );
    }

    /// An RPC serving one canned `slot0()` answer for every call — the V3
    /// fetch's decode is then observable without a chain.
    struct Slot0Rpc {
        slot0: Vec<u8>,
    }

    #[async_trait]
    impl RpcConstruction for Slot0Rpc {
        async fn get_block_number(&self) -> Result<u64, ProviderError> {
            Ok(100)
        }

        async fn get_block(
            &self,
            _block_number: u64,
        ) -> Result<Option<degenbot_rpc::provider::EthBlock>, ProviderError> {
            Ok(None)
        }

        async fn get_block_timestamp(
            &self,
            _block_number: u64,
        ) -> Result<Option<u64>, ProviderError> {
            Ok(None)
        }

        async fn get_code(
            &self,
            _address: Address,
            _block_number: Option<u64>,
        ) -> Result<Bytes, ProviderError> {
            Ok(Bytes::new())
        }

        async fn get_balance(
            &self,
            _address: Address,
            _block_number: Option<u64>,
        ) -> Result<U256, ProviderError> {
            Ok(U256::ZERO)
        }

        async fn call(
            &self,
            _to: Address,
            data: Bytes,
            _block_number: Option<u64>,
        ) -> Result<Bytes, ProviderError> {
            if data.as_ref() == degenbot_rpc::abi::selector(b"slot0()") {
                return Ok(Bytes::from(self.slot0.clone()));
            }
            Err(unavailable())
        }
    }

    /// A core holding one registered V3 pool at tick `tick`.
    fn v3_state(tick: i32) -> (StateLock<BotState>, u64) {
        let state = StateLock::new(BotState::new());
        let pool_id = state
            .write_at(LockSite::Orchestrator)
            .register_v3_pool(&degenbot_pools::RegisterV3PoolParams {
                address: Address::from([0xddu8; 20]),
                token0: Address::from([0xa0u8; 20]),
                token1: Address::from([0xa1u8; 20]),
                fee: 500,
                tick_spacing: 10,
                factory: Address::from([0xf0u8; 20]),
                sqrt_price_x96: U256::from(1u128) << 96,
                liquidity: 1_000_000,
                tick,
                update_block: 100,
                ..Default::default()
            })
            .expect("test setup: V3 registration");
        (state, pool_id)
    }

    /// A `slot0` answer whose tick word is not a canonical `int24` refuses the
    /// refresh: the pool's price and tick are left exactly as registered,
    /// never re-stamped at tick 0.
    #[tokio::test]
    async fn a_non_canonical_slot0_tick_refuses_the_refresh_instead_of_applying_tick_zero() {
        let (state, pool_id) = v3_state(-50);

        // `-123` at int24 is `0xffff85`; answered with its high bytes zero this
        // word is not sign-extended, so it is not the `int24` `slot0()` declares.
        let mut bytes = U256::from(2u128 << 96).to_be_bytes::<32>().to_vec();
        let mut tick_word = [0u8; 32];
        tick_word[29..32].copy_from_slice(&[0xff, 0xff, 0x85]);
        bytes.extend_from_slice(&tick_word);
        let io = ConstructionIo::new(
            std::sync::Arc::new(NoDb),
            std::sync::Arc::new(Slot0Rpc { slot0: bytes }),
        );

        let error = refresh_pool(&state, pool_id, &io, Some(101))
            .await
            .expect_err("an uncanonical slot0 tick is a decode refusal");

        assert!(
            matches!(
                error,
                RefreshError::Provider(ProviderError::DecodingError { .. })
            ),
            "expected a decode refusal, got {error:?}"
        );

        let guard = state.read_at(LockSite::Orchestrator);
        let pool = guard
            .pool_slice::<degenbot_pools::V3PoolState>(pool_id)
            .expect("registered");
        assert_eq!(pool.tick, -50, "the refused read moved no tick");
        assert_eq!(
            pool.sqrt_price_x96,
            U256::from(1u128) << 96,
            "the refused read moved no price"
        );
        assert_eq!(pool.update_block, 100, "the refused read moved no clock");
    }

    /// The reserve-pair half of the choreography: a fetched pair that differs
    /// from the registered one is applied and reports `Changed`; a pair that
    /// matches (or an observation older than the pool's own clock) applies
    /// nothing and reports `Unchanged`.
    #[tokio::test]
    async fn a_differing_reserve_pair_is_applied_and_a_matching_one_is_unchanged() {
        let (state, pool_id) = v2_state(); // 1000 / 2000, clock at block 100

        assert_eq!(
            refresh_pool(&state, pool_id, &reserves_io(5_000, 6_000), Some(101))
                .await
                .unwrap(),
            RefreshOutcome::Changed,
            "a differing pair is applied"
        );
        let (reserve0, reserve1, update_block) = {
            let guard = state.read_at(LockSite::Orchestrator);
            let pool = guard
                .pool_slice::<degenbot_pools::V2PoolState>(pool_id)
                .expect("registered");
            (pool.reserve0, pool.reserve1, pool.update_block)
        };
        assert_eq!((reserve0, reserve1), (U112::from(5_000), U112::from(6_000)));
        assert_eq!(update_block, 101, "the observation block is stamped");

        assert_eq!(
            refresh_pool(&state, pool_id, &reserves_io(5_000, 6_000), Some(102))
                .await
                .unwrap(),
            RefreshOutcome::Unchanged,
            "a matching pair applies nothing"
        );

        assert_eq!(
            refresh_pool(&state, pool_id, &reserves_io(1, 2), Some(100))
                .await
                .unwrap(),
            RefreshOutcome::Unchanged,
            "an observation at/below the pool clock is refused, never replayed"
        );
        let guard = state.read_at(LockSite::Orchestrator);
        let pool = guard
            .pool_slice::<degenbot_pools::V2PoolState>(pool_id)
            .expect("registered");
        assert_eq!(
            (pool.reserve0, pool.reserve1),
            (U112::from(5_000), U112::from(6_000))
        );
        assert_eq!(
            pool.update_block, 101,
            "the refused observation moved nothing"
        );
    }

    /// The write door's stamp: a read resolved at a block is At(block), and only
    /// a state with no chain-derived stamp is `NeverAdvanced` — the two used to
    /// share the number 0.
    ///
    /// The block-0 fold is the door's, and this test pins it: `At(0)` never
    /// travels the wire as a silent second meaning of the sentinel's `0`.
    #[test]
    fn the_update_block_type_keeps_never_advanced_apart_from_a_read() {
        let read = UpdateBlock::read_at(101);
        assert_eq!(read.block(), Some(101), "a read names its block");
        assert_eq!(read.stamp(), 101, "the state stores the block it read");
        assert_eq!(
            UpdateBlock::NeverAdvanced.block(),
            None,
            "never-advanced names no block at all"
        );
        assert_eq!(
            UpdateBlock::NeverAdvanced.stamp(),
            0,
            "and keeps the 0 every reader treats as never-stale"
        );
        assert_ne!(
            UpdateBlock::read_at(101),
            UpdateBlock::NeverAdvanced,
            "a read is never the sentinel"
        );
    }

    /// The block-0 round trip: the state stores one `u64`, so a genesis read
    /// would read back as never-advanced. The write door is the ONE place that
    /// says so — it folds `At(0)` into the sentinel, and every reader then sees
    /// the same value the store holds.
    #[test]
    fn a_block_zero_read_folds_to_never_advanced_at_the_write_door() {
        let genesis = UpdateBlock::read_at(0);
        assert_eq!(
            genesis,
            UpdateBlock::NeverAdvanced,
            "the door folds a genesis read: its 0 is the sentinel's own 0"
        );
        assert_eq!(
            genesis.stamp(),
            0,
            "the stored wire value is the sentinel's, so the round trip is stable"
        );
        assert_eq!(
            genesis.block(),
            None,
            "no reader can mistake the folded read for a block-0 read"
        );
        assert_eq!(
            UpdateBlock::read_at(1).block(),
            Some(1),
            "the next block reads back as itself — the fold is block 0's alone"
        );
    }

    /// An RPC serving one canned Vault getPoolTokens answer, recording the block
    /// it was asked at.
    struct VaultRpc {
        head: u64,
        balances: [u64; 2],
        #[expect(
            clippy::option_option,
            reason = "the outer flag is 'the probe was asked', the inner is the call's own optional block"
        )]
        asked_at: std::sync::Mutex<Option<Option<u64>>>,
    }

    fn vault_rpc(head: u64, balances: [u64; 2]) -> std::sync::Arc<VaultRpc> {
        std::sync::Arc::new(VaultRpc {
            head,
            balances,
            asked_at: std::sync::Mutex::new(None),
        })
    }

    #[async_trait]
    impl RpcConstruction for VaultRpc {
        async fn get_block_number(&self) -> Result<u64, ProviderError> {
            Ok(self.head)
        }

        async fn get_block(
            &self,
            _block_number: u64,
        ) -> Result<Option<degenbot_rpc::provider::EthBlock>, ProviderError> {
            Ok(None)
        }

        async fn get_block_timestamp(
            &self,
            _block_number: u64,
        ) -> Result<Option<u64>, ProviderError> {
            Ok(None)
        }

        async fn get_code(
            &self,
            _address: Address,
            _block_number: Option<u64>,
        ) -> Result<Bytes, ProviderError> {
            Ok(Bytes::new())
        }

        async fn get_balance(
            &self,
            _address: Address,
            _block_number: Option<u64>,
        ) -> Result<U256, ProviderError> {
            Ok(U256::ZERO)
        }

        async fn call(
            &self,
            _to: Address,
            _data: Bytes,
            block_number: Option<u64>,
        ) -> Result<Bytes, ProviderError> {
            *self.asked_at.lock().expect("the probe lock") = Some(block_number);
            // getPoolTokens returns (address[] tokens, uint256[] balances,
            // uint256 lastChangeBlock): two offset heads, then the arrays.
            let mut bytes = Vec::with_capacity(288);
            for word in [U256::from(0x60u64), U256::from(0xc0u64), U256::ZERO] {
                bytes.extend_from_slice(&word.to_be_bytes::<32>());
            }
            bytes.extend_from_slice(&U256::from(2u64).to_be_bytes::<32>());
            for token in [Address::from([0x01u8; 20]), Address::from([0x02u8; 20])] {
                let mut word = [0u8; 32];
                word[12..].copy_from_slice(token.as_slice());
                bytes.extend_from_slice(&word);
            }
            bytes.extend_from_slice(&U256::from(2u64).to_be_bytes::<32>());
            for balance in self.balances {
                bytes.extend_from_slice(&U256::from(balance).to_be_bytes::<32>());
            }
            Ok(Bytes::from(bytes))
        }
    }

    /// A core holding one registered Balancer weighted pool at block 100.
    fn balancer_state() -> (StateLock<BotState>, u64) {
        let state = StateLock::new(BotState::new());
        let pool_id = state
            .write_at(LockSite::Orchestrator)
            .register_balancer_weighted_pool(&degenbot_pools::RegisterBalancerWeightedPoolParams {
                address: Address::from([0x72u8; 20]),
                vault: Address::from([0xBAu8; 20]),
                pool_id: [0x07u8; 32],
                tokens: vec![Address::from([0x01u8; 20]), Address::from([0x02u8; 20])],
                weights: vec![U256::from(1u8), U256::from(1u8)],
                scaling_factors: vec![U256::from(1u8), U256::from(1u8)],
                swap_fee: 0,
                pow_version: 1,
                balances: vec![U256::from(1_000u64), U256::from(2_000u64)],
                update_block: 100,
            })
            .expect("test setup: Balancer registration");
        (state, pool_id)
    }

    /// A refresh whose caller resolved NO block reads at the head and is STAMPED
    /// with it: the state records the block the read actually used, never the 0
    /// every reader treats as never-advanced.
    #[tokio::test]
    async fn a_refresh_without_a_block_stamps_the_head_it_read_at() {
        let (state, pool_id) = balancer_state();
        let rpc = vault_rpc(555, [3_000, 4_000]);
        let io = ConstructionIo::new(std::sync::Arc::new(NoDb), rpc.clone());

        assert_eq!(
            refresh_pool(&state, pool_id, &io, None)
                .await
                .expect("the no-block refresh reads at head"),
            RefreshOutcome::Changed,
            "the differing balances are applied"
        );

        assert_eq!(
            *rpc.asked_at.lock().expect("the probe lock"),
            Some(Some(555)),
            "the read used the head it is stamped with"
        );
        let guard = state.read_at(LockSite::Orchestrator);
        let pool = guard
            .pool_slice::<degenbot_pools::BalancerWeightedPoolState>(pool_id)
            .expect("registered");
        assert_eq!(
            pool.update_block, 555,
            "the stamp is At(head), not NeverAdvanced"
        );
        assert_eq!(
            pool.balances.to_vec(),
            vec![U256::from(3_000u64), U256::from(4_000u64)],
            "the fetched balances landed with the stamp"
        );
    }

    /// A REFUSED apply is a typed refusal, never a reported change.
    ///
    /// The family-keyed doors answer `None` when the row they were handed is not
    /// the family they write, and every refresh arm reports `Changed` off that
    /// answer — so a discarded `None` reported a change the state never saw.
    #[test]
    fn a_refused_apply_is_a_typed_refusal_never_a_reported_change() {
        let refused = applied(7, "apply_sync_by_pool_id", None)
            .expect_err("a refused apply is a refusal, not a change");
        assert!(
            matches!(
                refused,
                RefreshError::ApplyRefused {
                    pool_id: 7,
                    op: "apply_sync_by_pool_id"
                }
            ),
            "the refusal names the pool and the verb: {refused}"
        );
        assert_eq!(
            applied(7, "apply_sync_by_pool_id", Some(7)).expect("an applied row is not a refusal"),
            7,
            "an applied row carries its pool id through"
        );
    }
}
