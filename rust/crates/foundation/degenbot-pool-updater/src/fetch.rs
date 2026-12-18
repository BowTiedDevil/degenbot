//! Typed async fetcher wrappers + decode-to-row-input mapping for the
//! Rust-owned pool-updater chunk loop.
//!
//! These wrap [`degenbot_rpc::provider::LogFetcher::fetch_logs_chunked`]
//! and the `degenbot-decoders` leaves (the `PoolCreated` decoders from
//! [`degenbot_decoders::pool_created_decoder`] and the existing V3/V4
//! liquidity decoders), returning either decoder-native structs (pool
//! creation — mapped to `V*PoolRowInput` by the chunk loop)
//! or DB-ready [`LiquidityDelta`]s (liquidity — the apply step
//! consumes these directly).
//!
//! The pure decode helpers ([`decode_pool_created_log`] /
//! [`decode_v3_liquidity_log`] / [`decode_v4_liquidity_log`]) are exposed so
//! they can be unit-tested WITHOUT a live RPC node (the fetchers themselves
//! need one — round-trip tests for them are integration-only).

use std::collections::HashMap;
use std::sync::Arc;

use alloy::primitives::{Address, B256, I256};
use alloy::rpc::types::Log;
use degenbot_core::errors::{ProviderError, ProviderResult};
use degenbot_db::{ChainPosition, LiquidityDelta};
use degenbot_decoders::pool_created_decoder::{
    decode_aerodrome_v2_pool_created_log, decode_aerodrome_v3_pool_created_log,
    decode_v2_pair_created_log, decode_v3_pool_created_log, decode_v4_initialize_log,
    AerodromeV2PoolCreatedEvent, AerodromeV3PoolCreatedEvent, V2PairCreatedEvent,
    V3PoolCreatedEvent, V4InitializeEvent, AERODROME_V2_POOL_CREATED_TOPIC,
    AERODROME_V3_POOL_CREATED_TOPIC, V2_PAIR_CREATED_TOPIC, V3_POOL_CREATED_TOPIC,
    V4_INITIALIZE_TOPIC,
};
use degenbot_decoders::v3_mint_burn_decoder::{decode_v3_burn_log, decode_v3_mint_log};
use degenbot_decoders::v4_modify_liquidity_decoder::decode_v4_modify_liquidity_log;
use degenbot_pools::{ConcentratedLiquidityVariant, Identity, ReservePairVariant};
use degenbot_rpc::abi::{ContractRead, IAerodromeFactory};
use degenbot_rpc::provider::{AlloyProvider, LogFetcher};

use crate::spec::{ExchangeSpec, RpcFeeCall};

/// The Uniswap family a pool-creation event belongs to — drives the topic0
/// filter + the decode leaf the fetcher dispatches to.
///
/// The discriminant is the exchange's family — the dispatch key the chunk loop
/// selects its decode leaf by.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PoolFamily {
    /// Canonical Uniswap V2 `PairCreated` (no `stable` flag). Shared by
    /// `Uniswap` V2, `PancakeSwap` V2, `SushiSwap` V2, `Swapbased` V2.
    V2,
    /// Aerodrome V2 `PoolCreated` (the `stable`-flag variant).
    AerodromeV2,
    /// Uniswap V3 `PoolCreated`. Shared by `PancakeSwap` V3 + `SushiSwap` V3.
    V3,
    /// Aerodrome V3 (CL) `PoolCreated` — the canonical V3 topic shape with the
    /// indexed fee tier replaced by the indexed tick spacing, and no fee field.
    AerodromeV3,
    /// Uniswap V4 `Initialize` (the V4 `PoolCreated`).
    V4,
}

impl PoolFamily {
    /// Project the pool taxonomy onto the decode family (ADR-059 D1).
    ///
    /// The decode station LAGS the taxonomy on structure, not species: a
    /// balance-vector pool has no `PoolCreated`-style creation event here, so
    /// Curve/Balancer project to `None`. Every fork whose creation event has its
    /// own declaration is its own family: an `AerodromeV2` pair carries a
    /// `stable` flag, and an Aerodrome V3 (CL) pool carries a tick spacing where
    /// the canonical V3 event carries its fee tier. `ConcentratedLiquidityVariant`
    /// does not distinguish the concentrated-liquidity forks, so a CL identity
    /// projects to `V3` here; an exchange's own resolved family is the authority
    /// the chunk loop dispatches on.
    #[must_use]
    pub fn from_identity(identity: &Identity) -> Option<Self> {
        match identity {
            Identity::ReservePair { variant, .. } => match variant {
                ReservePairVariant::UniswapV2 => Some(Self::V2),
                ReservePairVariant::AerodromeV2 { .. } => Some(Self::AerodromeV2),
            },
            Identity::ConcentratedLiquidity { variant, .. } => match variant {
                ConcentratedLiquidityVariant::UniswapV3 => Some(Self::V3),
                ConcentratedLiquidityVariant::UniswapV4 => Some(Self::V4),
            },
            // The decode station carries no balance-vector creation event: it
            // LAGs the taxonomy.
            Identity::BalanceVector { .. } => None,
        }
    }

    /// The topic0 hash for this family's pool-creation event.
    #[must_use]
    pub const fn topic0(&self) -> B256 {
        match self {
            Self::V2 => V2_PAIR_CREATED_TOPIC,
            Self::AerodromeV2 => AERODROME_V2_POOL_CREATED_TOPIC,
            Self::V3 => V3_POOL_CREATED_TOPIC,
            Self::AerodromeV3 => AERODROME_V3_POOL_CREATED_TOPIC,
            Self::V4 => V4_INITIALIZE_TOPIC,
        }
    }
}

/// A decoded `PoolCreated`/`Initialize` event, family-tagged.
///
/// The chunk loop maps each variant to the family-specific
/// `V*PoolRowInput` (carrying the `exchange_id`/`fee_denominator`/`kind`
/// context the leaf correctly avoids).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DecodedPoolCreated {
    /// Canonical V2 `PairCreated` (no `stable` flag).
    V2(V2PairCreatedEvent),
    /// Aerodrome V2 `PoolCreated` (with `stable`).
    AerodromeV2(AerodromeV2PoolCreatedEvent),
    /// V3 `PoolCreated`.
    V3(V3PoolCreatedEvent),
    /// Aerodrome V3 (CL) `PoolCreated` (no fee in the event).
    AerodromeV3(AerodromeV3PoolCreatedEvent),
    /// V4 `Initialize`.
    V4(V4InitializeEvent),
}

/// Decode a single `PoolCreated`/`Initialize` log for the given family.
///
/// Pure (no RPC). Returns `None` if the log's topic0 doesn't match the
/// family's signature, the data is malformed, or the indexed fields are
/// out of range (see each decode leaf's reject conditions).
#[must_use]
pub fn decode_pool_created_log(log: &Log, family: PoolFamily) -> Option<DecodedPoolCreated> {
    match family {
        PoolFamily::V2 => decode_v2_pair_created_log(log).map(DecodedPoolCreated::V2),
        PoolFamily::AerodromeV2 => {
            decode_aerodrome_v2_pool_created_log(log).map(DecodedPoolCreated::AerodromeV2)
        }
        PoolFamily::V3 => decode_v3_pool_created_log(log).map(DecodedPoolCreated::V3),
        PoolFamily::AerodromeV3 => {
            decode_aerodrome_v3_pool_created_log(log).map(DecodedPoolCreated::AerodromeV3)
        }
        PoolFamily::V4 => decode_v4_initialize_log(log).map(DecodedPoolCreated::V4),
    }
}

/// Fetch `PoolCreated`/`Initialize` logs for a single factory address across a
/// block range + decode each into a [`DecodedPoolCreated`].
///
/// The `factory_address` is the emitter (the `address` filter on
/// `eth_getLogs`) — for V2/V3 it's the factory contract; for V4 it's the
/// singleton `PoolManager`. The family drives the topic0 + the decode leaf.
///
/// # Errors
///
/// Returns [`ProviderError`] on RPC failure, a malformed filter (bad address
/// / topic), or an invalid block range.
pub async fn fetch_pool_created_logs(
    fetcher: &LogFetcher,
    from_block: u64,
    to_block: u64,
    factory_address: Address,
    family: PoolFamily,
) -> ProviderResult<Vec<DecodedPoolCreated>> {
    let topic0 = family.topic0();
    let logs = fetch_logs(fetcher, from_block, to_block, Some(factory_address), topic0).await?;
    decode_created_logs(&logs, family)
}

/// Decode every fetched creation log, refusing a log that matched the topic
/// filter but does not decode for the requested family. A malformed creation
/// event is not an absent pool: dropping it would let the pool's later
/// liquidity events land on an unknown row with no error to attribute.
fn decode_created_logs(
    logs: &[Log],
    family: PoolFamily,
) -> ProviderResult<Vec<DecodedPoolCreated>> {
    logs.iter()
        .map(|log| {
            decode_pool_created_log(log, family).ok_or_else(|| ProviderError::DecodingError {
                message: format!(
                    "pool-creation log at block {:?} index {:?} did not decode for family {family:?}",
                    log.block_number, log.log_index
                ),
            })
        })
        .collect()
}

/// Spec-aware `PoolCreated`/`Initialize` fetch: like
/// [`fetch_pool_created_logs`] but resolved from an [`ExchangeSpec`] — the
/// `eth_getLogs` filter uses `spec.event_topic`, the exchange's own declared
/// topic0, and each returned log decodes through `spec.family`'s leaf. The
/// chunk loop calls this per in-scope exchange.
///
/// # Errors
///
/// Returns [`ProviderError`](degenbot_core::errors::ProviderError) on RPC
/// failure or an invalid block range.
pub async fn fetch_pool_created_logs_for_spec(
    fetcher: &LogFetcher,
    from_block: u64,
    to_block: u64,
    spec: &ExchangeSpec,
) -> ProviderResult<Vec<DecodedPoolCreated>> {
    let logs = fetch_logs(
        fetcher,
        from_block,
        to_block,
        Some(spec.factory),
        spec.event_topic,
    )
    .await?;
    decode_created_logs(&logs, spec.family)
}

alloy::sol! {
    /// Aerodrome's CL factory: the authoritative per-pool swap fee.
    ///
    /// The factory encapsulates the fee module (a `swapFeeModule` staticcall,
    /// then the `tickSpacingToFee` fallback), so this one read answers what a CL
    /// pool's own `fee()` delegates to.
    interface ICLFactory {
        function getSwapFee(address pool) external view returns (uint24);
    }
}

/// Resolve an Aerodrome pool's fee at `block` from the spec's factory.
///
/// Neither Aerodrome creation event carries a fee: `aerodrome_v2` answers
/// `getFee(pool, stable)` (denominator `10_000`) and `aerodrome_v3` answers
/// `getSwapFee(pool)` (denominator `1_000_000`). Both answers are a point-in-time
/// snapshot — a CL fee moves after creation through custom fees, a dynamic
/// swap-fee module, or a fee-module swap, and a pool's separately mutable
/// `unstakedFee` is not represented at all.
///
/// Returns `Ok(None)` for a spec with no [`RpcFeeCall`] (its fee is a constant
/// or comes from the event).
///
/// # Errors
///
/// Returns [`ProviderError`] from the `eth_call`, a
/// [`ProviderError::DecodingError`] when the answer does not fit the row's
/// `i64` fee column, or a [`ProviderError::DecodingError`] when the spec's fee
/// call describes the other Aerodrome family than the decoded event (the fee
/// would be priced against the wrong pool shape).
pub async fn resolve_aerodrome_fee(
    read: &impl ContractRead,
    spec: &ExchangeSpec,
    decoded: &DecodedPoolCreated,
    block: u64,
) -> ProviderResult<Option<i64>> {
    let Some(call) = spec.rpc_fee_call else {
        return Ok(None);
    };
    match (call, decoded) {
        (RpcFeeCall::AerodromeV2, DecodedPoolCreated::AerodromeV2(event)) => {
            let fee = read
                .read(
                    spec.factory,
                    IAerodromeFactory::getFeeCall {
                        pool: event.pool_address,
                        stable: event.stable,
                    },
                    Some(block),
                )
                .await?;
            Ok(Some(fee_answer_to_i64(fee.to::<u64>())?))
        }
        (RpcFeeCall::AerodromeV3, DecodedPoolCreated::AerodromeV3(event)) => {
            read_aerodrome_v3_swap_fee(read, spec.factory, event.pool_address, block)
                .await
                .map(Some)
        }
        (call, decoded) => Err(ProviderError::DecodingError {
            message: format!("{} ({call:?}) cannot price a {decoded:?} event", spec.name),
        }),
    }
}

/// Read an Aerodrome V3 pool's swap fee from the factory at `block`.
///
/// The CL factory's `getSwapFee(pool)` is the only source of the fee: the
/// Aerodrome V3 `PoolCreated` event carries a tick spacing where canonical V3
/// carries its fee tier, and the CL fee can move after creation.
///
/// # Errors
///
/// Returns the `eth_call` failure, a decode failure for an answer that is not
/// a `uint24`, or a decoding error when the answer does not fit the `i64`
/// fee column.
pub(crate) async fn read_aerodrome_v3_swap_fee(
    read: &impl ContractRead,
    factory: Address,
    pool: Address,
    block: u64,
) -> ProviderResult<i64> {
    let fee = read
        .read(factory, ICLFactory::getSwapFeeCall { pool }, Some(block))
        .await?;
    fee_answer_to_i64(fee.to::<u64>())
}

/// Narrow an on-chain fee answer into the `i64` the fee columns hold.
fn fee_answer_to_i64(fee: u64) -> ProviderResult<i64> {
    i64::try_from(fee).map_err(|_| ProviderError::DecodingError {
        message: format!("fee answer {fee} does not fit the i64 fee column"),
    })
}

/// Decode a V3 `Mint`/`Burn` log into the workspace's one [`LiquidityDelta`].
///
/// Pure (no RPC). Mint events carry a positive `liquidity_delta`; Burn events
/// carry a negative one. Zero-amount events are skipped (the Python chunk
/// loop's "Ignore zero-amount events" filter — matched here on the decoded
/// `amount` field rather than the raw-data-offset check, which was asymmetric
/// between Mint [sender word] + Burn [amount word]). Logs missing
/// `block_number`/`log_index` are skipped (the apply guard requires them as a
/// `(block, log_index)` ordering invariant).
#[must_use]
pub fn decode_v3_liquidity_log(log: &Log) -> Option<LiquidityDelta> {
    decode_v3_liquidity_log_with_pool(log).map(|(_, event)| event)
}

/// Decode a V4 `ModifyLiquidity` log into the workspace's one [`LiquidityDelta`].
///
/// Pure (no RPC). The V4 `liquidity_delta` is already signed (positive for
/// additions, negative for removals — the V4 equivalent of V3's Mint/Burn).
/// Zero-delta events are skipped (mirror the V3 zero-amount skip). Logs
/// missing `block_number`/`log_index` are skipped.
#[must_use]
pub fn decode_v4_liquidity_log(log: &Log) -> Option<LiquidityDelta> {
    let event = decode_v4_modify_liquidity_log(log)?;
    if event.liquidity_delta.is_zero() {
        return None;
    }
    let block_number = log.block_number?;
    let log_index = log.log_index?;
    Some(LiquidityDelta::range(
        ChainPosition::at_log(block_number, log_index),
        event.tick_lower,
        event.tick_upper,
        event.liquidity_delta,
    ))
}

/// Fetch V3 `Mint`/`Burn` liquidity events across a block range + decode each
/// into a DB-ready [`LiquidityDelta`].
///
/// `pool_address` filters to a single pool's Mint/Burn events when `Some`
/// (the per-pool chunk update); `None` fetches ALL V3 pool Mint/Burn events
/// in the range (the backfill scan over the whole chain's V3 activity —
/// expensive but necessary when the pool set is large).
///
/// # Errors
///
/// Returns [`ProviderError`] on RPC failure or an invalid block range.
pub async fn fetch_v3_liquidity_logs(
    fetcher: &LogFetcher,
    from_block: u64,
    to_block: u64,
    pool_address: Option<Address>,
) -> ProviderResult<Vec<LiquidityDelta>> {
    let mint_topic = degenbot_decoders::v3_mint_burn_decoder::V3_MINT_TOPIC;
    let burn_topic = degenbot_decoders::v3_mint_burn_decoder::V3_BURN_TOPIC;
    let logs = fetch_logs_with_topics(
        fetcher,
        from_block,
        to_block,
        pool_address.map(|a| vec![a]),
        Some(vec![mint_topic, burn_topic]),
    )
    .await?;
    Ok(logs.iter().filter_map(decode_v3_liquidity_log).collect())
}

/// Fetch every V4 `PoolManager` state-change log in a block range, in the node's
/// canonical order, filtered to one manager: `Initialize` (the creation
/// carve-out) and `ModifyLiquidity` (the liquidity transition). `Swap` moves
/// no committed row and is never fetched.
///
/// One shared scan serves every pool of the exchange: the caller post-filters by
/// `PoolId`, which is what makes catch-up cost scale with the chain range rather
/// than with the pool count (ADR-119 D5/D10). The topic filter is an OR-group so
/// the node answers with one `eth_getLogs` family.
///
/// # Errors
///
/// [`ProviderError`] on RPC failure; a node that no longer serves the range is
/// the caller's [`crate::AdapterError::EventRangeUnavailable`] classification.
pub async fn fetch_v4_state_change_logs(
    fetcher: &LogFetcher,
    from_block: u64,
    to_block: u64,
    pool_manager_address: Address,
) -> ProviderResult<Vec<Log>> {
    fetch_logs_with_topics(
        fetcher,
        from_block,
        to_block,
        Some(vec![pool_manager_address]),
        Some(vec![
            degenbot_decoders::pool_created_decoder::V4_INITIALIZE_TOPIC,
            degenbot_decoders::v4_modify_liquidity_decoder::V4_MODIFY_LIQUIDITY_TOPIC,
        ]),
    )
    .await
}

/// Fetch V4 `ModifyLiquidity` events across a block range + decode each into a
/// DB-ready [`LiquidityDelta`].
///
/// `pool_manager_address` filters to a single `PoolManager`'s events when
/// `Some`; `None` fetches ALL V4 `PoolManager` `ModifyLiquidity` events in the
/// range. (V4 pools all live inside the singleton `PoolManager`, so the
/// emitter filter is the `PoolManager` address, NOT a per-pool address — the
/// per-pool filter is the topic1 `PoolId`, which the caller can post-filter
/// on if needed; this fetcher returns the whole manager's events for the
/// range.)
///
/// # Errors
///
/// Returns [`ProviderError`] on RPC failure or an invalid block range.
pub async fn fetch_v4_liquidity_logs(
    fetcher: &LogFetcher,
    from_block: u64,
    to_block: u64,
    pool_manager_address: Option<Address>,
) -> ProviderResult<Vec<LiquidityDelta>> {
    let modify_liquidity_topic =
        degenbot_decoders::v4_modify_liquidity_decoder::V4_MODIFY_LIQUIDITY_TOPIC;
    let logs = fetch_logs_with_topics(
        fetcher,
        from_block,
        to_block,
        pool_manager_address.map(|a| vec![a]),
        Some(vec![modify_liquidity_topic]),
    )
    .await?;
    Ok(logs.iter().filter_map(decode_v4_liquidity_log).collect())
}

// ── pool-address-preserving variants ─────────────────────────
//
// The per-pool variants preserve the pool discriminator the chunk loop needs:
// V3 Mint/Burn events are emitted by individual pool contracts (the log emitter
// = the pool address) + V4 `ModifyLiquidity` events carry the `PoolId` in
// topic1 (all emitted by the singleton `PoolManager`). The chunk loop groups by
// pool and calls `apply_v*_liquidity_updates(..., pool_address, events)` with
// an in-scope filter (V3: the pool's `exchange_id` must be in
// `exchanges_to_update`; V4: per-PoolManager is already per-exchange-scoped).

/// Like [`decode_v3_liquidity_log`] but preserves the emitting pool address
/// (V3 Mint/Burn events are emitted BY the pool contract — the log emitter
/// IS the pool address the apply step needs). Pure (no RPC).
///
/// `main`'s `get_v3_liquidity_events` returns a `{pool_address: [events]}`
/// dict — this decode is the building block for that grouping.
#[must_use]
pub fn decode_v3_liquidity_log_with_pool(log: &Log) -> Option<(Address, LiquidityDelta)> {
    // Decode once (avoid the original `decode_v3_liquidity_log`'s double
    // `decode_v3_burn_log` — it re-decodes to decide the sign). Capture
    // `pool_address` from the leaf (it set it from `log.address()`).
    let (pool_address, tick_lower, tick_upper, magnitude, is_burn) = decode_v3_mint_log(log)
        .map(|mint| {
            (
                mint.pool_address,
                mint.tick_lower,
                mint.tick_upper,
                mint.amount,
                false,
            )
        })
        .or_else(|| {
            decode_v3_burn_log(log).map(|burn| {
                (
                    burn.pool_address,
                    burn.tick_lower,
                    burn.tick_upper,
                    burn.amount,
                    true,
                )
            })
        })?;
    if magnitude == 0 {
        return None; // ignore zero-amount events
    }
    let block_number = log.block_number?;
    let log_index = log.log_index?;
    let signed_magnitude = I256::try_from(magnitude).ok()?;
    let liquidity_delta = if is_burn {
        -signed_magnitude
    } else {
        signed_magnitude
    };
    Some((
        pool_address,
        LiquidityDelta::range(
            ChainPosition::at_log(block_number, log_index),
            tick_lower,
            tick_upper,
            liquidity_delta,
        ),
    ))
}

/// Fetch V3 `Mint`/`Burn` liquidity events across a block range + group them
/// by emitting pool address (the chunk loop's whole-chain V3 liquidity scan —
/// `main`'s `get_v3_liquidity_events(w3, start, end)` returns the same
/// `{pool_address: [events]}` shape). The chunk loop then per-pool calls
/// `apply_v3_liquidity_updates_on_conn(&tx, chain_id, pool_address, events)`
/// after the in-scope filter (look up the pool's `exchange_id` via
/// `fetch_pool_by_address_on_conn` + skip if not in `exchanges_to_update`).
///
/// `pool_address = Some(addr)` scopes to a single pool (the targeted backfill);
/// `None` = whole-chain scan (the default — V3 events can't be efficiently
/// RPC-filtered to in-scope exchanges, per `main`'s comment). Events within
/// each pool preserve `(block, log_index)` order (the apply guard requires
/// in-order delivery — `LogFetcher::fetch_logs_chunked` already sorts).
///
/// # Errors
///
/// Returns [`ProviderError`](degenbot_core::errors::ProviderError) on RPC
/// failure or an invalid block range.
pub async fn fetch_v3_liquidity_logs_grouped(
    fetcher: &LogFetcher,
    from_block: u64,
    to_block: u64,
    pool_address: Option<Address>,
) -> ProviderResult<HashMap<Address, Vec<LiquidityDelta>>> {
    let mint_topic = degenbot_decoders::v3_mint_burn_decoder::V3_MINT_TOPIC;
    let burn_topic = degenbot_decoders::v3_mint_burn_decoder::V3_BURN_TOPIC;
    let logs = fetch_logs_with_topics(
        fetcher,
        from_block,
        to_block,
        pool_address.map(|a| vec![a]),
        Some(vec![mint_topic, burn_topic]),
    )
    .await?;
    let mut grouped: HashMap<Address, Vec<LiquidityDelta>> = HashMap::new();
    for log in &logs {
        if let Some((addr, event)) = decode_v3_liquidity_log_with_pool(log) {
            grouped.entry(addr).or_default().push(event);
        }
    }
    Ok(grouped)
}

/// Like [`decode_v4_liquidity_log`] but preserves the V4 `PoolId` (topic1 of
/// the `ModifyLiquidity` event) as a `0x`-prefixed 66-char hex string (the
/// `pool_hash` form `apply_v4_liquidity_updates(pool_hash, ...)` + the
/// `uniswap_v4_pools.pool_hash` column expect). Pure (no RPC)..
///
/// `main`'s `get_v4_liquidity_events` returns a `{pool_id: [events]}` dict —
/// this decode is the building block for that grouping.
#[must_use]
pub fn decode_v4_liquidity_log_with_pool(log: &Log) -> Option<(String, LiquidityDelta)> {
    let (_, pool_id, event) = decode_v4_liquidity_log_with_identity(log)?;
    Some((pool_id.to_string(), event))
}

/// Decode one V4 `ModifyLiquidity` log while preserving the full pool identity:
/// the emitting `PoolManager` plus the indexed `PoolId`.
#[must_use]
pub fn decode_v4_liquidity_log_with_identity(log: &Log) -> Option<(Address, B256, LiquidityDelta)> {
    let event = decode_v4_modify_liquidity_log(log)?;
    if event.liquidity_delta.is_zero() {
        return None;
    }
    let block_number = log.block_number?;
    let log_index = log.log_index?;
    Some((
        log.address(),
        B256::from(event.pool_id),
        LiquidityDelta::range(
            ChainPosition::at_log(block_number, log_index),
            event.tick_lower,
            event.tick_upper,
            event.liquidity_delta,
        ),
    ))
}

/// Group decoded V4 liquidity logs by their full `(PoolManager, PoolId)`
/// identity and order every group by `(block, log_index)`.
#[must_use]
pub fn group_v4_liquidity_logs(logs: &[Log]) -> HashMap<(Address, B256), Vec<LiquidityDelta>> {
    let mut grouped: HashMap<(Address, B256), Vec<LiquidityDelta>> = HashMap::new();
    for log in logs {
        if let Some((manager, pool_id, event)) = decode_v4_liquidity_log_with_identity(log) {
            grouped.entry((manager, pool_id)).or_default().push(event);
        }
    }
    for events in grouped.values_mut() {
        events.sort_by_key(|event| (event.position.block(), event.position.log_index()));
    }
    grouped
}

/// Fetch V4 `ModifyLiquidity` events across a block range + group them by
/// `pool_hash` (the chunk loop's V4 liquidity scan — `main`'s
/// `get_v4_liquidity_events(w3, start, end, address=pool_manager_address)`
/// returns the same `{pool_id: [events]}` shape). The chunk loop then per-pool
/// calls `apply_v4_liquidity_updates_on_conn(&tx, &pool_hash, chain, events)`.
///
/// `pool_manager_address = Some(addr)` scopes to a single `PoolManager` (one
/// exchange's V4 activity — the per-exchange chunk path); `None` = all V4
/// activity across all `PoolManager`s (the cross-exchange backfill — the caller
/// post-filters by manager). Events within each pool preserve `(block,
/// log_index)` order.
///
/// # Errors
///
/// Returns [`ProviderError`](degenbot_core::errors::ProviderError) on RPC
/// failure or an invalid block range.
pub async fn fetch_v4_liquidity_logs_grouped(
    fetcher: &LogFetcher,
    from_block: u64,
    to_block: u64,
    pool_manager_address: Option<Address>,
) -> ProviderResult<HashMap<String, Vec<LiquidityDelta>>> {
    let modify_liquidity_topic =
        degenbot_decoders::v4_modify_liquidity_decoder::V4_MODIFY_LIQUIDITY_TOPIC;
    let logs = fetch_logs_with_topics(
        fetcher,
        from_block,
        to_block,
        pool_manager_address.map(|a| vec![a]),
        Some(vec![modify_liquidity_topic]),
    )
    .await?;
    Ok(group_v4_liquidity_logs(&logs)
        .into_iter()
        .map(|((_, pool_id), events)| (pool_id.to_string(), events))
        .collect())
}

// ── internal fetch helpers ───────────────────────────────────────────────

/// Single-topic fetch (PoolCreated/Initialize). Builds the
/// `eth_getLogs` filter with one topic0 + one address + delegates to the
/// provider's chunked fetcher (big block ranges → per-request chunks with
/// retry). Returns the raw `alloy::Log`s — the caller decodes.
async fn fetch_logs(
    fetcher: &LogFetcher,
    from_block: u64,
    to_block: u64,
    address: Option<Address>,
    topic0: B256,
) -> ProviderResult<Vec<Log>> {
    let addresses = address.map(|a| vec![a.to_string()]);
    let topic_filter = Some(vec![vec![topic0.to_string()]]);
    fetcher
        .fetch_logs_chunked(from_block, to_block, addresses, topic_filter)
        .await
}

/// Multi-topic fetch with positioned topic filters (each entry is one
/// `topics[i]` OR-group sent to the node).
async fn fetch_logs_with_topic_positions(
    fetcher: &LogFetcher,
    from_block: u64,
    to_block: u64,
    addresses: Option<Vec<Address>>,
    topic_positions: Option<Vec<Vec<B256>>>,
) -> ProviderResult<Vec<Log>> {
    let addresses = addresses.map(|addrs| {
        addrs
            .iter()
            .map(degenbot_core::address_utils::address_to_checksum_string)
            .collect::<Vec<_>>()
    });
    let topic_filter = topic_positions.map(|positions| {
        positions
            .iter()
            .map(|opts| opts.iter().map(B256::to_string).collect::<Vec<_>>())
            .collect::<Vec<_>>()
    });
    fetcher
        .fetch_logs_chunked(from_block, to_block, addresses, topic_filter)
        .await
}

/// Multi-topic fetch (V3 `Mint`|`Burn` or V4 `ModifyLiquidity` — a topic0 OR-group).
async fn fetch_logs_with_topics(
    fetcher: &LogFetcher,
    from_block: u64,
    to_block: u64,
    addresses: Option<Vec<Address>>,
    topic0_group: Option<Vec<B256>>,
) -> ProviderResult<Vec<Log>> {
    fetch_logs_with_topic_positions(
        fetcher,
        from_block,
        to_block,
        addresses,
        topic0_group.map(|opts| vec![opts]),
    )
    .await
}

// (No trailing re-export — the fetchers above take `&LogFetcher` directly;
// the chunk loop constructs the `LogFetcher` from the
// provider + `max_blocks_per_request` pool config.)

/// A synchronous bridge over the async per-pool V3/V4 liquidity fetches.
///
/// The per-frame ingress stages tick maps on a synchronous path, so its
/// backfill transport is expressed synchronously. Both methods preserve the
/// updater's family-specific identity and `(block, log_index)` event order.
pub trait LiquidityLogSource: Send + Sync {
    /// Fetch one V3 pool's decoded `Mint`/`Burn` events over the block range.
    ///
    /// # Errors
    ///
    /// A transport or filter failure, as a loud string.
    fn fetch_v3_liquidity_events(
        &self,
        pool_address: Address,
        from_block: u64,
        to_block: u64,
    ) -> Result<Vec<LiquidityDelta>, String>;

    /// Fetch one `(PoolManager, PoolId)`'s decoded `ModifyLiquidity` events.
    ///
    /// # Errors
    ///
    /// A transport or filter failure, as a loud string.
    fn fetch_v4_liquidity_events(
        &self,
        pool_manager: Address,
        pool_id: B256,
        from_block: u64,
        to_block: u64,
    ) -> Result<Vec<LiquidityDelta>, String>;
}

/// The [`LogFetcher`]-backed [`LiquidityLogSource`].
///
/// Each fetch is dispatched onto the shared ambient runtime and awaited over a
/// channel, so the synchronous frame-local path never nests a runtime
/// `block_on` inside the hosted driver's own runtime.
pub struct AlloyLiquidityLogSource {
    fetcher: Arc<LogFetcher>,
    runtime: tokio::runtime::Handle,
}

impl AlloyLiquidityLogSource {
    /// Build over a provider with the given `eth_getLogs` chunk size.
    #[must_use]
    pub fn new(provider: Arc<AlloyProvider>, max_blocks_per_request: u64) -> Self {
        Self {
            fetcher: Arc::new(LogFetcher::new(provider, max_blocks_per_request)),
            runtime: degenbot_core::runtime::get_runtime().handle().clone(),
        }
    }
}

impl LiquidityLogSource for AlloyLiquidityLogSource {
    fn fetch_v3_liquidity_events(
        &self,
        pool_address: Address,
        from_block: u64,
        to_block: u64,
    ) -> Result<Vec<LiquidityDelta>, String> {
        let fetcher = Arc::clone(&self.fetcher);
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        self.runtime.spawn(async move {
            let result =
                fetch_v3_liquidity_logs(&fetcher, from_block, to_block, Some(pool_address))
                    .await
                    .map_err(|e| e.to_string());
            let _ = tx.send(result);
        });
        rx.recv()
            .map_err(|_| "backfill fetch task dropped before returning".to_string())?
    }

    fn fetch_v4_liquidity_events(
        &self,
        pool_manager: Address,
        pool_id: B256,
        from_block: u64,
        to_block: u64,
    ) -> Result<Vec<LiquidityDelta>, String> {
        let fetcher = Arc::clone(&self.fetcher);
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        self.runtime.spawn(async move {
            let result = async {
                let logs = fetch_logs_with_topic_positions(
                    &fetcher,
                    from_block,
                    to_block,
                    Some(vec![pool_manager]),
                    Some(vec![
                        vec![
                            degenbot_decoders::v4_modify_liquidity_decoder::V4_MODIFY_LIQUIDITY_TOPIC,
                        ],
                        vec![pool_id],
                    ]),
                )
                .await?;
                Ok::<_, ProviderError>(
                    group_v4_liquidity_logs(&logs)
                        .remove(&(pool_manager, pool_id))
                        .unwrap_or_default(),
                )
            }
            .await
            .map_err(|e| e.to_string());
            let _ = tx.send(result);
        });
        rx.recv()
            .map_err(|_| "backfill fetch task dropped before returning".to_string())?
    }
}

#[expect(clippy::panic)]
#[cfg(test)]
#[expect(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::run::{map_pool_creations, PoolCreationToWrite};
    use alloy::primitives::{Bytes, Log as AlloyLog, I256, U256};
    use alloy::sol_types::SolCall;

    /// Build a minimal `alloy::rpc::types::Log` with the given emitter,
    /// topics, data, block number + log index (the liquidity decoders need
    /// `block_number`/`log_index` to materialize a `LiquidityDelta`).
    fn make_log(
        address: Address,
        topics: Vec<B256>,
        data: Vec<u8>,
        block_number: u64,
        log_index: u64,
    ) -> Log {
        let inner = AlloyLog::new_unchecked(address, topics, Bytes::from(data));
        Log {
            inner,
            block_hash: None,
            block_number: Some(block_number),
            block_timestamp: None,
            transaction_hash: None,
            transaction_index: None,
            log_index: Some(log_index),
            removed: false,
        }
    }

    fn addr_word(addr: Address) -> B256 {
        let mut word = [0u8; 32];
        word[12..32].copy_from_slice(addr.as_slice());
        B256::new(word)
    }

    fn int24_word(tick: i32) -> B256 {
        let i = I256::try_from(i128::from(tick)).unwrap_or(I256::ZERO);
        B256::from(i.to_be_bytes::<32>())
    }

    fn uint128_word(amount: u128) -> [u8; 32] {
        let mut word = [0u8; 32];
        word[16..32].copy_from_slice(&amount.to_be_bytes());
        word
    }

    // ── PoolFamily.topic0 ────────────────────────────────────────────────

    #[test]
    fn pool_family_topic0_roundtrips_to_constants() {
        assert_eq!(PoolFamily::V2.topic0(), V2_PAIR_CREATED_TOPIC);
        assert_eq!(
            PoolFamily::AerodromeV2.topic0(),
            AERODROME_V2_POOL_CREATED_TOPIC,
        );
        assert_eq!(PoolFamily::V3.topic0(), V3_POOL_CREATED_TOPIC);
        assert_eq!(
            PoolFamily::AerodromeV3.topic0(),
            AERODROME_V3_POOL_CREATED_TOPIC,
        );
        assert_eq!(PoolFamily::V4.topic0(), V4_INITIALIZE_TOPIC);
    }

    // ── decode_pool_created_log dispatch ─────────────────────────────────

    #[test]
    fn decode_pool_created_log_dispatches_v3() {
        let factory = Address::from([0xfa; 20]);
        let token0 = Address::from([0x11; 20]);
        let token1 = Address::from([0x22; 20]);
        let pool = Address::from([0x99; 20]);
        let fee: u32 = 500;
        let tick_spacing: i32 = 10;

        let mut data = vec![0u8; 64];
        data[0..32].copy_from_slice(&int24_word(tick_spacing).0);
        data[12 + 32..32 + 32].copy_from_slice(pool.as_slice());

        let mut fee_topic = [0u8; 32];
        fee_topic[29..32].copy_from_slice(&fee.to_be_bytes()[1..4]);
        let log = make_log(
            factory,
            vec![
                V3_POOL_CREATED_TOPIC,
                addr_word(token0),
                addr_word(token1),
                B256::new(fee_topic),
            ],
            data,
            100,
            0,
        );
        let decoded = decode_pool_created_log(&log, PoolFamily::V3).unwrap();
        match decoded {
            DecodedPoolCreated::V3(ev) => {
                assert_eq!(ev.factory_address, factory);
                assert_eq!(ev.token0, token0);
                assert_eq!(ev.token1, token1);
                assert_eq!(ev.fee, fee);
                assert_eq!(ev.tick_spacing, tick_spacing);
                assert_eq!(ev.pool_address, pool);
            }
            other => panic!("expected V3, got {other:?}"),
        }
    }

    #[test]
    fn a_creation_log_that_fails_to_decode_is_refused_not_dropped() {
        let log = make_log(
            Address::repeat_byte(0xfa),
            vec![V3_POOL_CREATED_TOPIC],
            vec![0u8; 8],
            100,
            0,
        );
        let error = decode_created_logs(&[log], PoolFamily::V3).unwrap_err();
        assert!(
            matches!(error, ProviderError::DecodingError { .. }),
            "an undecodable creation log must refuse, got {error:?}"
        );
    }

    #[test]
    fn decode_pool_created_log_wrong_family_returns_none() {
        // A V3 topic fed to the V2 family → must not decode.
        let log = make_log(
            Address::ZERO,
            vec![V3_POOL_CREATED_TOPIC, B256::ZERO, B256::ZERO, B256::ZERO],
            vec![0u8; 64],
            100,
            0,
        );
        assert!(decode_pool_created_log(&log, PoolFamily::V2).is_none());
    }

    /// The CL `PoolCreated` log: `token0`/`token1`/`tickSpacing` indexed, the
    /// pool address the single data word.
    fn aerodrome_v3_log(factory: Address, pool: Address, tick_spacing: i32) -> Log {
        let mut data = vec![0u8; 32];
        data[12..32].copy_from_slice(pool.as_slice());
        make_log(
            factory,
            vec![
                AERODROME_V3_POOL_CREATED_TOPIC,
                addr_word(Address::from([0x11; 20])),
                addr_word(Address::from([0x22; 20])),
                int24_word(tick_spacing),
            ],
            data,
            1_000,
            0,
        )
    }

    #[test]
    fn decode_pool_created_log_dispatches_aerodrome_v3_tick_spacing() {
        let factory = Address::from([0x5e; 20]);
        let pool = Address::from([0x99; 20]);
        let Some(decoded) = decode_pool_created_log(
            &aerodrome_v3_log(factory, pool, 200),
            PoolFamily::AerodromeV3,
        ) else {
            panic!("the CL topic decodes through its own family");
        };

        match decoded {
            DecodedPoolCreated::AerodromeV3(event) => {
                assert_eq!(event.factory_address, factory);
                assert_eq!(event.tick_spacing, 200);
                assert_eq!(event.pool_address, pool);
            }
            other => panic!("expected the Aerodrome V3 variant, got {other:?}"),
        }
    }

    #[test]
    fn the_canonical_v3_family_refuses_the_aerodrome_v3_topic() {
        // The two declarations differ only in topic0 (same topic count, same data
        // word count), so the family IS the discriminator: the canonical leaf
        // must refuse a CL log instead of reading a tick spacing as a fee tier.
        let log = aerodrome_v3_log(Address::from([0x5e; 20]), Address::from([0x99; 20]), 200);
        assert!(decode_pool_created_log(&log, PoolFamily::V3).is_none());
    }

    // ── the Aerodrome fee read ──────────────────────────────────────────

    /// The `(to, calldata, block)` triples a stubbed transport was asked for.
    type RecordedCalls = std::sync::Mutex<Vec<(Address, Vec<u8>, Option<u64>)>>;

    /// A calldata-keyed transport double: one canned answer (or canned error)
    /// plus every `(to, calldata, block)` it was asked for.
    #[derive(Default)]
    struct FeeTransport {
        answer: Option<Result<Vec<u8>, ProviderError>>,
        calls: RecordedCalls,
    }

    impl FeeTransport {
        fn answer(answer: Vec<u8>) -> Self {
            Self {
                answer: Some(Ok(answer)),
                ..Default::default()
            }
        }

        fn fail(error: ProviderError) -> Self {
            Self {
                answer: Some(Err(error)),
                ..Default::default()
            }
        }

        fn calls(&self) -> Vec<(Address, Vec<u8>, Option<u64>)> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl ContractRead for FeeTransport {
        fn call(
            &self,
            to: Address,
            data: Bytes,
            block: Option<u64>,
        ) -> impl std::future::Future<Output = ProviderResult<Bytes>> + Send {
            self.calls.lock().unwrap().push((to, data.to_vec(), block));
            std::future::ready(match &self.answer {
                Some(Ok(answer)) => Ok(Bytes::from(answer.clone())),
                Some(Err(error)) => Err(error.clone()),
                None => Err(ProviderError::RpcError {
                    code: -32000,
                    message: "no canned answer".to_string(),
                }),
            })
        }
    }

    fn run_block_on<F: std::future::Future>(future: F) -> F::Output {
        degenbot_core::runtime::get_runtime().block_on(future)
    }

    /// A `uint24` return word (the `getSwapFee` answer shape).
    fn uint24_answer(fee: u32) -> Vec<u8> {
        let mut word = [0u8; 32];
        word[29..32].copy_from_slice(&fee.to_be_bytes()[1..4]);
        word.to_vec()
    }

    fn aerodrome_v3_spec(factory: Address) -> ExchangeSpec {
        ExchangeSpec {
            id: 7,
            chain_id: 8453,
            name: "aerodrome_v3".to_string(),
            factory,
            family: PoolFamily::AerodromeV3,
            event_topic: AERODROME_V3_POOL_CREATED_TOPIC,
            fee_denominator: 1_000_000,
            v2_fee_token: None,
            rpc_fee_call: Some(RpcFeeCall::AerodromeV3),
        }
    }

    fn aerodrome_v2_spec(factory: Address) -> ExchangeSpec {
        ExchangeSpec {
            id: 9,
            chain_id: 8453,
            name: "aerodrome_v2".to_string(),
            factory,
            family: PoolFamily::AerodromeV2,
            event_topic: AERODROME_V2_POOL_CREATED_TOPIC,
            fee_denominator: 10_000,
            v2_fee_token: None,
            rpc_fee_call: Some(RpcFeeCall::AerodromeV2),
        }
    }

    fn aerodrome_v3_decoded(
        factory: Address,
        pool: Address,
        tick_spacing: i32,
    ) -> DecodedPoolCreated {
        DecodedPoolCreated::AerodromeV3(AerodromeV3PoolCreatedEvent {
            factory_address: factory,
            token0: Address::from([0x11; 20]),
            token1: Address::from([0x22; 20]),
            tick_spacing,
            pool_address: pool,
        })
    }

    fn aerodrome_v2_decoded(factory: Address, pool: Address, stable: bool) -> DecodedPoolCreated {
        DecodedPoolCreated::AerodromeV2(AerodromeV2PoolCreatedEvent {
            factory_address: factory,
            token0: Address::from([0x33; 20]),
            token1: Address::from([0x44; 20]),
            stable,
            pool_address: pool,
        })
    }

    #[test]
    fn aerodrome_v3_pool_creation_fee_comes_from_get_swap_fee_at_the_chunk_block() {
        let factory = Address::from([0x5e; 20]);
        let pool = Address::from([0x99; 20]);
        let transport = FeeTransport::answer(uint24_answer(500));

        let rows = run_block_on(map_pool_creations(
            &transport,
            &aerodrome_v3_spec(factory),
            vec![aerodrome_v3_decoded(factory, pool, 200)],
            1_000,
        ))
        .unwrap();

        match &rows[0] {
            PoolCreationToWrite::V3 { exchange_id, row } => {
                assert_eq!(*exchange_id, 7);
                assert_eq!(row.address, pool);
                assert_eq!(
                    row.fee, 500,
                    "the CL event carries no fee: the RPC answer is the fee",
                );
                assert_eq!(
                    row.tick_spacing, 200,
                    "the tick spacing is the event's own field",
                );
            }
            other => panic!("expected a V3 row, got {other:?}"),
        }

        let calls = transport.calls();
        assert_eq!(calls.len(), 1, "one eth_call per pool per chunk");
        assert_eq!(calls[0].0, factory, "the read targets the spec's factory");
        assert_eq!(
            calls[0].1,
            ICLFactory::getSwapFeeCall { pool }.abi_encode(),
            "getSwapFee(address)",
        );
        assert_eq!(calls[0].2, Some(1_000), "priced at the chunk block");
    }

    #[test]
    fn aerodrome_v2_pool_creation_fee_comes_from_get_fee_with_the_pools_stable_flag() {
        let factory = Address::from([0xae; 20]);
        let pool = Address::from([0x77; 20]);
        let transport = FeeTransport::answer(U256::from(25u64).to_be_bytes::<32>().to_vec());

        let rows = run_block_on(map_pool_creations(
            &transport,
            &aerodrome_v2_spec(factory),
            vec![aerodrome_v2_decoded(factory, pool, true)],
            42,
        ))
        .unwrap();

        match &rows[0] {
            PoolCreationToWrite::V2 { row, .. } => {
                assert_eq!(row.fee_token0, 25);
                assert_eq!(row.fee_token1, 25);
                assert_eq!(row.stable, Some(true));
            }
            other => panic!("expected a V2 row, got {other:?}"),
        }

        let calls = transport.calls();
        assert_eq!(
            calls[0].1,
            IAerodromeFactory::getFeeCall { pool, stable: true }.abi_encode(),
            "getFee(address,bool) carries the pool's own stable flag",
        );
        assert_eq!(calls[0].2, Some(42), "priced at the chunk block");
    }

    #[test]
    fn an_aerodrome_fee_call_failure_is_a_loud_provider_error() {
        let transport = FeeTransport::fail(ProviderError::RpcError {
            code: -32000,
            message: "fee module reverted".to_string(),
        });
        let factory = Address::from([0x5e; 20]);

        let error = run_block_on(map_pool_creations(
            &transport,
            &aerodrome_v3_spec(factory),
            vec![aerodrome_v3_decoded(
                factory,
                Address::from([0x99; 20]),
                200,
            )],
            1_000,
        ))
        .unwrap_err();

        assert!(
            matches!(error, ProviderError::RpcError { .. }),
            "a chunk that cannot price its pools surfaces the transport failure, got {error:?}",
        );
    }

    #[test]
    fn a_fee_call_describing_the_other_aerodrome_family_is_refused_before_the_call() {
        let factory = Address::from([0x5e; 20]);
        let transport = FeeTransport::answer(uint24_answer(500));

        let error = run_block_on(map_pool_creations(
            &transport,
            &aerodrome_v3_spec(factory),
            vec![aerodrome_v2_decoded(
                factory,
                Address::from([0x77; 20]),
                false,
            )],
            1_000,
        ))
        .unwrap_err();

        assert!(
            matches!(error, ProviderError::DecodingError { .. }),
            "the CL fee call must not price a V2 pool, got {error:?}",
        );
        assert!(
            transport.calls().is_empty(),
            "the refusal happens before any eth_call",
        );
    }

    #[test]
    #[expect(clippy::assert_is_empty)]
    fn a_v2_spec_missing_its_constant_fee_refuses_pool_creation() {
        let factory = Address::from([0x1f; 20]);
        let mut spec = aerodrome_v3_spec(factory);
        spec.name = "uniswap_v2".to_string();
        spec.family = PoolFamily::V2;
        spec.event_topic = V2_PAIR_CREATED_TOPIC;
        spec.v2_fee_token = None;
        spec.rpc_fee_call = None;
        let transport = FeeTransport::answer(vec![]);
        let event = DecodedPoolCreated::V2(V2PairCreatedEvent {
            factory_address: factory,
            token0: Address::from([0x11; 20]),
            token1: Address::from([0x22; 20]),
            pool_address: Address::from([0x99; 20]),
        });
        let error =
            run_block_on(map_pool_creations(&transport, &spec, vec![event], 100)).unwrap_err();
        assert!(
            matches!(error, ProviderError::DecodingError { .. }),
            "a V2 spec without its fee must refuse, got {error:?}"
        );
        assert!(transport.calls().is_empty());
    }

    #[test]
    fn a_non_aerodrome_spec_resolves_no_fee_and_makes_no_call() {
        let factory = Address::from([0x1f; 20]);
        let mut spec = aerodrome_v3_spec(factory);
        spec.name = "uniswap_v3".to_string();
        spec.family = PoolFamily::V3;
        spec.event_topic = V3_POOL_CREATED_TOPIC;
        spec.rpc_fee_call = None;
        let transport = FeeTransport::answer(uint24_answer(500));

        let fee = run_block_on(resolve_aerodrome_fee(
            &transport,
            &spec,
            &aerodrome_v3_decoded(factory, Address::from([0x99; 20]), 200),
            1_000,
        ))
        .unwrap();

        assert_eq!(fee, None);
        assert_eq!(transport.calls().len(), 0);
    }

    // ── decode_v3_liquidity_log (Mint → positive, Burn → negative) ──────

    #[test]
    fn decode_v3_mint_log_yields_positive_delta() {
        let pool = Address::from([0xaa; 20]);
        let sender = Address::from([0xbb; 20]);
        let owner = Address::from([0xcc; 20]);
        let tick_lower = -60;
        let tick_upper = 60;
        let amount = 1_000_000u128;

        // data = abi.encode(address sender, uint128 amount, uint256, uint256)
        let mut data = Vec::with_capacity(128);
        let mut sender_word = [0u8; 32];
        sender_word[12..32].copy_from_slice(sender.as_slice());
        data.extend_from_slice(&sender_word);
        data.extend_from_slice(&uint128_word(amount));
        data.extend_from_slice(&[0u8; 32]); // amount0
        data.extend_from_slice(&[0u8; 32]); // amount1

        let log = make_log(
            pool,
            vec![
                degenbot_decoders::v3_mint_burn_decoder::V3_MINT_TOPIC,
                owner.into_word(),
                int24_word(tick_lower),
                int24_word(tick_upper),
            ],
            data,
            1234,
            7,
        );
        let event = decode_v3_liquidity_log(&log).unwrap();
        assert_eq!(event.position.block(), 1234);
        assert_eq!(event.position.log_index(), Some(7));
        assert_eq!(event.tick_lower, tick_lower);
        assert_eq!(event.tick_upper, tick_upper);
        assert_eq!(event.liquidity_delta, I256::try_from(amount).unwrap());
        assert!(event.liquidity_delta.is_positive());
    }

    #[test]
    fn decode_v3_burn_log_yields_negative_delta() {
        let pool = Address::from([0xaa; 20]);
        let owner = Address::from([0xcc; 20]);
        let tick_lower = -60;
        let tick_upper = 60;
        let amount = 1_000_000u128;

        // Burn data = abi.encode(uint128 amount, uint256, uint256)
        let mut data = Vec::with_capacity(96);
        data.extend_from_slice(&uint128_word(amount));
        data.extend_from_slice(&[0u8; 32]);
        data.extend_from_slice(&[0u8; 32]);

        let log = make_log(
            pool,
            vec![
                degenbot_decoders::v3_mint_burn_decoder::V3_BURN_TOPIC,
                owner.into_word(),
                int24_word(tick_lower),
                int24_word(tick_upper),
            ],
            data,
            1235,
            0,
        );
        let event = decode_v3_liquidity_log(&log).unwrap();
        assert_eq!(event.tick_lower, tick_lower);
        assert_eq!(event.tick_upper, tick_upper);
        assert_eq!(event.liquidity_delta, -I256::try_from(amount).unwrap(),);
        assert!(event.liquidity_delta.is_negative());
    }

    #[test]
    fn decode_v3_zero_amount_mint_returns_none() {
        // zero-amount Mint → skipped (the Python chunk loop's zero-amount filter)
        let pool = Address::from([0xaa; 20]);
        let owner = Address::ZERO;
        let mut data = vec![0u8; 128]; // all zero → amount = 0
        data[12..32].copy_from_slice(Address::from([0xbb; 20]).as_slice()); // sender (non-zero, irrelevant)
        let log = make_log(
            pool,
            vec![
                degenbot_decoders::v3_mint_burn_decoder::V3_MINT_TOPIC,
                owner.into_word(),
                int24_word(0),
                int24_word(60),
            ],
            data,
            1234,
            0,
        );
        assert!(decode_v3_liquidity_log(&log).is_none());
    }

    #[test]
    fn decode_v3_liquidity_log_missing_block_number_returns_none() {
        // block_number = None → can't apply (the (block, log_index) guard
        // stamp requires both). Skipped.
        let pool = Address::from([0xaa; 20]);
        let owner = Address::ZERO;
        let mut data = vec![0u8; 96];
        data[16..32].copy_from_slice(&1u128.to_be_bytes()); // amount = 1
        let inner = AlloyLog::new_unchecked(
            pool,
            vec![
                degenbot_decoders::v3_mint_burn_decoder::V3_BURN_TOPIC,
                owner.into_word(),
                B256::ZERO,
                B256::ZERO,
            ],
            Bytes::from(data),
        );
        let log = Log {
            inner,
            block_hash: None,
            block_number: None, // missing
            block_timestamp: None,
            transaction_hash: None,
            transaction_index: None,
            log_index: Some(0),
            removed: false,
        };
        assert!(decode_v3_liquidity_log(&log).is_none());
    }

    #[test]
    fn decode_v3_liquidity_log_wrong_topic_returns_none() {
        // A Swap topic must not be decoded as liquidity.
        let log = make_log(
            Address::ZERO,
            vec![
                degenbot_decoders::v3_swap_decoder::V3_SWAP_TOPIC,
                B256::ZERO,
                B256::ZERO,
            ],
            vec![0u8; 160],
            100,
            0,
        );
        assert!(decode_v3_liquidity_log(&log).is_none());
    }

    // ── decode_v4_liquidity_log ──────────────────────────────────────────

    #[test]
    fn decode_v4_modify_liquidity_yields_signed_delta() {
        let pool_manager = Address::from([0xfc; 20]);
        let pool_id = B256::repeat_byte(0x42);
        let sender = Address::from([0xdd; 20]);
        let tick_lower = -100;
        let tick_upper = 100;
        let delta = I256::try_from(500_000i64).unwrap();

        // ModifyLiquidity data = abi.encode(int24 tickLower, int24 tickUpper,
        // int256 liquidityDelta, bytes32 salt)
        let mut data = Vec::with_capacity(128);
        data.extend_from_slice(&int24_word(tick_lower).0);
        data.extend_from_slice(&int24_word(tick_upper).0);
        data.extend_from_slice(&delta.to_be_bytes::<32>());
        data.extend_from_slice(&[0u8; 32]); // salt

        let log = make_log(
            pool_manager,
            vec![
                degenbot_decoders::v4_modify_liquidity_decoder::V4_MODIFY_LIQUIDITY_TOPIC,
                pool_id,
                sender.into_word(),
            ],
            data,
            99,
            3,
        );
        let event = decode_v4_liquidity_log(&log).unwrap();
        assert_eq!(event.position.block(), 99);
        assert_eq!(event.position.log_index(), Some(3));
        assert_eq!(event.tick_lower, tick_lower);
        assert_eq!(event.tick_upper, tick_upper);
        assert_eq!(event.liquidity_delta, delta);
    }

    #[test]
    fn decode_v4_zero_delta_returns_none() {
        let pool_manager = Address::ZERO;
        let pool_id = B256::ZERO;
        let sender = Address::ZERO;
        let data = vec![0u8; 128]; // all zero → delta = 0
        let log = make_log(
            pool_manager,
            vec![
                degenbot_decoders::v4_modify_liquidity_decoder::V4_MODIFY_LIQUIDITY_TOPIC,
                pool_id,
                sender.into_word(),
            ],
            data,
            100,
            0,
        );
        assert!(decode_v4_liquidity_log(&log).is_none());
    }

    #[test]
    fn decode_v4_negative_delta_preserved() {
        // A removal (negative delta) must pass through signed.
        let pool_manager = Address::ZERO;
        let pool_id = B256::ZERO;
        let sender = Address::ZERO;
        let delta = -I256::try_from(123i64).unwrap();
        let mut data = vec![0u8; 128];
        data[0..32].copy_from_slice(&int24_word(-10).0);
        data[32..64].copy_from_slice(&int24_word(10).0);
        data[64..96].copy_from_slice(&delta.to_be_bytes::<32>());
        let log = make_log(
            pool_manager,
            vec![
                degenbot_decoders::v4_modify_liquidity_decoder::V4_MODIFY_LIQUIDITY_TOPIC,
                pool_id,
                sender.into_word(),
            ],
            data,
            200,
            1,
        );
        let event = decode_v4_liquidity_log(&log).unwrap();
        assert!(event.liquidity_delta.is_negative());
        assert_eq!(event.liquidity_delta, delta);
    }

    // ── batch decode: a mixed bag of logs ────────────────────────────────

    #[test]
    fn batch_decode_v3_liquidity_mixed_mint_burn_skip_zero() {
        let owner = Address::ZERO;
        let make_mint = |amount: u128, block: u64| {
            let mut data = vec![0u8; 128];
            // V3 Mint data: word0=sender, word1=uint128 amount (low 16 bytes).
            data[48..64].copy_from_slice(&amount.to_be_bytes());
            make_log(
                Address::from([0xaa; 20]),
                vec![
                    degenbot_decoders::v3_mint_burn_decoder::V3_MINT_TOPIC,
                    owner.into_word(),
                    int24_word(-60),
                    int24_word(60),
                ],
                data,
                block,
                0,
            )
        };
        let make_burn = |amount: u128, block: u64| {
            let mut data = vec![0u8; 96];
            data[16..32].copy_from_slice(&amount.to_be_bytes());
            make_log(
                Address::from([0xaa; 20]),
                vec![
                    degenbot_decoders::v3_mint_burn_decoder::V3_BURN_TOPIC,
                    owner.into_word(),
                    int24_word(-60),
                    int24_word(60),
                ],
                data,
                block,
                0,
            )
        };
        let logs = [
            make_mint(100, 1),
            make_burn(0, 2), // zero → skipped
            make_burn(50, 3),
            make_mint(0, 4), // zero → skipped
            make_mint(200, 5),
        ];
        let events: Vec<LiquidityDelta> = logs.iter().filter_map(decode_v3_liquidity_log).collect();
        assert_eq!(events.len(), 3);
        assert_eq!(events[0].liquidity_delta, I256::try_from(100).unwrap());
        assert_eq!(events[1].liquidity_delta, -I256::try_from(50).unwrap());
        assert_eq!(events[2].liquidity_delta, I256::try_from(200).unwrap());
        // Block ordering preserved (the apply guard requires in-order delivery).
        assert_eq!(events[0].position.block(), 1);
        assert_eq!(events[1].position.block(), 3);
        assert_eq!(events[2].position.block(), 5);
    }

    // ── u256 sanity (silence unused-import in case the build trims it) ───
    #[test]
    fn u256_compile_check() {
        let _ = U256::ZERO;
    }

    #[test]
    fn v4_grouping_preserves_manager_pool_identity_and_log_order() {
        let manager_a = Address::from([0xaa; 20]);
        let manager_b = Address::from([0xbb; 20]);
        let pool_a = B256::repeat_byte(0x11);
        let pool_b = B256::repeat_byte(0x22);
        let make = |manager: Address, pool: B256, block: u64, log_index: u64, delta: i64| {
            let mut data = vec![0u8; 128];
            data[0..32].copy_from_slice(&int24_word(-10).0);
            data[32..64].copy_from_slice(&int24_word(10).0);
            data[64..96].copy_from_slice(
                &I256::try_from(i128::from(delta))
                    .unwrap()
                    .to_be_bytes::<32>(),
            );
            make_log(
                manager,
                vec![
                    degenbot_decoders::v4_modify_liquidity_decoder::V4_MODIFY_LIQUIDITY_TOPIC,
                    pool,
                    Address::ZERO.into_word(),
                ],
                data,
                block,
                log_index,
            )
        };

        let logs = vec![
            make(manager_a, pool_a, 12, 4, -20),
            make(manager_b, pool_a, 11, 9, 30),
            make(manager_a, pool_b, 10, 7, 40),
            make(manager_a, pool_a, 11, 2, 10),
        ];
        let grouped = group_v4_liquidity_logs(&logs);

        let a_events = &grouped[&(manager_a, pool_a)];
        assert_eq!(
            a_events
                .iter()
                .map(|event| (
                    event.position.block(),
                    event.position.log_index(),
                    event.liquidity_delta
                ))
                .collect::<Vec<_>>(),
            vec![
                (11, Some(2), I256::try_from(10_i64).unwrap()),
                (12, Some(4), -I256::try_from(20_i64).unwrap()),
            ]
        );
        assert_eq!(grouped[&(manager_b, pool_a)].len(), 1);
        assert_eq!(grouped[&(manager_a, pool_b)].len(), 1);
        assert_eq!(grouped.len(), 3, "manager and PoolId jointly isolate pools");
    }

    // ── pool-address-preserving decode ────────────────────────

    #[test]
    fn decode_v3_liquidity_log_with_pool_preserves_emitter() {
        let pool = Address::from([0xaa; 20]);
        let owner = Address::from([0xcc; 20]);
        let tick_lower = -60;
        let tick_upper = 60;
        let amount = 1_000_000u128;

        let mut data = Vec::with_capacity(128);
        let mut sender_word = [0u8; 32];
        sender_word[12..32].copy_from_slice(Address::from([0xbb; 20]).as_slice());
        data.extend_from_slice(&sender_word);
        data.extend_from_slice(&uint128_word(amount));
        data.extend_from_slice(&[0u8; 32]);
        data.extend_from_slice(&[0u8; 32]);

        let log = make_log(
            pool,
            vec![
                degenbot_decoders::v3_mint_burn_decoder::V3_MINT_TOPIC,
                owner.into_word(),
                int24_word(tick_lower),
                int24_word(tick_upper),
            ],
            data,
            1234,
            7,
        );
        let (addr, event) = decode_v3_liquidity_log_with_pool(&log).unwrap();
        assert_eq!(addr, pool, "pool address preserved (the emitter)");
        assert_eq!(event.position.block(), 1234);
        assert_eq!(event.tick_lower, tick_lower);
        assert_eq!(event.tick_upper, tick_upper);
        assert!(event.liquidity_delta.is_positive());
    }

    #[test]
    fn decode_v3_liquidity_log_with_pool_burn_is_negative_and_addressed() {
        let pool = Address::from([0xee; 20]);
        let owner = Address::from([0xcc; 20]);
        let amount = 42_000u128;

        let mut data = Vec::with_capacity(96);
        data.extend_from_slice(&uint128_word(amount));
        data.extend_from_slice(&[0u8; 32]);
        data.extend_from_slice(&[0u8; 32]);

        let log = make_log(
            pool,
            vec![
                degenbot_decoders::v3_mint_burn_decoder::V3_BURN_TOPIC,
                owner.into_word(),
                int24_word(-10),
                int24_word(10),
            ],
            data,
            99,
            3,
        );
        let (addr, event) = decode_v3_liquidity_log_with_pool(&log).unwrap();
        assert_eq!(addr, pool, "burn preserves its emitter too");
        assert!(event.liquidity_delta.is_negative());
    }

    #[test]
    fn decode_v4_liquidity_log_with_pool_preserves_pool_hash_hex() {
        let pool_manager = Address::from([0xfc; 20]);
        let pool_id = B256::repeat_byte(0x42);
        let sender = Address::from([0xdd; 20]);
        let tick_lower = -100;
        let tick_upper = 100;
        let delta = I256::try_from(500_000i64).unwrap();

        let mut data = Vec::with_capacity(128);
        data.extend_from_slice(&int24_word(tick_lower).0);
        data.extend_from_slice(&int24_word(tick_upper).0);
        data.extend_from_slice(&delta.to_be_bytes::<32>());
        data.extend_from_slice(&[0u8; 32]); // salt

        let log = make_log(
            pool_manager,
            vec![
                degenbot_decoders::v4_modify_liquidity_decoder::V4_MODIFY_LIQUIDITY_TOPIC,
                pool_id,
                sender.into_word(),
            ],
            data,
            99,
            3,
        );
        let (pool_hash, event) = decode_v4_liquidity_log_with_pool(&log).unwrap();
        // `pool_hash` must be the 0x-prefixed hex of the bytes32 pool_id.
        assert_eq!(pool_hash, pool_id.to_string());
        assert_eq!(event.tick_lower, tick_lower);
        assert_eq!(event.tick_upper, tick_upper);
        assert_eq!(event.liquidity_delta, delta);
    }

    #[test]
    fn decode_with_pool_skips_zero_amount_v3_and_zero_delta_v4() {
        // V3 zero-amount mint → None.
        let empty_mint = make_log(
            Address::from([0xaa; 20]),
            vec![
                degenbot_decoders::v3_mint_burn_decoder::V3_MINT_TOPIC,
                Address::ZERO.into_word(),
                int24_word(0),
                int24_word(60),
            ],
            vec![0u8; 128],
            1,
            0,
        );
        assert!(decode_v3_liquidity_log_with_pool(&empty_mint).is_none());

        // V4 zero-delta → None.
        let empty_v4 = make_log(
            Address::ZERO,
            vec![
                degenbot_decoders::v4_modify_liquidity_decoder::V4_MODIFY_LIQUIDITY_TOPIC,
                B256::ZERO,
                Address::ZERO.into_word(),
            ],
            vec![0u8; 128],
            2,
            0,
        );
        assert!(decode_v4_liquidity_log_with_pool(&empty_v4).is_none());
    }
}

#[cfg(test)]
mod taxonomy_tests {
    //! ADR-059 D1: the decode family is a projection of the pool taxonomy.
    //! Every structure x variant is pinned, including the balance-vector legs
    //! this station does not decode.
    use super::PoolFamily;
    use degenbot_pools::{
        BalanceVectorVariant, ConcentratedLiquidityVariant, Identity, ReservePairVariant,
    };

    fn reserve_pair(variant: ReservePairVariant) -> Identity {
        Identity::ReservePair { variant, dex: None }
    }

    fn concentrated_liquidity(variant: ConcentratedLiquidityVariant) -> Identity {
        Identity::ConcentratedLiquidity { variant, dex: None }
    }

    fn balance_vector(variant: BalanceVectorVariant) -> Identity {
        Identity::BalanceVector { variant, dex: None }
    }

    #[test]
    fn identity_projection_admits_only_the_decoded_families() {
        assert_eq!(
            PoolFamily::from_identity(&reserve_pair(ReservePairVariant::UniswapV2)),
            Some(PoolFamily::V2),
        );
        assert_eq!(
            PoolFamily::from_identity(&reserve_pair(ReservePairVariant::AerodromeV2 {
                stable: true
            })),
            Some(PoolFamily::AerodromeV2),
        );
        assert_eq!(
            PoolFamily::from_identity(&reserve_pair(ReservePairVariant::AerodromeV2 {
                stable: false
            })),
            Some(PoolFamily::AerodromeV2),
        );
        assert_eq!(
            PoolFamily::from_identity(&concentrated_liquidity(
                ConcentratedLiquidityVariant::UniswapV3
            )),
            Some(PoolFamily::V3),
        );
        assert_eq!(
            PoolFamily::from_identity(&concentrated_liquidity(
                ConcentratedLiquidityVariant::UniswapV4
            )),
            Some(PoolFamily::V4),
        );
        assert_eq!(
            PoolFamily::from_identity(&balance_vector(BalanceVectorVariant::Curve)),
            None,
        );
        assert_eq!(
            PoolFamily::from_identity(&balance_vector(BalanceVectorVariant::BalancerWeighted)),
            None,
        );
        assert_eq!(
            PoolFamily::from_identity(&balance_vector(BalanceVectorVariant::BalancerStable)),
            None,
        );
    }
}
