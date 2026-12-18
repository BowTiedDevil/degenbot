//! Per-state-subject log dispatch (ADR-006 D4).
//!
//! `LogDispatcher` owns a decoder registry. `Bot` drives `dispatch(log)`:
//! decode the log, apply the decoded event to `BotState` under a **write**
//! guard, **release the guard**, then record the touched key into the epoch's
//! `EpochDelta` ledger (the sole dirty-tracking mechanism).

#![expect(clippy::doc_markdown)]

use degenbot_core::diag;
use std::sync::Arc;

use alloy::rpc::types::Log;

use crate::concentrated_liquidity_route::ApplyOutcome;
use crate::pool_lookup::PoolLookup;
use crate::state_lock::StateLock;
use crate::BotState;
#[cfg(test)]
use degenbot_core::fee::fee_ratio;
use degenbot_decoders::v2_sync_decoder::decode_sync_log;
use degenbot_decoders::v3_mint_burn_decoder::{decode_v3_burn_log, decode_v3_mint_log};
use degenbot_decoders::v3_pancakeswap_swap_decoder::decode_v3_pancakeswap_swap_log;
use degenbot_decoders::v3_swap_decoder::decode_v3_swap_log;
use degenbot_decoders::v4_modify_liquidity_decoder::decode_v4_modify_liquidity_log;
use degenbot_decoders::v4_swap_decoder::decode_v4_swap_log;
use degenbot_pools::BufferedPoolEvent;

/// Whether `topic0` is one of the seven degenbot pool-event signatures we
/// dispatch on (`crate::RELEVANT_TOPICS`). A log carrying
/// a KNOWN signature that nonetheless fails every decoder is malformed event
/// data — a silent-drop class `dispatch` asserts on loudly rather than silently
/// skipping (the WS-decoder-drop failure mode).
pub(crate) fn is_known_pool_topic(topic0: Option<&alloy::primitives::B256>) -> bool {
    matches!(topic0, Some(t) if crate::RELEVANT_TOPICS.contains(t))
}

/// A decoded pool-state event ready to apply to `BotState`.
///
/// One variant per pool family — the decoder selects the family; the apply
/// method matches on it. Future families (Curve/Aave) add variants + decoders
/// without `Bot` knowledge.
#[derive(Clone, Debug)]
pub enum DecodedPoolEvent {
    /// V2 `Sync` — `(address, reserve0, reserve1)`.
    V2Sync {
        pool_address: alloy::primitives::Address,
        reserve0: alloy::primitives::aliases::U112,
        reserve1: alloy::primitives::aliases::U112,
        block_number: u64,
    },
    /// V3 `Swap` — `(address, sqrt_price_x96, liquidity, tick)`.
    V3Swap {
        pool_address: alloy::primitives::Address,
        sqrt_price_x96: alloy::primitives::U256,
        liquidity: alloy::primitives::U256,
        tick: i32,
        block_number: u64,
    },
    /// V3 `Mint`/`Burn` — `(address, tick_lower, tick_upper, liquidity_delta)`.
    V3Liquidity {
        pool_address: alloy::primitives::Address,
        tick_lower: i32,
        tick_upper: i32,
        liquidity_delta: i128,
        block_number: u64,
    },
    /// V4 `Swap` — `(pool_manager, pool_id, sqrt_price_x96, liquidity, tick)`.
    V4Swap {
        pool_manager: alloy::primitives::Address,
        pool_id: degenbot_decoders::v4_swap_decoder::V4PoolId,
        sqrt_price_x96: alloy::primitives::U256,
        liquidity: alloy::primitives::U256,
        tick: i32,
        block_number: u64,
    },
    /// V4 `ModifyLiquidity` — `(pool_manager, pool_id, tick_lower, tick_upper, delta)`.
    ///
    /// The delta arrives already narrowed to the `int128` bound both contracts
    /// enforce (`toInt128()` reverts outside it), so a log outside the bound
    /// never becomes an event (ADR-082 D3).
    V4Liquidity {
        pool_manager: alloy::primitives::Address,
        pool_id: degenbot_decoders::v4_swap_decoder::V4PoolId,
        tick_lower: i32,
        tick_upper: i32,
        liquidity_delta: i128,
        block_number: u64,
    },
}

impl DecodedPoolEvent {
    /// The hop family this event belongs to — the `pool_to_paths` reverse
    /// index's hop half. The decoder selects the family, so LOG APPLICATION
    /// knows it directly: the retired `EngineSubscriber` classification
    /// (BotState bucket lookups per notify) is subsumed by this method
    #[must_use]
    pub fn hop_type(&self) -> degenbot_pools::solve::HopType {
        match self {
            Self::V2Sync { .. } => degenbot_pools::solve::HopType::V2,
            Self::V3Swap { .. } | Self::V3Liquidity { .. } => degenbot_pools::solve::HopType::V3,
            Self::V4Swap { .. } | Self::V4Liquidity { .. } => degenbot_pools::solve::HopType::V4,
        }
    }

    /// The block number carried by this event's source log.
    #[must_use]
    pub fn block_number(&self) -> u64 {
        match self {
            Self::V2Sync { block_number, .. }
            | Self::V3Swap { block_number, .. }
            | Self::V3Liquidity { block_number, .. }
            | Self::V4Swap { block_number, .. }
            | Self::V4Liquidity { block_number, .. } => *block_number,
        }
    }

    /// Resolve the `pool_id` this event targets WITHOUT applying it forward.
    /// `ReorgCoordinator` uses this to identify which pool a `removed: true`
    /// log is about (the removed event's content is unused — only its block
    /// + pool identity matter; the journal's stored "before" values are truth).
    #[must_use]
    pub fn resolve_pool_id(&self, bot_state: &BotState) -> Option<u64> {
        match self {
            Self::V2Sync { pool_address, .. }
            | Self::V3Swap { pool_address, .. }
            | Self::V3Liquidity { pool_address, .. } => bot_state.pool_id_by_address(pool_address),
            Self::V4Swap {
                pool_manager,
                pool_id,
                ..
            }
            | Self::V4Liquidity {
                pool_manager,
                pool_id,
                ..
            } => bot_state.pool_id_by_key(*pool_manager, pool_id),
        }
    }

    /// Displayable pool identity WITHOUT resolving against BotState -
    /// used by the APPLY MISS trace so a failed lookup still names WHICH pool
    /// was missed (the whole point of that trace). V4 renders the
    /// `(pool_manager, pool_id)` key; V2/V3 render the pool address.
    #[must_use]
    pub fn display_identity(&self) -> String {
        match self {
            Self::V2Sync { pool_address, .. }
            | Self::V3Swap { pool_address, .. }
            | Self::V3Liquidity { pool_address, .. } => format!("{pool_address:x}"),
            Self::V4Swap {
                pool_manager,
                pool_id,
                ..
            }
            | Self::V4Liquidity {
                pool_manager,
                pool_id,
                ..
            } => {
                let id_hex = alloy::hex::encode_prefixed(pool_id);
                format!("{pool_manager:x}/{id_hex}")
            }
        }
    }

    /// Apply this event to `bot_state`, returning the affected `pool_id` (or
    /// `None` if the pool isn't registered / the event is a no-op).
    fn apply(self, bot_state: &mut BotState) -> ApplyOutcome {
        // Family-cost telemetry: per-family apply wall time, surfaced on the
        // block-end event.
        let family = match self {
            Self::V2Sync { .. } => crate::apply_telemetry::ApplyFamily::V2Sync,
            Self::V3Swap { .. } => crate::apply_telemetry::ApplyFamily::V3Swap,
            Self::V3Liquidity { .. } => crate::apply_telemetry::ApplyFamily::V3Liquidity,
            Self::V4Swap { .. } => crate::apply_telemetry::ApplyFamily::V4Swap,
            Self::V4Liquidity { .. } => crate::apply_telemetry::ApplyFamily::V4Liquidity,
        };
        let at0 = std::time::Instant::now();
        let out = self.apply_at(bot_state, crate::concentrated_liquidity_route::Phase::Live);
        crate::apply_telemetry::record(
            family,
            u64::try_from(at0.elapsed().as_nanos()).unwrap_or(u64::MAX),
        );
        out
    }

    /// Route one decoded event to `bot_state` at the given pipeline `phase`.
    /// The phase is part of the routing-table question (Live vs Backfill), so
    /// the forward path and the backfill chunk loop share these arms.
    ///
    /// The four concentrated-liquidity arms go through [`BotState::route_event`]
    /// — the one door that owns the key-vs-family agreement check — exactly as
    /// every other caller does. Each arm builds the payload variant its own key
    /// shape names (an address key with a `V3` event, a `V4` key with a `V4`
    /// event), so the door's `PoolRefusal::FamilyMismatch` arm is unrepresentable
    /// here rather than merely unexpected; the `expect` after the match marks
    /// that, it does not widen the contract.
    #[expect(
        clippy::expect_used,
        reason = "each arm builds the payload variant its own key shape names, so the door cannot refuse it"
    )]
    fn apply_at(
        self,
        bot_state: &mut BotState,
        phase: crate::concentrated_liquidity_route::Phase,
    ) -> ApplyOutcome {
        // The key shape and the payload variant both come from the decoder's
        // own family choice - a V3 event is addressed by its pool address, a V4
        // event by `(pool_manager, pool_id)` - so the pair handed to the door
        // cannot disagree with itself.
        let (key, event) = match self {
            // V2 has no `PoolLookup` and no routing-table verdict (scalar state
            // arrives by table read, not by buffered event), so the sync keeps
            // its own scalar door.
            Self::V2Sync {
                pool_address,
                reserve0,
                reserve1,
                block_number,
            } => {
                return match bot_state.apply_sync_by_address(
                    pool_address,
                    reserve0,
                    reserve1,
                    block_number,
                ) {
                    Some(pool_id) => ApplyOutcome::Applied(pool_id),
                    None => ApplyOutcome::NoOp(
                        crate::concentrated_liquidity_route::NoOpReason::ScalarReseedAtRegistration,
                    ),
                };
            }
            Self::V3Swap {
                pool_address,
                sqrt_price_x96,
                liquidity,
                tick,
                block_number,
            } => (
                PoolLookup::from_address(pool_address),
                BufferedPoolEvent::V3(crate::BufferedV3PoolEvent::Swap(
                    degenbot_pools::BufferedV3SwapEvent {
                        sqrt_price_x96,
                        liquidity: liquidity.to::<u128>(),
                        tick,
                        block_number,
                    },
                )),
            ),
            Self::V3Liquidity {
                pool_address,
                tick_lower,
                tick_upper,
                liquidity_delta,
                block_number,
            } => (
                PoolLookup::from_address(pool_address),
                BufferedPoolEvent::V3(crate::BufferedV3PoolEvent::Liquidity(
                    degenbot_pools::BufferedV3LiquidityUpdate {
                        tick_lower,
                        tick_upper,
                        liquidity_delta,
                        block_number,
                    },
                )),
            ),
            Self::V4Swap {
                pool_manager,
                pool_id,
                sqrt_price_x96,
                liquidity,
                tick,
                block_number,
            } => (
                PoolLookup::V4 {
                    pool_manager,
                    pool_id,
                },
                BufferedPoolEvent::V4(crate::BufferedV4PoolEvent::Swap(
                    degenbot_pools::BufferedV4SwapEvent {
                        sqrt_price_x96,
                        liquidity: liquidity.to::<u128>(),
                        tick,
                        block_number,
                    },
                )),
            ),
            Self::V4Liquidity {
                pool_manager,
                pool_id,
                tick_lower,
                tick_upper,
                liquidity_delta,
                block_number,
            } => (
                PoolLookup::V4 {
                    pool_manager,
                    pool_id,
                },
                BufferedPoolEvent::V4(crate::BufferedV4PoolEvent::Liquidity(
                    degenbot_pools::BufferedV4LiquidityUpdate {
                        tick_lower,
                        tick_upper,
                        liquidity_delta,
                        block_number,
                    },
                )),
            ),
        };
        bot_state
            .route_event(phase, key, event, &[])
            .expect("apply_at builds a matching-family event for its key")
    }

    /// Backfill-phase apply: the backfill chunk loop's ONE apply entry —
    /// the `Backfilled` phase invariant is "state advanced, no solve cycle, no
    /// batches emitted", so no telemetry prelude and no `EpochDelta` record.
    /// Returns `None` for a V2 Sync: backfill is concentrated-liquidity-only (scalar state
    /// arrives via the snapshot; the historical inline chain never routed V2
    /// backfill logs).
    pub fn apply_backfill(self, bot_state: &mut BotState) -> Option<ApplyOutcome> {
        if matches!(self, Self::V2Sync { .. }) {
            return None;
        }
        Some(self.apply_at(
            bot_state,
            crate::concentrated_liquidity_route::Phase::Backfill,
        ))
    }
}

/// A decoder that recognizes one family of pool-state logs (ADR-006 D4).
///
/// The strategy-extension seam: a future Curve/Aave decoder registers here
/// without `Bot` knowing its event shapes.
/// A recognized log whose payload violates its wire bound (e.g. an amount
/// outside int128): refused by NAME, never collapsed into the generic
/// "no decoder recognized this log" miss.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodeRefusal {
    /// The decoder that recognized the log and refused its payload.
    pub decoder: &'static str,
    /// Why the payload was refused.
    pub reason: String,
}

pub trait LogDecoder: Send + Sync {
    /// Decode `log` into a [`DecodedPoolEvent`], `Ok(None)` if unrecognized,
    /// or `Err(DecodeRefusal)` when this decoder recognizes the log but its
    /// payload violates a wire bound.
    ///
    /// `default_block` stamps the event's block number when the log carries
    /// none: 0 on the forward path, the log's own validated block number on the
    /// backfill path.
    #[expect(clippy::missing_errors_doc)]
    fn try_decode(
        &self,
        log: &Log,
        default_block: u64,
    ) -> Result<Option<DecodedPoolEvent>, DecodeRefusal>;
}

struct V2SyncDecoder;
impl LogDecoder for V2SyncDecoder {
    fn try_decode(
        &self,
        log: &Log,
        default_block: u64,
    ) -> Result<Option<DecodedPoolEvent>, DecodeRefusal> {
        Ok(decode_sync_log(log).map(|ev| DecodedPoolEvent::V2Sync {
            pool_address: ev.pool_address,
            reserve0: ev.reserve0,
            reserve1: ev.reserve1,
            block_number: log.block_number.unwrap_or(default_block),
        }))
    }
}

struct V3SwapDecoder;
impl LogDecoder for V3SwapDecoder {
    fn try_decode(
        &self,
        log: &Log,
        default_block: u64,
    ) -> Result<Option<DecodedPoolEvent>, DecodeRefusal> {
        Ok(decode_v3_swap_log(log).map(|ev| DecodedPoolEvent::V3Swap {
            pool_address: ev.pool_address,
            sqrt_price_x96: ev.sqrt_price_x96,
            liquidity: alloy::primitives::U256::from(ev.liquidity.to::<u128>()),
            tick: ev.tick,
            block_number: log.block_number.unwrap_or(default_block),
        }))
    }
}

struct V3PancakeSwapDecoder;
impl LogDecoder for V3PancakeSwapDecoder {
    fn try_decode(
        &self,
        log: &Log,
        default_block: u64,
    ) -> Result<Option<DecodedPoolEvent>, DecodeRefusal> {
        Ok(
            decode_v3_pancakeswap_swap_log(log).map(|ev| DecodedPoolEvent::V3Swap {
                pool_address: ev.pool_address,
                sqrt_price_x96: ev.sqrt_price_x96,
                liquidity: alloy::primitives::U256::from(ev.liquidity.to::<u128>()),
                tick: ev.tick,
                block_number: log.block_number.unwrap_or(default_block),
            }),
        )
    }
}

struct V3MintBurnDecoder;
impl LogDecoder for V3MintBurnDecoder {
    fn try_decode(
        &self,
        log: &Log,
        default_block: u64,
    ) -> Result<Option<DecodedPoolEvent>, DecodeRefusal> {
        if let Some(mint) = decode_v3_mint_log(log) {
            let liquidity_delta = i128::try_from(mint.amount).map_err(|_| DecodeRefusal {
                decoder: "V3Mint",
                reason: format!("mint amount {} exceeds int128", mint.amount),
            })?;
            return Ok(Some(DecodedPoolEvent::V3Liquidity {
                pool_address: mint.pool_address,
                tick_lower: mint.tick_lower,
                tick_upper: mint.tick_upper,
                liquidity_delta,
                block_number: log.block_number.unwrap_or(default_block),
            }));
        }
        if let Some(burn) = decode_v3_burn_log(log) {
            let liquidity_delta = i128::try_from(burn.amount).map_err(|_| DecodeRefusal {
                decoder: "V3Burn",
                reason: format!("burn amount {} exceeds int128", burn.amount),
            })?;
            return Ok(Some(DecodedPoolEvent::V3Liquidity {
                pool_address: burn.pool_address,
                tick_lower: burn.tick_lower,
                tick_upper: burn.tick_upper,
                // Burn removes liquidity → negative delta.
                liquidity_delta: -liquidity_delta,
                block_number: log.block_number.unwrap_or(default_block),
            }));
        }
        Ok(None)
    }
}

struct V4SwapDecoder;
impl LogDecoder for V4SwapDecoder {
    fn try_decode(
        &self,
        log: &Log,
        default_block: u64,
    ) -> Result<Option<DecodedPoolEvent>, DecodeRefusal> {
        Ok(decode_v4_swap_log(log).map(|ev| DecodedPoolEvent::V4Swap {
            pool_manager: log.address(),
            pool_id: ev.pool_id,
            sqrt_price_x96: ev.sqrt_price_x96,
            liquidity: alloy::primitives::U256::from(ev.liquidity.to::<u128>()),
            tick: ev.tick,
            block_number: log.block_number.unwrap_or(default_block),
        }))
    }
}

struct V4ModifyLiquidityDecoder;
impl LogDecoder for V4ModifyLiquidityDecoder {
    fn try_decode(
        &self,
        log: &Log,
        default_block: u64,
    ) -> Result<Option<DecodedPoolEvent>, DecodeRefusal> {
        let Some(ev) = decode_v4_modify_liquidity_log(log) else {
            return Ok(None);
        };
        // `toInt128()` reverts outside this bound on-chain, so an out-of-bound
        // delta is a forged log or a patched emitter — refused by name, never
        // clamped and never folded into a generic decode miss.
        let liquidity_delta = i128::try_from(ev.liquidity_delta).map_err(|_| DecodeRefusal {
            decoder: "V4ModifyLiquidity",
            reason: format!("liquidity_delta {} exceeds int128", ev.liquidity_delta),
        })?;
        Ok(Some(DecodedPoolEvent::V4Liquidity {
            pool_manager: log.address(),
            pool_id: ev.pool_id,
            tick_lower: ev.tick_lower,
            tick_upper: ev.tick_upper,
            liquidity_delta,
            block_number: log.block_number.unwrap_or(default_block),
        }))
    }
}

/// The per-`Bot` event bus: the decoder registry.
///
/// `Bot` owns one and mediates the registry (cleaner than per-`PoolEntry`
/// callback vecs in Rust). `dispatch` is the single entry point the pump
/// calls per WS log.
///
/// Decoders are frozen after construction (read-only `&self` access); `Bot`
/// is shared across threads.
pub struct LogDispatcher {
    decoders: Vec<Box<dyn LogDecoder>>,
    /// strict decode-miss hard-fault gate. Historically the
    /// presence-gated `DEGENBOT_WS_COMPLETENESS` env var; now the typed
    /// `pump.ws_completeness` schema default AND'ed with the owning pump's
    /// per-pump opt-out (tests set the field OFF deterministically, keeping
    /// the synthetic-fixture streams decode-miss-neutral).
    strict_decode_fault: std::sync::atomic::AtomicBool,
    /// per-epoch log tally — the dispatcher outcomes sampled and
    /// reset by the pump at each header epilogue and projected to the
    /// `degenbot.epoch.logs_*` funnel gauges. Single-writer: the pump task.
    tally: EpochLogTally,
}

/// The per-epoch leg of the log funnel: seen (WS-delivered, pre-topic-filter),
/// received, decoded, undecoded, apply_missed, and applied. The pump samples
/// and resets this at each accepted header, so a snapshot covers exactly the
/// epoch that just closed.
#[derive(Debug, Default)]
pub struct EpochLogTally {
    seen: std::sync::atomic::AtomicU64,
    received: std::sync::atomic::AtomicU64,
    decoded: std::sync::atomic::AtomicU64,
    undecoded: std::sync::atomic::AtomicU64,
    apply_missed: std::sync::atomic::AtomicU64,
    applied: std::sync::atomic::AtomicU64,
}

/// One epoch's ledger snapshot (see [`EpochLogTally`]).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct EpochLogCounts {
    pub seen: u64,
    pub received: u64,
    pub decoded: u64,
    pub undecoded: u64,
    pub apply_missed: u64,
    pub applied: u64,
}

impl EpochLogTally {
    fn inc(field: &std::sync::atomic::AtomicU64) {
        field.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// Swap the ledger out (one-shot reset) — the pump's header epilogue.
    #[must_use]
    fn snapshot_and_reset(&self) -> EpochLogCounts {
        use std::sync::atomic::Ordering::Relaxed;
        EpochLogCounts {
            seen: self.seen.swap(0, Relaxed),
            received: self.received.swap(0, Relaxed),
            decoded: self.decoded.swap(0, Relaxed),
            undecoded: self.undecoded.swap(0, Relaxed),
            apply_missed: self.apply_missed.swap(0, Relaxed),
            applied: self.applied.swap(0, Relaxed),
        }
    }
}

impl LogDispatcher {
    /// Construct an empty dispatcher.
    #[must_use]
    pub fn new() -> Self {
        Self {
            decoders: Vec::new(),
            strict_decode_fault: std::sync::atomic::AtomicBool::new(
                crate::stance::config().pump.ws_completeness,
            ),
            tally: EpochLogTally::default(),
        }
    }

    /// the pump's header epilogue — sample and reset the per-epoch
    /// log ledger for projection onto the `degenbot.epoch.logs_*` gauges.
    #[must_use]
    pub fn snapshot_epoch_logs_and_reset(&self) -> EpochLogCounts {
        self.tally.snapshot_and_reset()
    }

    /// one WS-delivered log event (pre topic-filter). The pump calls
    /// this in the `WsEvent::Pool` arm next to `count_ws_log_seen` — the
    /// dispatcher never sees the logs the pre-filter drops, so `seen` must
    /// be tallied here for the funnel composition to close.
    pub fn inc_seen(&self) {
        EpochLogTally::inc(&self.tally.seen);
    }

    /// Per-pump opt-out for the strict decode-miss fault (the test pumps
    /// disable the completeness machinery deterministically; production
    /// keeps the schema default ON).
    pub fn set_strict_decode_fault(&self, on: bool) {
        self.strict_decode_fault
            .store(on, std::sync::atomic::Ordering::Relaxed);
    }

    /// Construct a dispatcher pre-loaded with the 6 Uniswap (V2/V3/V4)
    /// decoders. This is the constructor `Bot` uses; strategy decoders add
    /// themselves afterwards via [`register_decoder`](Self::register_decoder).
    #[must_use]
    pub fn with_uniswap_decoders() -> Self {
        let mut d = Self::new();
        d.register_decoder(Box::new(V2SyncDecoder));
        d.register_decoder(Box::new(V3SwapDecoder));
        d.register_decoder(Box::new(V3PancakeSwapDecoder));
        d.register_decoder(Box::new(V3MintBurnDecoder));
        d.register_decoder(Box::new(V4SwapDecoder));
        d.register_decoder(Box::new(V4ModifyLiquidityDecoder));
        d
    }

    /// The size of the frozen decoder registration table. The route
    /// registry's per-kind mirror is pinned against this count.
    #[must_use]
    pub fn decoder_count(&self) -> usize {
        self.decoders.len()
    }

    /// Register a decoder. Decoders are tried in registration order.
    pub fn register_decoder(&mut self, decoder: Box<dyn LogDecoder>) {
        self.decoders.push(decoder);
    }

    /// Decode `log`, apply it to `state`, release the write guard, then record
    /// the touched pool into the epoch `EpochDelta`. No-op if no decoder
    /// recognizes the log or the pool isn't registered.
    ///
    /// # Panics
    ///
    /// Panics when the strict decode-fault gate is enabled (the typed
    /// `pump.ws_completeness` schema default AND'ed with the per-pump
    /// `set_strict_decode_fault` opt-out) and a log carrying a KNOWN
    /// pool-event topic0 fails every decoder — malformed event data that must
    /// fail loudly rather than be silently dropped.
    #[tracing::instrument(name = "degenbot.log.dispatch", skip(self, log, state, delta), fields(block = %log.block_number.unwrap_or_default()))]
    #[expect(
        clippy::too_many_lines,
        reason = "the one dispatch funnel: decode, tally, route under the write guard, and record the ledger"
    )]
    pub fn dispatch(
        &self,
        log: &Log,
        state: &Arc<StateLock<BotState>>,
        delta: Option<&crate::EpochDelta>,
    ) {
        // Phase-labeled `measure_block!` for the rolling-start dirty-path
        // diagnostic: distinguishes "decode miss" (no decoder recognized the
        // log) from "apply miss" (pool not registered in BotState → no-op).
        // Each appears as its own row in the hotpath functions-timing table
        // with a per-phase call count — zero-cost no-ops when the `hotpath`
        // feature is off. See `src/profiling.rs`.
        EpochLogTally::inc(&self.tally.received);
        if let Some(p) = crate::telemetry_port::pipeline() {
            p.count_log_received();
        }
        // Telemetry: raw-event arrival (field exprs evaluate lazily — zero
        // cost unless RUST_LOG enables debug for this target). Attaches to the
        // per-log dispatch span, which parents under `degenbot.epoch` (the
        // per-epoch root).
        diag!(domain = ingest, block = log.block_number,
            address = format!("{:#x}", log.address()),
            topic0 = format!("{:#x}", log.topics().first().copied().unwrap_or_default()),
            tx = ?log.transaction_hash,
            "log received"
        );
        let decode_start = std::time::Instant::now();
        let decode_outcome =
            hotpath::measure_block!("dispatch.decode", self.decode_log_with_block(log, 0));
        if let Some(p) = crate::telemetry_port::pipeline() {
            p.observe_log_decode(decode_start.elapsed().as_secs_f64());
        }
        let refusal = match decode_outcome {
            Ok(Some(event)) => {
                EpochLogTally::inc(&self.tally.decoded);
                if let Some(p) = crate::telemetry_port::pipeline() {
                    p.count_log_decoded();
                }
                Some(event)
            }
            Err(refusal) => {
                EpochLogTally::inc(&self.tally.undecoded);
                if let Some(p) = crate::telemetry_port::pipeline() {
                    p.count_log_undecoded();
                }
                tracing::error!(
                    decoder = refusal.decoder,
                    reason = %refusal.reason,
                    block = log.block_number,
                    "DECODE REFUSAL — recognized log violated its wire bound"
                );
                None
            }
            Ok(None) => {
                EpochLogTally::inc(&self.tally.undecoded);
                if let Some(p) = crate::telemetry_port::pipeline() {
                    p.count_log_undecoded();
                }
                None
            }
        };
        let decoded = refusal;
        let Some(decoded) = decoded else {
            // [trace-dispatch] (the dispatch trace): a relevant-topic log that
            // NO decoder recognized. Distinct from "apply miss". Zero-cost unless
            // the env is set. (The WS_COMPLETENESS assert below only fires in strict
            // loud mode; this surfaces the same miss in dry runs.)
            // Telemetry: always-on DEBUG (was always-on
            // WARN — a decode miss on a pre-filtered relevant-topic log is
            // abnormal enough to keep visible whenever debug is enabled, and
            // the strict-mode assert below remains the loud gate).
            diag!(
                domain = ingest,
                block = log.block_number,
                topic0 = format!("{:#x}", log.topics().first().copied().unwrap_or_default()),
                address = format!("{:#x}", log.address()),
                "DECODE MISS — relevant-topic log matched no decoder"
            );
            // LOUD failure: a log carrying a KNOWN degenbot event signature
            // (topic0 in RELEVANT_TOPICS) failed every decoder. The gate is the
            // typed `pump.ws_completeness` schema default AND'ed with the
            // per-pump opt-out (`set_strict_decode_fault`); synthetic fixtures
            // that use a relevant-topic tombstone set the opt-out OFF.
            assert!(
                !self
                    .strict_decode_fault
                    .load(std::sync::atomic::Ordering::Relaxed)
                    || !is_known_pool_topic(log.topics().first()),
                "dispatch: relevant-topic log failed to decode (malformed event?): \
                 block={block:?} tx={tx:?} log_index={idx:?} topic0={t0:x?} address={addr}",
                block = log.block_number,
                tx = log.transaction_hash,
                idx = log.log_index,
                t0 = log.topics().first(),
                addr = log.address(),
            );
            return;
        };
        // Capture displayable identity BEFORE apply consumes the event
        // - the APPLY MISS trace below needs to name WHICH pool was missed.
        let identity = decoded.display_identity();
        // No unlocked pre-check: the routing verdict and the apply must happen
        // under the SAME write guard so a registration completing between a
        // read-then-drop decision cannot cause a live event to be discarded as
        // an unregistered scalar refresh. Unregistered scalar events now reach
        // the router and resolve to ApplyOutcome::NoOp under the lock.
        // Route + execute under the write guard (concentrated_liquidity_route table owns policy),
        // then RELEASE before notifying.
        // the event's hop family must be read BEFORE `apply`
        // consumes the decoded event.
        let event_hop = decoded.hop_type();
        // The ledger buckets by block, so the apply site carries the
        // decoded event's block into the record (read before `apply` consumes it).
        let event_block = decoded.block_number();
        let apply_start = std::time::Instant::now();
        // The routing table's direct-apply arm may REFUSE a tick mutation over
        // an unchecked sparse bitmap word (`pump.strict_sparse_apply`); the
        // word is fetched with NO state lock held and the event re-routed, so
        // the guard is taken per attempt instead of once around the apply.
        let outcome = hotpath::measure_block!(
            "dispatch.apply",
            crate::sparse_apply_gate::route_with_word_fetch(
                state,
                event_block.saturating_sub(1),
                |core| decoded.clone().apply(core),
            )
        );
        if let Some(p) = crate::telemetry_port::pipeline() {
            p.observe_state_apply(apply_start.elapsed().as_secs_f64());
        }
        match outcome {
            ApplyOutcome::Applied(pool_id) => {
                // Structured outcome event: the "pool event processed +
                // state updated" node in every Jaeger trace, carrying concrete
                // pool identity AND engine pool_id. DEMOTED to the state DEBUG
                // stream (ADR-043 §2: per-entity cardinality).
                diag!(domain = state, block = log.block_number,
                    log.index = ?log.log_index,
                    tx.index = ?log.transaction_index,
                    pool.id = pool_id,
                    pool = %identity,
                    "pool event applied"
                );
                EpochLogTally::inc(&self.tally.applied);
                if let Some(p) = crate::telemetry_port::pipeline() {
                    p.count_log_applied();
                }
                // EpochDelta dirty tracking: log
                // application records the touched pool into the block's
                // ledger as a BYPRODUCT of the apply outcome — the
                // subscriber-side dirty write is retired. Event family comes
                // from the decode (no BotState classification).
                if let Some(delta) = delta {
                    delta.record_affected(event_hop, pool_id, event_block);
                }
            }
            ApplyOutcome::Buffered(kind) => {
                diag!(domain = ingest, block = log.block_number,
                    pool = %identity,
                    ?kind,
                    "APPLY MISS - staged into buffer for registration drain/set_live"
                );
                if let Some(p) = crate::telemetry_port::pipeline() {
                    p.count_log_apply_missed();
                }
            }
            ApplyOutcome::NoOp(_) => {
                diag!(domain = ingest, block = log.block_number,
                    pool = %identity,
                    "APPLY MISS - no-op"
                );
                EpochLogTally::inc(&self.tally.apply_missed);
                if let Some(p) = crate::telemetry_port::pipeline() {
                    p.count_log_apply_missed();
                }
            }
            ApplyOutcome::MissingTickWord { pool_id, word } => {
                EpochLogTally::inc(&self.tally.apply_missed);
                // The strict sparse-word gate refused the event and the word
                // could not be backfilled (no stored fetcher, or the fetch
                // failed): the event is NOT applied — applying it over the
                // unknown region would journal per-tick priors for ticks the
                // pool does not hold. Loud, counted as an apply miss, and the
                // refusal is a named outcome, never a silent drop.
                diag!(domain = ingest, block = log.block_number,
                    pool = %identity,
                    pool.id = pool_id,
                    word,
                    "APPLY REFUSED - sparse boundary word could not be backfilled"
                );
                tracing::warn!(
                    block = log.block_number,
                    pool = %identity,
                    pool_id,
                    word,
                    "strict sparse apply gate: boundary word backfill failed; event NOT applied"
                );
                if let Some(p) = crate::telemetry_port::pipeline() {
                    p.count_log_apply_missed();
                }
            }
        }
    }

    /// Decode `log` into a [`DecodedPoolEvent`] via the decoder registry, or
    /// `None` if no decoder recognizes it. Used by `dispatch` (forward) and
    /// `ReorgCoordinator::dispatch_reorg_log` (removed) — both decode the pool
    /// identity; only the forward path `apply`s. A log without a
    /// `block_number` decodes at block 0 here; the backfill path refuses such
    /// a row instead of stamping it (see
    /// [`crate::concentrated_liquidity_orchestration::process_backfill_logs`]).
    pub fn try_decode_log(&self, log: &Log) -> Option<DecodedPoolEvent> {
        self.try_decode_log_with_block(log, 0)
    }

    /// The ONE decode home: decode `log` via the registry, stamping the
    /// event's block number with `default_block` when the log carries none.
    ///
    /// The backfill path never relies on that fallback: it validates every
    /// log's own `block_number` before decoding and passes that number here,
    /// so a backfilled event is journaled at the block it landed in. The
    /// forward and reorg paths pass 0.
    pub fn try_decode_log_with_block(
        &self,
        log: &Log,
        default_block: u64,
    ) -> Option<DecodedPoolEvent> {
        match self.decode_log_with_block(log, default_block) {
            Ok(event) => event,
            Err(refusal) => {
                tracing::error!(
                    decoder = refusal.decoder,
                    reason = %refusal.reason,
                    block = log.block_number,
                    "DECODE REFUSAL — recognized log violated its wire bound"
                );
                None
            }
        }
    }

    /// The forward and public decode paths share this registry walk; a wire
    /// refusal is returned to the caller (dispatch reports it as its own tally
    /// arm, while [`Self::try_decode_log_with_block`] logs and drops it).
    fn decode_log_with_block(
        &self,
        log: &Log,
        default_block: u64,
    ) -> Result<Option<DecodedPoolEvent>, DecodeRefusal> {
        for decoder in &self.decoders {
            match decoder.try_decode(log, default_block) {
                Ok(Some(event)) => return Ok(Some(event)),
                Ok(None) => {}
                Err(refusal) => return Err(refusal),
            }
        }
        Ok(None)
    }
}

impl Default for LogDispatcher {
    fn default() -> Self {
        Self::new()
    }
}

#[expect(clippy::unwrap_used, clippy::expect_used)]
#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    /// A fake decoder that recognizes a sentinel topic and emits a
    /// `DecodedPoolEvent::V2Sync` for a fixed address — enough to drive the
    /// dispatch ordering assertions without the full V2 ABI.
    struct FakeDecoder {
        pool_address: alloy::primitives::Address,
    }

    impl LogDecoder for FakeDecoder {
        fn try_decode(
            &self,
            log: &Log,
            _default_block: u64,
        ) -> Result<Option<DecodedPoolEvent>, DecodeRefusal> {
            // Match a synthetic single-topic log whose topic0 is the sentinel.
            if log.topics().first().map(|t| t.0) == Some(SENTRY_TOPIC) {
                Ok(Some(DecodedPoolEvent::V2Sync {
                    pool_address: self.pool_address,
                    reserve0: alloy::primitives::aliases::U112::from(1),
                    reserve1: alloy::primitives::aliases::U112::from(2),
                    block_number: 0,
                }))
            } else {
                Ok(None)
            }
        }
    }

    /// Sentinel topic (arbitrary nonzero value).
    const SENTRY_TOPIC: [u8; 32] = [0xff; 32];

    /// Register one V2 fixture pool on a fresh state lock (shared test setup).
    fn register_v2_fixture(
        state: &StateLock<BotState>,
        address: alloy::primitives::Address,
    ) -> u64 {
        state
            .write_at(crate::state_lock::LockSite::Core)
            .register_v2_pool(&crate::RegisterV2PoolParams {
                address,
                token0: alloy::primitives::Address::ZERO,
                token1: alloy::primitives::Address::ZERO,
                reserve0: alloy::primitives::aliases::U112::from(1000),
                reserve1: alloy::primitives::aliases::U112::from(2000),
                fee_token0: fee_ratio(997, 1000),
                fee_token1: fee_ratio(997, 1000),
                factory: alloy::primitives::Address::ZERO,
                deployer: alloy::primitives::Address::ZERO,
                init_hash: alloy::primitives::B256::ZERO,
                update_block: 0,
                variant: degenbot_uniswap::dex_identity::DexVariant::UniswapV2,
                stable_swap: false,
            })
            .expect("test setup: V2 registration")
    }

    fn sentinel_log() -> Log {
        use alloy::primitives::B256;
        let inner = alloy::primitives::Log::new_unchecked(
            alloy::primitives::Address::ZERO,
            vec![B256::from(SENTRY_TOPIC)],
            alloy::primitives::Bytes::default(),
        );
        Log {
            inner,
            block_hash: None,
            block_number: None,
            block_timestamp: None,
            transaction_hash: None,
            transaction_index: None,
            log_index: None,
            removed: false,
        }
    }

    /// RED: the apply-miss funnel pre-check (a read-side `resolve_pool_id`)
    /// must agree with what `apply` would do under the write lock. If they
    /// diverge, the funnel could skip a real apply or pessimistically take the
    /// write lock for a guaranteed no-op. Guard the invariant: `resolve == Some`
    /// exactly when `apply != None`.
    #[test]
    fn apply_miss_resolve_matches_apply_registration_gate() {
        let registered = alloy::primitives::Address::from([0x33u8; 20]);
        let unregistered = alloy::primitives::Address::from([0x44u8; 20]);
        let state = Arc::new(StateLock::new(BotState::new()));
        let registered_id = register_v2_fixture(&state, registered);

        let mk = |addr, block| DecodedPoolEvent::V2Sync {
            pool_address: addr,
            reserve0: alloy::primitives::aliases::U112::from(1),
            reserve1: alloy::primitives::aliases::U112::from(2),
            block_number: block,
        };

        // Registered pool: read-side resolve finds it AND apply mutates.
        let ev = mk(registered, 1);
        assert_eq!(
            ev.resolve_pool_id(&state.read_at(crate::state_lock::LockSite::Core)),
            Some(registered_id),
            "resolve must find the registered pool"
        );
        assert_eq!(
            ev.apply(&mut state.write_at(crate::state_lock::LockSite::Core)),
            ApplyOutcome::Applied(registered_id),
            "apply must apply the registered pool"
        );

        // Unregistered pool: resolve says miss AND apply is a named NoOp - so
        // the verdict-only fast path may skip the write lock without losing a
        // real apply.
        let miss = mk(unregistered, 1);
        assert_eq!(
            miss.resolve_pool_id(&state.read_at(crate::state_lock::LockSite::Core)),
            None,
            "resolve must miss the unregistered pool"
        );
        // The funnel fast path may skip the write lock ONLY on this exact
        // confirmed-Drop row (unregistered + scalar refresh): absence of work
        // is the semantics. Tick mutations must never land here.
        assert_eq!(
            miss.apply(&mut state.write_at(crate::state_lock::LockSite::Core)),
            ApplyOutcome::NoOp(
                crate::concentrated_liquidity_route::NoOpReason::ScalarReseedAtRegistration
            ),
            "apply must no-op (named Drop) for the unregistered scalar refresh"
        );
    }

    /// The per-epoch log tally sums the dispatcher's outcomes and
    /// `snapshot_and_reset` is one-shot (a second snapshot returns zeros).
    #[test]
    fn epoch_tally_sums_and_resets() {
        let applied_addr = alloy::primitives::Address::from([0x55u8; 20]);
        let state = Arc::new(StateLock::new(BotState::new()));

        let mut dispatcher = LogDispatcher::new();
        dispatcher.register_decoder(Box::new(FakeDecoder {
            pool_address: applied_addr,
        }));
        dispatcher.dispatch(&sentinel_log(), &state, None); // apply miss (pool unregistered)

        register_v2_fixture(&state, applied_addr);
        dispatcher.dispatch(&sentinel_log(), &state, None); // applied

        let c = dispatcher.snapshot_epoch_logs_and_reset();
        assert_eq!(
            (
                c.received,
                c.decoded,
                c.applied,
                c.apply_missed,
                c.undecoded
            ),
            (2, 2, 1, 1, 0),
            "two dispatched logs: 1 applied + 1 apply-missed, all relevant decoded"
        );
        let c2 = dispatcher.snapshot_epoch_logs_and_reset();
        assert_eq!(c2.received, 0, "one-shot reset");
    }

    /// the `seen` leg is tallied at the WS event source by the pump
    /// (`inc_seen`), NOT by `dispatch` — the pre-filter drops most events
    /// before the dispatcher, so `seen` is independent of `received`.
    #[test]
    fn seen_leg_tallies_at_the_source() {
        let dispatcher = LogDispatcher::new();
        dispatcher.inc_seen();
        dispatcher.inc_seen();
        dispatcher.inc_seen();
        let c = dispatcher.snapshot_epoch_logs_and_reset();
        assert_eq!(
            (c.seen, c.received, c.applied),
            (3, 0, 0),
            "seen counts WS events; dispatch outcomes are orthogonal"
        );
    }

    #[test]
    fn dispatch_unregistered_pool_is_apply_miss_no_delta() {
        let pool_address = alloy::primitives::Address::from([0x55u8; 20]);
        let state = Arc::new(StateLock::new(BotState::new()));
        // NOTE: the pool is intentionally NOT registered.
        let mut dispatcher = LogDispatcher::new();
        dispatcher.register_decoder(Box::new(FakeDecoder { pool_address }));

        let delta = crate::EpochDelta::new(0u64);
        dispatcher.dispatch(&sentinel_log(), &state, Some(&delta));

        assert!(
            delta.is_empty(),
            "apply-miss must not record any touched pool into the EpochDelta"
        );
    }

    /// Dispatcher-level rule: dispatching a Mint whose pool is NOT yet
    /// registered must route the event into the V3 pump buffer (staged
    /// application at the later registration's drain+pin seam), NOT silently
    /// drop it at the APPLY-MISS funnel. Liquidity events mutate `tick_data`,
    /// which a DB-row snapshot cannot retro-supply when registration lands
    /// AFTER these logs landed on the wire.
    #[test]
    fn fuwyur_unregistered_mint_is_buffered_not_dropped() {
        use alloy::primitives::{Address, B256};
        use std::str::FromStr;

        const MINT_AMOUNT: u128 = 118_748_558_607_688;

        let pool_addr = Address::from([0x66u8; 20]);
        let state = Arc::new(StateLock::new(BotState::new()));
        // Intentionally NO registration — crawl mid-flight.
        let dispatcher = LogDispatcher::with_uniswap_decoders();

        let mint_topic =
            B256::from_str("0x7a53080ba414158be7ec69b987b5fb7d07dee101fe85488f0853ae16239d0bde")
                .unwrap();
        let owner_topic =
            B256::from_str("0x000000000000000000000000c36442b4a4522e871399cd717abdd847ab11fe88")
                .unwrap();
        let tick_lower_topic =
            B256::from_str("0x000000000000000000000000000000000000000000000000000000000003113c")
                .unwrap();
        let tick_upper_topic =
            B256::from_str("0x0000000000000000000000000000000000000000000000000000000000031a56")
                .unwrap();

        // data = abi.encode(sender, uint128 amount, uint256 amount0, uint256 amount1).
        let mut data: Vec<u8> = Vec::with_capacity(128);
        data.extend_from_slice(&[0u8; 12]); // sender left-pad
        data.extend_from_slice(&[
            0xc3u8, 0x64, 0x42, 0xb4, 0xa4, 0x52, 0x2e, 0x87, 0x13, 0x99, 0xcd, 0x71, 0x7a, 0xbd,
            0xd8, 0x47, 0xab, 0x11, 0xfe, 0x88,
        ]);
        data.extend_from_slice(&[0u8; 16]); // amount word high half
        data.extend_from_slice(&MINT_AMOUNT.to_be_bytes());
        data.extend_from_slice(&[0u8; 32]); // amount0
        data.extend_from_slice(&[0u8; 32]); // amount1
        let inner = alloy::primitives::Log::new_unchecked(
            pool_addr,
            vec![mint_topic, owner_topic, tick_lower_topic, tick_upper_topic],
            alloy::primitives::Bytes::from(data),
        );
        let log = Log {
            inner,
            block_hash: None,
            block_number: Some(10),
            block_timestamp: None,
            transaction_hash: None,
            transaction_index: None,
            log_index: None,
            removed: false,
        };

        dispatcher.dispatch(&log, &state, None);

        assert!(
            state
                .read_at(crate::state_lock::LockSite::Core)
                .concentrated_liquidity()
                .buffered_v3_event_count(&pool_addr)
                > 0,
            "an unregistered pool's Mint must be buffered for staged \
             application at registration — the APPLY-MISS funnel must not drop it"
        );
    }

    /// A recorded mainnet Mint event for pool 0x88e6A0c2 (USDC/ETH 0.05%) at
    /// block 25390812 touches tickLower=201020 (tickUpper=201814) with amount
    /// 24_703_323_223_522. The wire log lives in
    /// `tests/fixtures/v3_mint_block_25390812.txt` so the decoder is exercised
    /// against a captured payload independent of the test body; tick 201020's
    /// liquidityGross advances from the seed to seed + amount.
    #[test]
    fn v3_mint_log_lands_on_decoded_tick_lower() {
        use crate::{PoolTickCoverage, RegisterV3PoolParams, TickInfo};
        use alloy::primitives::{Address, B256, U256};
        use std::str::FromStr;

        const SEED_201020: u128 = 689_141_000_492_849;
        const SEED_203350: u128 = 1_000_000_000_000;
        const MINT_AMOUNT: u128 = 24_703_323_223_522;

        let mut fixture = include_str!("tests/fixtures/v3_mint_block_25390812.txt")
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'));
        let pool_addr: Address = fixture.next().expect("fixture address").parse().unwrap();
        let block: u64 = fixture.next().expect("fixture block").parse().unwrap();

        let mut tick_data = hashbrown::HashMap::new();
        tick_data.insert(
            201_020,
            TickInfo {
                liquidity_gross: alloy::primitives::U128::from(SEED_201020),
                liquidity_net: 0,
                block: 0,
            },
        );
        tick_data.insert(
            203_350,
            TickInfo {
                liquidity_gross: alloy::primitives::U128::from(SEED_203350),
                liquidity_net: 0,
                block: 0,
            },
        );

        let state = Arc::new(StateLock::new(BotState::new()));
        let pool_id = state
            .write_at(crate::state_lock::LockSite::Core)
            .register_v3_pool(&RegisterV3PoolParams {
                address: pool_addr,
                token0: Address::ZERO,
                token1: Address::ZERO,
                fee: 500,
                tick_spacing: 10,
                factory: Address::ZERO,
                sqrt_price_x96: U256::from(1u128) << 96,
                liquidity: 1_000_000_000,
                tick: 201_020,
                tick_data,
                update_block: 0,
                tick_data_block: None,
                coverage: PoolTickCoverage::Tracked,
                fetcher: None,
                ..Default::default()
            })
            .expect("test setup: V3 registration");
        // Tracked pools register `Quarantined`; transition to `Live`
        // (the driver's post-verify `set_live`) so the dispatched Mint
        // direct-applies as this test models.
        PoolLookup::from_address(pool_addr)
            .mark_registration_live(&mut state.write_at(crate::state_lock::LockSite::Core));

        let topics: Vec<B256> = (0..4)
            .map(|_| {
                B256::from_str(fixture.next().expect("fixture topic"))
                    .expect("fixture topic is a B256")
            })
            .collect();
        let data = alloy::primitives::Bytes::from(
            degenbot_core::hex_utils::decode_hex(fixture.next().expect("fixture data"))
                .expect("fixture data is hex"),
        );
        assert_eq!(data.len(), 128, "Mint data must be 4×32 bytes");
        let inner = alloy::primitives::Log::new_unchecked(pool_addr, topics, data);
        let log = Log {
            inner,
            block_hash: None,
            block_number: Some(block),
            block_timestamp: None,
            transaction_hash: None,
            transaction_index: None,
            log_index: None,
            removed: false,
        };

        let dispatcher = LogDispatcher::with_uniswap_decoders();
        dispatcher.dispatch(&log, &state, None);

        let s = state.read_at(crate::state_lock::LockSite::Core);
        let pool = s
            .pool_slice::<degenbot_pools::V3PoolState>(pool_id)
            .expect("pool registered");
        let t201020 = pool.tick_data.get(&201_020).cloned().expect("tick 201020");
        let t203350 = pool.tick_data.get(&203_350).cloned().expect("tick 203350");

        // On-chain ground truth: tick_lower gross += amount.
        assert_eq!(
            t201020.liquidity_gross.to::<u128>(),
            SEED_201020 + MINT_AMOUNT,
            "tick 201020 (Mint tickLower) must equal on-chain 713_844_323_716_371 — \
             red means the Mint was mis-routed or dropped at decode+apply"
        );
        // tick_upper gross also += amount (liquidity_gross is bipartisan).
        assert_eq!(
            t203350.liquidity_gross.to::<u128>(),
            SEED_203350 + MINT_AMOUNT,
            "tick 203350 (Mint tickUpper 0x031a56) must also reflect the Mint amount"
        );
    }

    /// The decode home the backfill path consumes. A backfill
    /// log whose `block_number` is absent (malformed) must be stamped with the
    /// chunk fallback the caller supplies, never block 0 — a block-0 journal
    /// stamp silently corrupts reorg restores.
    #[test]
    fn try_decode_log_with_block_stamps_chunk_fallback() {
        use alloy::primitives::{Bytes, B256, U256};
        use degenbot_decoders::v3_swap_decoder::V3_SWAP_TOPIC;

        let pool = alloy::primitives::Address::from([0x77u8; 20]);
        // V3 Swap: data = abi.encode(int256 amount0, int256 amount1,
        // uint160 sqrtPriceX96, uint128 liquidity, int24 tick).
        let sp = U256::from(79_228_162_514_264_337_593_543_950_336_u128);
        let mut data = Vec::with_capacity(160);
        data.extend_from_slice(&[0u8; 32]); // amount0
        data.extend_from_slice(&[0u8; 32]); // amount1
        data.extend_from_slice(&sp.to_be_bytes::<32>()); // sqrtPriceX96
        let mut liq_word = [0u8; 32];
        liq_word[16..32].copy_from_slice(&1_100_000u128.to_be_bytes());
        data.extend_from_slice(&liq_word);
        let mut tick_word = [0u8; 32];
        tick_word[28..32].copy_from_slice(&1i32.to_be_bytes());
        data.extend_from_slice(&tick_word);
        let inner = alloy::primitives::Log::new_unchecked(
            pool,
            vec![
                V3_SWAP_TOPIC,
                B256::left_padding_from(&[0xaau8; 20]),
                B256::left_padding_from(&[0xbbu8; 20]),
            ],
            Bytes::from(data),
        );
        let log = alloy::rpc::types::Log {
            inner,
            block_hash: None,
            block_number: None, // malformed: no block number
            block_timestamp: None,
            transaction_hash: None,
            transaction_index: None,
            log_index: None,
            removed: false,
        };

        let dispatcher = LogDispatcher::with_uniswap_decoders();
        let ev = dispatcher
            .try_decode_log_with_block(&log, 777)
            .expect("a V3 swap log must decode");
        assert_eq!(
            ev.block_number(),
            777,
            "a log with no block_number must stamp the supplied chunk fallback"
        );
        // The twin entry keeps the live default (block 0) for malformed logs.
        let ev0 = dispatcher
            .try_decode_log(&log)
            .expect("a V3 swap log must decode");
        assert_eq!(ev0.block_number(), 0);
    }

    /// The burn sign flip must live in the ONE decoder,
    /// not be re-authored at the backfill call site — the backfill decode of a
    /// V3 Burn log yields a negative liquidity delta.
    #[test]
    fn backfill_decode_keeps_burn_delta_negative() {
        use alloy::primitives::{Bytes, B256, U256};
        use degenbot_decoders::v3_mint_burn_decoder::V3_BURN_TOPIC;

        const AMOUNT: u128 = 999_999;
        let pool = alloy::primitives::Address::from([0x33u8; 20]);
        // V3 Burn: data = abi.encode(uint128 amount, int128 amount0, int128 amount1).
        let mut data = Vec::with_capacity(96);
        let mut amt_word = [0u8; 32];
        amt_word[16..32].copy_from_slice(&AMOUNT.to_be_bytes());
        data.extend_from_slice(&amt_word);
        data.extend_from_slice(&[0u8; 32]); // amount0
        data.extend_from_slice(&[0u8; 32]); // amount1
        let inner = alloy::primitives::Log::new_unchecked(
            pool,
            vec![
                V3_BURN_TOPIC,
                B256::left_padding_from(&[0x11u8; 20]),
                B256::from(U256::from(100u64)),
                B256::from(U256::from(200u64)),
            ],
            Bytes::from(data),
        );
        let log = alloy::rpc::types::Log {
            inner,
            block_hash: None,
            block_number: Some(42),
            block_timestamp: None,
            transaction_hash: None,
            transaction_index: None,
            log_index: None,
            removed: false,
        };

        let dispatcher = LogDispatcher::with_uniswap_decoders();
        let ev = dispatcher
            .try_decode_log_with_block(&log, 9999)
            .expect("a V3 burn log must decode");
        assert!(
            matches!(
                ev,
                DecodedPoolEvent::V3Liquidity {
                    liquidity_delta: -999_999i128,
                    ..
                }
            ),
            "burn must decode to V3Liquidity with negative delta (decoder owns the flip): {ev:?}"
        );
    }

    #[test]
    fn undecoded_tally_increments_without_telemetry_pipeline() {
        use alloy::primitives::B256;
        let dispatcher = LogDispatcher::with_uniswap_decoders();
        let state = Arc::new(StateLock::new(BotState::new()));
        let inner = alloy::primitives::Log::new_unchecked(
            alloy::primitives::Address::ZERO,
            vec![B256::from([0x01u8; 32])],
            alloy::primitives::Bytes::default(),
        );
        let log = Log {
            inner,
            block_hash: None,
            block_number: Some(1),
            block_timestamp: None,
            transaction_hash: None,
            transaction_index: None,
            log_index: None,
            removed: false,
        };
        dispatcher.dispatch(&log, &state, None);
        let counts = dispatcher.snapshot_epoch_logs_and_reset();
        assert_eq!(counts.received, 1);
        assert_eq!(counts.decoded, 0);
        assert_eq!(
            counts.undecoded, 1,
            "a decode miss must tally without a telemetry port"
        );
    }

    #[test]
    fn v3_mint_decoder_refuses_an_out_of_int128_amount_by_name() {
        use alloy::primitives::{Address, B256};
        let inner = alloy::primitives::Log::new_unchecked(
            Address::from([0x77u8; 20]),
            vec![
                degenbot_decoders::v3_mint_burn_decoder::V3_MINT_TOPIC,
                B256::left_padding_from(&[0x11u8; 20]),
                B256::from(alloy::primitives::U256::from(60u64)),
                B256::from(alloy::primitives::U256::from(120u64)),
            ],
            {
                let mut data = vec![0u8; 128];
                // amount is the low 16 bytes of the second word; 1<<127 fits
                // uint128 but overflows int128.
                data[48] = 0x80;
                alloy::primitives::Bytes::from(data)
            },
        );
        let log = Log {
            inner,
            block_hash: None,
            block_number: None,
            block_timestamp: None,
            transaction_hash: None,
            transaction_index: None,
            log_index: None,
            removed: false,
        };
        let err = V3MintBurnDecoder
            .try_decode(&log, 0)
            .expect_err("out-of-int128 mint amount must be a named refusal");
        assert_eq!(err.decoder, "V3Mint");
        assert!(err.reason.contains("int128"));
    }

    /// `apply_backfill` skips V2 Sync (backfill is concentrated-liquidity-only: historical
    /// behavior).
    #[test]
    fn apply_backfill_ignores_v2_sync() {
        let ev = DecodedPoolEvent::V2Sync {
            pool_address: alloy::primitives::Address::ZERO,
            reserve0: alloy::primitives::aliases::U112::from(1u64),
            reserve1: alloy::primitives::aliases::U112::from(2u64),
            block_number: 5,
        };
        let mut state = BotState::new();
        assert!(
            ev.apply_backfill(&mut state).is_none(),
            "V2 Sync must remain out of backfill scope (concentrated-liquidity-only)"
        );
    }
}
