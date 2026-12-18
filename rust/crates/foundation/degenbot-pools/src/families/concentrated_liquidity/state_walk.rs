//! The concentrated liquidity family's swap-walk state verbs (ADR-080 D2, step 3) — the
//! state-side half of the family tree, beside the read door.
//!
//! The V3 and V4 state structs (`crate::v3_state` / `crate::v4_state`) carry
//! the same slot0 scalars, the same initialized-tick map, the same two-stamp
//! clocks, and the same lazy tick-range cache, so the directional viability
//! gate, the clock advances, the cache invalidation/lookup, and the integer
//! tick-range sequence walks are written once here — data-generically over
//! the [`WalkHost`] field seam — and the per-design files keep only thin
//! forwarders. What genuinely differs stays per-adapter: the per-design
//! event application, the hook-keyed V4 identity, and V4's `slot0.protocolFee`
//! scalar (passed into [`build_int_v4_sequence`] by its adapter — V3 has no
//! protocol fee).

use std::sync::Arc;

use alloy::primitives::{I256, U160, U256};
use hashbrown::{HashMap, HashSet};

use crate::sim::tick_fetch::word_of;
use crate::state::int_v3_hop::{IntV3TickRangeHop, IntV3TickRangeSequence, RangeExitKind};
use crate::state::tick_bitmap::{compute_tick_ranges, gen_ticks_iter, V3TickRangeForSolver};
use crate::state::v3_state::{PoolTickCoverage, SimulateSwapError, V3SwapOutcome};
use crate::TickInfo;
use degenbot_math::concentrated_liquidity::swap_math::{
    calculate_swap_fee, compute_swap_step_v3, compute_swap_step_v4, protocol_fee_one_for_zero,
    protocol_fee_zero_for_one, SwapStepResult,
};
use degenbot_math::concentrated_liquidity::tick_math::{
    get_sqrt_ratio_at_tick_internal, get_tick_at_sqrt_ratio_internal, MAX_SQRT_RATIO,
    MIN_SQRT_RATIO,
};

/// Cached state of a tick-range computation for one direction.
///
/// Three states: `StillEmpty` (not computed since last invalidation),
/// `Hit` (`compute_tick_ranges` returned `Some`), `Miss` (returned `None`).
/// Caching `Miss` prevents re-walking pools whose state hasn't changed
/// since the last failed walk — the dominant cost in live solve cycles
/// (1300-9600 `SequenceUnavailable` rejections per cycle, each re-walking
/// O(tick-walk) from scratch). `invalidate_tick_range_cache` resets both
/// slots to `StillEmpty` on every Swap/Mint/Burn.
#[derive(Clone, Debug, Default)]
pub enum CachedTickRanges {
    /// Not computed since the last invalidation — the next call must walk.
    #[default]
    StillEmpty,
    /// `compute_tick_ranges` returned `Some` — cached for reuse.
    Hit(Arc<[V3TickRangeForSolver]>),
    /// `compute_tick_ranges` returned `None` — cached to avoid re-walking.
    Miss,
}

/// Cached tick ranges for a single pool, keyed by direction.
#[derive(Clone, Debug, Default)]
pub struct TickRangeCache {
    pub(crate) zfo: CachedTickRanges,
    pub(crate) ofz: CachedTickRanges,
    /// Bumped by every invalidation. A compute that started before an
    /// invalidation must not publish its stale ranges into the reset slot.
    generation: u64,
}

/// The field seam the shared walk verbs read and write through — implemented
/// by each design's state struct (`V3PoolState`, `V4PoolState`), whose slot0
/// scalars, tick map, two-stamp clocks, and lazy tick-range cache are
/// shape-identical. The accessors are the family-specific field access; the
/// verb logic below is written once over this seam.
pub(crate) trait WalkHost {
    /// The pool's current `sqrt_price_x96` slot0 scalar.
    fn sqrt_price_x96(&self) -> U256;

    /// The pool's current active `liquidity` scalar.
    fn liquidity(&self) -> u128;

    /// The pool's current active `tick`.
    fn tick(&self) -> i32;

    /// The pool's initialized-tick map.
    fn tick_data(&self) -> &HashMap<i32, TickInfo>;

    /// The pool's lazy tick-range cache (interior mutability for lazy
    /// computation from `&self`).
    fn tick_range_cache(&self) -> &parking_lot::Mutex<TickRangeCache>;

    /// The pool's price clock (`update_block`).
    fn update_block(&self) -> u64;

    /// The pool's liquidity clock (`tick_data_block`).
    fn tick_data_block(&self) -> u64;

    /// Write the price clock (the monotonic advance's forward write).
    fn set_update_block(&mut self, block: u64);

    /// Write the liquidity clock (the monotonic advance's forward write).
    fn set_tick_data_block(&mut self, block: u64);
}

/// The state seam the shared concentrated-liquidity crossing walk reads:
/// the slot0 scalars, tick map, and sparse-coverage word set each design's
/// state carries under the same shape.
pub(crate) trait SwapWalkHost {
    fn sqrt_price_x96(&self) -> U256;
    fn liquidity(&self) -> u128;
    fn tick(&self) -> i32;
    fn tick_data(&self) -> &HashMap<i32, TickInfo>;
    fn coverage(&self) -> PoolTickCoverage;
    fn known_bitmap_words(&self) -> &HashSet<i32>;
}

/// The sign and accounting convention one design's swap loop uses. V3 treats
/// `amount_specified > 0` as exact input and keeps `amount_calculated`
/// negative for output; V4 uses `amount_specified < 0` and the opposite
/// accumulated sign. The crossing walk is otherwise shared verbatim.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SwapConvention {
    V3,
    V4,
}

impl SwapConvention {
    fn exact_in(self, amount_specified: I256) -> bool {
        match self {
            Self::V3 => amount_specified.is_positive(),
            Self::V4 => amount_specified.is_negative(),
        }
    }

    fn swap_step(
        self,
        sqrt_price_x96: U256,
        sqrt_price_target: U256,
        liquidity: i128,
        amount_specified_remaining: I256,
        fee_pips: U256,
    ) -> Result<SwapStepResult, SimulateSwapError> {
        let step = match self {
            Self::V3 => compute_swap_step_v3(
                sqrt_price_x96,
                sqrt_price_target,
                liquidity,
                amount_specified_remaining,
                fee_pips,
            ),
            Self::V4 => compute_swap_step_v4(
                sqrt_price_x96,
                sqrt_price_target,
                liquidity,
                amount_specified_remaining,
                fee_pips,
            ),
        };
        step.map_err(|_| SimulateSwapError::NotComputable)
    }

    fn account_step(
        self,
        exact_in: bool,
        step: &SwapStepResult,
        amount_specified_remaining: I256,
        amount_calculated: I256,
    ) -> Result<(I256, I256), SimulateSwapError> {
        let gross_input = I256::try_from(step.amount_in.saturating_add(step.fee_amount))
            .map_err(|_| SimulateSwapError::NotComputable)?;
        let amount_out =
            I256::try_from(step.amount_out).map_err(|_| SimulateSwapError::NotComputable)?;
        match (self, exact_in) {
            (Self::V3, true) => {
                let remaining = amount_specified_remaining
                    .checked_sub(gross_input)
                    .ok_or(SimulateSwapError::NotComputable)?;
                let calculated = amount_calculated
                    .checked_sub(amount_out)
                    .ok_or(SimulateSwapError::NotComputable)?;
                Ok((remaining, calculated))
            }
            (Self::V3, false) => {
                let remaining = amount_specified_remaining
                    .checked_add(amount_out)
                    .ok_or(SimulateSwapError::NotComputable)?;
                let calculated = amount_calculated
                    .checked_add(gross_input)
                    .ok_or(SimulateSwapError::NotComputable)?;
                Ok((remaining, calculated))
            }
            (Self::V4, true) => {
                let remaining = amount_specified_remaining
                    .checked_add(gross_input)
                    .ok_or(SimulateSwapError::NotComputable)?;
                let calculated = amount_calculated
                    .checked_add(amount_out)
                    .ok_or(SimulateSwapError::NotComputable)?;
                Ok((remaining, calculated))
            }
            (Self::V4, false) => {
                let remaining = amount_specified_remaining
                    .checked_sub(amount_out)
                    .ok_or(SimulateSwapError::NotComputable)?;
                let calculated = amount_calculated
                    .checked_sub(gross_input)
                    .ok_or(SimulateSwapError::NotComputable)?;
                Ok((remaining, calculated))
            }
        }
    }

    fn assemble_deltas(
        self,
        zero_for_one: bool,
        exact_in: bool,
        input_consumed: I256,
        amount_calculated: I256,
    ) -> (I256, I256) {
        match self {
            Self::V3 => {
                if zero_for_one == exact_in {
                    (input_consumed, -amount_calculated)
                } else {
                    (-amount_calculated, input_consumed)
                }
            }
            Self::V4 => {
                if zero_for_one == exact_in {
                    (input_consumed, amount_calculated)
                } else {
                    (amount_calculated, input_consumed)
                }
            }
        }
    }
}

/// The one concentrated-liquidity crossing walk shared by
/// `v3_simulate_swap` and `v4_simulate_swap`: the tick-by-tick loop over
/// `gen_ticks_iter`, sparse-word miss detection (starting word, crossing
/// word, and the amount-capped price-derived tick), liquidity-net crossings,
/// and the final delta assembly. The policy owns only the fee pips and the
/// design's sign/accounting convention.
///
/// # Errors
///
/// Same discipline as the per-design doors: [`SimulateSwapError::NotComputable`]
/// for zero amount / overflow / invariant violations, and
/// [`SimulateSwapError::MissingTickWord`] when sparse coverage enters an
/// unfetched tick-bitmap word (the caller fetches and retries).
#[expect(clippy::too_many_lines)]
pub(crate) fn simulate_concentrated_swap<H: SwapWalkHost>(
    state: &H,
    tick_spacing: i32,
    zero_for_one: bool,
    amount_specified: I256,
    sqrt_price_limit: U256,
    fee_pips: U256,
    convention: SwapConvention,
) -> Result<V3SwapOutcome, SimulateSwapError> {
    if amount_specified.is_zero() {
        return Err(SimulateSwapError::NotComputable); // AS: zero amount (pool reverts)
    }
    let exact_in = convention.exact_in(amount_specified);

    let mut amount_specified_remaining = amount_specified;
    let mut amount_calculated = I256::ZERO;
    let mut sqrt_price_x96 = state.sqrt_price_x96();
    let mut tick = state.tick();
    let mut liquidity =
        i128::try_from(state.liquidity()).map_err(|_| SimulateSwapError::NotComputable)?;

    // Sparse-map miss detection (ADR-005): a region is unknown unless its word
    // key is in `known_bitmap_words`. Check the starting word before trusting
    // any per-step result derived from `gen_ticks` (which, lacking a bitmap
    // store, would otherwise silently produce a wrong amount).
    let sparse = state.coverage() == PoolTickCoverage::Sparse;
    if sparse
        && !state
            .known_bitmap_words()
            .contains(&word_of(tick, tick_spacing))
    {
        return Err(SimulateSwapError::MissingTickWord(word_of(
            tick,
            tick_spacing,
        )));
    }

    // Walk initialized + word-boundary ticks in the swap direction. gen_ticks
    // yields ticks in swap order (descending for zfo, ascending for ofz).
    // Cap iterations to bound pathological loops; the contract's loop also
    // terminates at MIN/MAX_TICK.
    let ticks = gen_ticks_iter(
        state.tick_data(),
        tick,
        tick_spacing,
        zero_for_one, // less_than_or_equal matches swap direction
        30_000,
    )
    .map_err(|_| SimulateSwapError::NotComputable)?;

    #[cfg(test)]
    let mut census_words = std::collections::BTreeSet::new();
    #[cfg(test)]
    let mut census_crossings = 0usize;

    for tick_along_path in ticks {
        if amount_specified_remaining.is_zero() || sqrt_price_x96 == sqrt_price_limit {
            break;
        }
        #[cfg(test)]
        census_words.insert(word_of(
            if zero_for_one { tick } else { tick + 1 },
            tick_spacing,
        ));

        let mut tick_next = tick_along_path.tick;
        let initialized = tick_along_path.is_initialized;

        // Clamp to the tick bounds (mirrors `_calculate_swap`).
        tick_next = if zero_for_one {
            tick_next.max(-887_272)
        } else {
            tick_next.min(887_272)
        };

        let sqrt_price_next = U256::from(
            get_sqrt_ratio_at_tick_internal(tick_next)
                .map_err(|_| SimulateSwapError::NotComputable)?,
        );

        // Target price: clamp to the swap price-limit if the next tick would
        // cross it.
        let sqrt_price_target = if (zero_for_one && sqrt_price_next < sqrt_price_limit)
            || (!zero_for_one && sqrt_price_next > sqrt_price_limit)
        {
            sqrt_price_limit
        } else {
            sqrt_price_next
        };

        let sqrt_price_start = sqrt_price_x96;
        let step = convention.swap_step(
            sqrt_price_x96,
            sqrt_price_target,
            liquidity,
            amount_specified_remaining,
            fee_pips,
        )?;

        sqrt_price_x96 = step.sqrt_price_next;

        (amount_specified_remaining, amount_calculated) = convention.account_step(
            exact_in,
            &step,
            amount_specified_remaining,
            amount_calculated,
        )?;

        if sqrt_price_x96 == sqrt_price_next {
            // The walk reached `tick_next` — crossing into its word. In sparse
            // mode an unfetched word means the result past this crossing would
            // be untrustworthy, so signal a fetchable miss rather than reading
            // potentially-absent tick_data or proceeding on an unknown region.
            // The check is gated on an actual crossing so a merely-proposed
            // (unreached) boundary tick in a neighbouring word does not
            // false-trigger.
            if sparse
                && !state
                    .known_bitmap_words()
                    .contains(&word_of(tick_next, tick_spacing))
            {
                return Err(SimulateSwapError::MissingTickWord(word_of(
                    tick_next,
                    tick_spacing,
                )));
            }
            #[cfg(test)]
            if initialized {
                census_crossings += 1;
            }
            if initialized {
                if let Some(info) = state.tick_data().get(&tick_next) {
                    let liquidity_net = info.liquidity_net;
                    let net = if zero_for_one {
                        -liquidity_net
                    } else {
                        liquidity_net
                    };
                    liquidity = liquidity
                        .checked_add(net)
                        .ok_or(SimulateSwapError::NotComputable)?;
                    if liquidity < 0 {
                        return Err(SimulateSwapError::NotComputable); // LO: invariant violated
                    }
                }
            }
            tick = if zero_for_one {
                tick_next - 1
            } else {
                tick_next
            };
        } else if sqrt_price_x96 != sqrt_price_start {
            // Price moved but didn't reach tick_next — recompute tick from price.
            tick = get_tick_at_sqrt_ratio_internal(sqrt_price_x96.to::<U160>())
                .map_err(|_| SimulateSwapError::NotComputable)?
                .as_i32();
            // An amount-capped step can land inside an UNFETCHED word whose
            // initialized ticks `gen_ticks` never proposed (absent from
            // `tick_data`). The CROSS branch above guards its `tick_next`, but
            // this branch derived `tick` from the price with no word-knownness
            // check — so the walk could terminate having skipped that word's
            // liquidity-nets, producing a short output. Raise `MissingTickWord`
            // so the fetch+retry loop backfills the word; on re-run `gen_ticks`
            // proposes its ticks as `init=true` and they are crossed + applied
            // like the dense path.
            if sparse
                && !state
                    .known_bitmap_words()
                    .contains(&word_of(tick, tick_spacing))
            {
                return Err(SimulateSwapError::MissingTickWord(word_of(
                    tick,
                    tick_spacing,
                )));
            }
        }
    }

    let input_consumed = amount_specified
        .checked_sub(amount_specified_remaining)
        .ok_or(SimulateSwapError::NotComputable)?;

    let (amount0_signed, amount1_signed) =
        convention.assemble_deltas(zero_for_one, exact_in, input_consumed, amount_calculated);

    let liquidity = u128::try_from(liquidity).map_err(|_| SimulateSwapError::NotComputable)?;
    #[cfg(test)]
    crate::state::v3_state::swap_loop_census::record(census_words.len(), census_crossings);
    Ok(V3SwapOutcome {
        amount0: amount0_signed.unsigned_abs(),
        amount1: amount1_signed.unsigned_abs(),
        sqrt_price_x96,
        liquidity,
        tick,
        input_consumed: input_consumed.unsigned_abs(),
    })
}

/// `V3PoolState::swap_is_viable` / `V4PoolState::swap_is_viable` — directional
/// swap viability: can this pool host a swap in the given direction with its
/// CURRENT state?
///
/// O(1) using the tick-map extremes; ported from the archived Python
/// `v3_liquidity_pool.py::swap_is_viable`, keeping its directional
/// precision (Python's coarse empty-map early-out is subsumed by the
/// directional test, which an empty map also fails).
///
/// Checks, in order:
/// 1. uninitialized price (`sqrt_price_x96 == 0`) → not viable;
/// 2. price at the `MIN`/`MAX_SQRT_RATIO` protocol boundary in the swap's
///    direction → not viable (the swap would drive price past the limit);
/// 3. no initialized tick strictly ahead in the walk direction → not
///    viable (a zfo walk descends and needs a position below; ofz ascends
///    and needs one above).
///
/// NOTE: unlike `build_int_v3_sequence`, this does NOT consult or populate
/// the tick-range cache — it is safe to call under contention and costs two
/// O(n) key scans over the tick map, acceptable because tick maps are small.
#[must_use]
pub(crate) fn swap_is_viable<H: WalkHost>(host: &H, zero_for_one: bool) -> bool {
    if host.sqrt_price_x96().is_zero() {
        return false;
    }
    let sp = host.sqrt_price_x96();
    if zero_for_one {
        if sp <= U256::from(MIN_SQRT_RATIO) + U256::from(1u64) {
            return false;
        }
        // Viable iff some initialized tick sits strictly below the price.
        match host.tick_data().keys().min() {
            Some(&min_tick) => match get_sqrt_ratio_at_tick_internal(min_tick) {
                Ok(t) => U256::from(t) < sp,
                Err(_) => false,
            },
            None => false,
        }
    } else {
        if sp >= U256::from(MAX_SQRT_RATIO) - U256::from(1u64) {
            return false;
        }
        match host.tick_data().keys().max() {
            Some(&max_tick) => match get_sqrt_ratio_at_tick_internal(max_tick) {
                Ok(t) => U256::from(t) > sp,
                Err(_) => false,
            },
            None => false,
        }
    }
}

/// `V3PoolState::advance_update_block` / `V4PoolState::advance_update_block`
/// — monotonic advance of the **price** clock (`update_block`).
///
/// Sets it to `block` when `block > cur`; an equal `block` is an
/// idempotent no-op. A `block < cur` is a BACKWARD STAMP — an invariant
/// violation outside a reorg — and panics loudly with a stable, grep-able
/// literal (ADR-021 fail-fast discipline; two-stamp rule). The only
/// sanctioned rewind is `ReorgPoolState::restore_before_block`, which sets
/// both clocks directly from the journal priors and must NOT call this.
///
/// # Panics
///
/// Panics with `PoolState monotonicity violated: update_block attempted
/// {block} < current {cur} outside a reorg — ABORT` when `block < cur`.
pub(crate) fn advance_update_block<H: WalkHost>(host: &mut H, block: u64) {
    assert!(
        block >= host.update_block(),
        "PoolState monotonicity violated: update_block attempted {block} < current {} outside a reorg — ABORT",
        host.update_block()
    );
    if block > host.update_block() {
        host.set_update_block(block);
    }
}

/// `V3PoolState::advance_tick_data_block` / `V4PoolState::advance_tick_data_block`
/// — monotonic advance of the **liquidity** clock (`tick_data_block`).
///
/// Same contract as [`advance_update_block`] for the tick-map clock.
///
/// # Panics
///
/// Panics with `PoolState monotonicity violated: tick_data_block attempted
/// {block} < current {cur} outside a reorg — ABORT` when `block < cur`.
pub(crate) fn advance_tick_data_block<H: WalkHost>(host: &mut H, block: u64) {
    assert!(
        block >= host.tick_data_block(),
        "PoolState monotonicity violated: tick_data_block attempted {block} < current {} outside a reorg — ABORT",
        host.tick_data_block()
    );
    if block > host.tick_data_block() {
        host.set_tick_data_block(block);
    }
}

/// `V3PoolState::invalidate_tick_range_cache` /
/// `V4PoolState::invalidate_tick_range_cache` — reset both direction slots
/// to `StillEmpty` (call after any state mutation).
pub(crate) fn invalidate_tick_range_cache<H: WalkHost>(host: &H) {
    let mut cache = host.tick_range_cache().lock();
    cache.zfo = CachedTickRanges::StillEmpty;
    cache.ofz = CachedTickRanges::StillEmpty;
    cache.generation = cache.generation.wrapping_add(1);
}

/// `V3PoolState::get_cached_tick_ranges` / `V4PoolState::get_cached_tick_ranges`
/// — get cached tick ranges for the given direction, computing and caching
/// if absent. The walk visits every initialized tick in the swap direction.
/// Results are cached per pool+direction so the walk
/// amortizes to zero per cycle.
pub(crate) fn get_cached_tick_ranges<H: WalkHost>(
    host: &H,
    tick_spacing: i32,
    zero_for_one: bool,
) -> Option<Arc<[V3TickRangeForSolver]>> {
    let generation = {
        let cache = host.tick_range_cache().lock();
        let slot = if zero_for_one { &cache.zfo } else { &cache.ofz };
        match slot {
            CachedTickRanges::Hit(ranges) => return Some(Arc::clone(ranges)),
            CachedTickRanges::Miss => return None, // cached negative
            CachedTickRanges::StillEmpty => {}     // fall through to compute
        }
        cache.generation
    };

    // Not cached — compute and store
    let ranges = compute_tick_ranges(
        host.tick_data(),
        host.tick(),
        tick_spacing,
        host.liquidity(),
        zero_for_one,
    )
    .ok()
    .flatten()
    .map(|(ranges, _)| Arc::<[V3TickRangeForSolver]>::from(ranges));

    // Cache the result regardless of Some/None (caching None
    // avoids re-walking pools whose state hasn't changed since the last
    // failed walk) — unless an invalidation landed while we computed, in
    // which case the computed ranges describe superseded state and must not be
    // published into the reset slot.
    let mut cache = host.tick_range_cache().lock();
    if cache.generation != generation {
        return None;
    }
    match ranges {
        Some(ref r) => {
            if zero_for_one {
                cache.zfo = CachedTickRanges::Hit(Arc::clone(r));
            } else {
                cache.ofz = CachedTickRanges::Hit(Arc::clone(r));
            }
        }
        None => {
            if zero_for_one {
                cache.zfo = CachedTickRanges::Miss;
            } else {
                cache.ofz = CachedTickRanges::Miss;
            }
        }
    }

    ranges
}

/// `V3PoolState::build_int_v3_sequence` — build an integer V3 tick range
/// sequence using original U256 sqrt prices and i128→u128 liquidity (no f64
/// conversion).
///
/// Produces an [`IntV3TickRangeSequence`] suitable for the integer-exact
/// V3-V3 solver, preserving full precision. Returns `None` if insufficient
/// tick data. The walk visits every initialized tick in the swap direction;
/// the solver's own bounds (`iteration_cap`, `prune`, `REFINE_GRID_POINTS`)
/// handle pathological cost post-hoc.
#[must_use]
pub(crate) fn build_int_v3_sequence<H: WalkHost>(
    host: &H,
    tick_spacing: i32,
    fee: u32,
    zero_for_one: bool,
) -> Option<IntV3TickRangeSequence> {
    let gamma_numer = u64::from(1_000_000 - fee);
    build_int_range_sequence(host, tick_spacing, zero_for_one, gamma_numer, 1_000_000u64)
}

/// `V4PoolState::build_int_v4_sequence` — build an integer tick-range
/// sequence for the V4 pool. The type is named `IntV3TickRangeSequence` but
/// applies equally to V4 hops. The walk is [`build_int_v3_sequence`]'s, with
/// V4's fee convention in place of V3's `lp_fee` — including on the
/// current-tick leading segment, which is modeled here exactly as the V3 verb
/// models it (see below) because `Pool.sol` crosses ticks with the same
/// semantics. `protocol_fee` is V4's packed `slot0.protocolFee`, passed by the
/// V4 adapter (V3 has no protocol fee).
///
/// Returns `None` if insufficient tick data.
#[must_use]
pub(crate) fn build_int_v4_sequence<H: WalkHost>(
    host: &H,
    protocol_fee: u32,
    tick_spacing: i32,
    fee: u32,
    zero_for_one: bool,
) -> Option<IntV3TickRangeSequence> {
    // V4 charges the COMBINED `swapFee = calculateSwapFee(protocol_fee_dir,
    // lp_fee)`, NOT `lp_fee` alone, when `slot0.protocolFee > 0`.
    let direction_protocol_fee = if zero_for_one {
        protocol_fee_zero_for_one(protocol_fee)
    } else {
        protocol_fee_one_for_zero(protocol_fee)
    };
    let swap_fee = calculate_swap_fee(direction_protocol_fee, fee).ok()?;
    let gamma_numer = u64::from(1_000_000u32.checked_sub(swap_fee)?);
    let fee_denom = 1_000_000u64;
    build_int_range_sequence(host, tick_spacing, zero_for_one, gamma_numer, fee_denom)
}
/// Shared builder for the V3 and V4 integer tick-range sequences: the two
/// family entries differ only in how the fee becomes `(gamma_numer, fee_denom)`.
fn build_int_range_sequence<H: WalkHost>(
    host: &H,
    tick_spacing: i32,
    zero_for_one: bool,
    gamma_numer: u64,
    fee_denom: u64,
) -> Option<IntV3TickRangeSequence> {
    crate::state::spec_bounds::validate_tick_spacing(tick_spacing).ok()?;
    let ranges = get_cached_tick_ranges(host, tick_spacing, zero_for_one)?;
    let use_ranges: &[V3TickRangeForSolver] = &ranges;

    // Net at the current tick (zfo only). For a zfo swap the V3 swap
    // loop's first `nextInitializedTickWithinOneWord(lte=true)` resolves
    // the CURRENT tick when it is initialized, so the swap sweeps the
    // leading segment [current, sqrt(currentTick)] at the PRE-drain stored
    // liquidity; only upon REACHING sqrt(currentTick) does it cross the
    // tick and apply `if (zeroForOne) liquidityNet = -liquidityNet;` →
    // `state.liquidity -= net(currentTick)` (UniswapV3Pool::swap →
    // Tick.cross → LiquidityMath.addDelta).
    //
    // This function models that leading segment as a dedicated hop at the
    // stored liquidity (below) and applies the net at the crossing into the
    // below ranges via `base = stored - net(currentTick)`. Prior to this
    // the net was folded into range 0's liquidity unconditionally — a
    // compression faithful only for DEEP swaps that reach the boundary. For
    // a SHALLOW swap that partial-fills ABOVE sqrt(currentTick) (e.g. path
    // 13827 DAI/USDC: current tick -276324 carries net -4.27e17, inflating
    // the modeled starting liquidity and over-predicting `v3_simulate_swap`
    // by 1 wei → the `V3_TAKE` overdraft / "IIA" revert class), that
    // compression incorrectly governed the output by the post-drain
    // liquidity. ofz uses `gt` (exclusive) and does NOT re-cross the
    // current tick, so no net applies there.
    let current_tick_net: i128 = if zero_for_one {
        host.tick_data()
            .get(&host.tick())
            .map_or(0, |info| info.liquidity_net)
    } else {
        0
    };
    let base_liquidity: i128 = host.liquidity().cast_signed() - current_tick_net;

    let has_leading_current_segment = zero_for_one && host.tick_data().contains_key(&host.tick());

    // A `zero_for_one` walk whose price sits exactly on the bitmap word's
    // minimum consumes a zero-length first step at the current tick and
    // continues in the next word down. When the current tick is initialized
    // the leading hop below IS that step (`Tick.cross` plus the word advance);
    // when it is not, `compute_tick_ranges` already re-inserted it as the first
    // interior word boundary of the computed range 0 (the step-0 floor), so the
    // advance is counted there.
    let current_on_word_min =
        zero_for_one && host.tick().div_euclid(tick_spacing).rem_euclid(256) == 0;
    let leading_exit_kind = if current_on_word_min {
        RangeExitKind::InitializedTickAtWordEdge
    } else {
        RangeExitKind::InitializedTick
    };

    let mut int_ranges = Vec::with_capacity(use_ranges.len() + 1);
    let mut exits: Vec<RangeExitKind> = Vec::with_capacity(use_ranges.len() + 1);

    // Contract-faithful leading segment (zfo + initialized current tick
    // only): the swap's first step targets sqrt(currentTick) while
    // `state.liquidity` is still the stored (pre-drain) value, so model
    // [current, sqrt(currentTick)] as a leading hop at stored liquidity.
    // The below computed ranges then apply the net at the crossing.
    if has_leading_current_segment {
        let tick_sqrt = sqrt_ratio_for_tick(host.tick())?;
        int_ranges.push(IntV3TickRangeHop {
            liquidity: host.liquidity(),
            sqrt_price_x96: host.sqrt_price_x96(),
            sqrt_price_lower_x96: tick_sqrt,
            sqrt_price_upper_x96: tick_sqrt,
            gamma_numer,
            fee_denom,
            zero_for_one,
            word_boundary_prices: Vec::new(),
        });
        exits.push(leading_exit_kind);
    }

    for (i, r) in use_ranges.iter().enumerate() {
        let sqrt_price_x96 = int_range_entry_sqrt_price(
            i,
            has_leading_current_segment,
            zero_for_one,
            host.sqrt_price_x96(),
            host.tick(),
            use_ranges,
        )?;
        let range_liquidity = int_range_liquidity(i, base_liquidity, zero_for_one, use_ranges);

        int_ranges.push(IntV3TickRangeHop {
            liquidity: range_liquidity,
            sqrt_price_x96,
            sqrt_price_lower_x96: r.sqrt_price_lower,
            sqrt_price_upper_x96: r.sqrt_price_upper,
            gamma_numer,
            fee_denom,
            zero_for_one,
            word_boundary_prices: word_boundary_prices(r)?,
        });
        exits.push(r.exit_kind);
    }

    IntV3TickRangeSequence::with_exits(int_ranges, exits).ok()
}

/// Entry sqrt price for computed range `i` of an integer V3 walk.
///
/// Range 0 enters at sqrt(currentTick) when a leading current-tick segment
/// was modeled (the leading hop already covers [current, sqrt(currentTick)]);
/// otherwise it enters at the pool's current sqrt price. Later ranges enter
/// at the previous range's EXIT boundary — the lower bound on a descending
/// (`zero_for_one`) walk, the upper bound on an ascending one — which is the
/// range's own near bound, the price `IntV3TickRangeSequence::compute_crossing`
/// hands the ending range. Reading the other neighbour instead stores the
/// previous range's ENTRY, so `max_gross_input_in_range` /
/// `to_int_hop_state` on a raw range would span two ranges.
fn sqrt_ratio_for_tick(tick: i32) -> Option<U256> {
    get_sqrt_ratio_at_tick_internal(tick).ok().map(U256::from)
}

fn int_range_entry_sqrt_price(
    i: usize,
    has_leading_current_segment: bool,
    zero_for_one: bool,
    current_sqrt_price_x96: U256,
    current_tick: i32,
    use_ranges: &[V3TickRangeForSolver],
) -> Option<U256> {
    if i == 0 {
        if has_leading_current_segment {
            // leading hop already starts at current; this first computed
            // range enters at sqrt(currentTick)
            sqrt_ratio_for_tick(current_tick)
        } else {
            Some(current_sqrt_price_x96)
        }
    } else if zero_for_one {
        Some(use_ranges[i - 1].sqrt_price_lower)
    } else {
        Some(use_ranges[i - 1].sqrt_price_upper)
    }
}

/// Stored-liquidity-adjusted liquidity of computed range `i`.
///
/// Range 0 carries the leading-segment-corrected base liquidity; each later
/// range applies every prior range's boundary net in swap order, flooring
/// negative results at zero.
fn int_range_liquidity(
    i: usize,
    base_liquidity: i128,
    zero_for_one: bool,
    use_ranges: &[V3TickRangeForSolver],
) -> u128 {
    if i == 0 {
        if base_liquidity < 0 {
            0
        } else {
            base_liquidity.cast_unsigned()
        }
    } else {
        let mut l = base_liquidity;
        for prev_range in &use_ranges[..i] {
            let net = prev_range.liquidity_net;
            if zero_for_one {
                l -= net;
            } else {
                l += net;
            }
        }
        if l.is_negative() {
            0u128
        } else {
            l.cast_unsigned()
        }
    }
}

/// Convert the interior word-boundary ticks `compute_tick_ranges` collapsed
/// out of this range into sqrt prices (swap order) so the solver's
/// `compute_crossing` / `simulate_v3_range_swap` can re-walk them per
/// boundary, restoring the per-step `computeSwapStep` flooring.
fn word_boundary_prices(r: &V3TickRangeForSolver) -> Option<Vec<U256>> {
    r.interior_boundaries
        .iter()
        .map(|&t| sqrt_ratio_for_tick(t))
        .collect()
}

/// The merged walk-verb test suite (ADR-080 D4) — the former V3/V4 twin
/// batteries, converged at this module's interface.
#[cfg(test)]
mod tests;
