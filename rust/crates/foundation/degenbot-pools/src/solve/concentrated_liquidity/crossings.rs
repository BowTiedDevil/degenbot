use std::sync::Arc;

use alloy::primitives::U256;

use super::active_set::{landed_any_above, simulate_walk_path_into, PieceView, WalkPathOutcome};
use super::tally::WalkTally;
use super::word_profile::{word_profile_min_input_for_output, ConcentratedLiquidityWordProfile};
use super::{
    ConcentratedLiquidityCrossingTable, ConcentratedLiquidityProfileTable, IntTickRangeCrossing,
    IntV3TickRangeSequence,
};
use crate::solve::runtime::SolveRuntimeConfig;

/// Smallest input into this concentrated liquidity hop, while it lands exactly in the crossing's
/// ending range, whose realized output is >= `w`. `None` when `w` exceeds
/// the landing's capacity.
pub(super) fn concentrated_liquidity_hop_min_input_for_output(
    crossing: &IntTickRangeCrossing,
    profile: Option<&ConcentratedLiquidityWordProfile>,
    w: U256,
    tally: &mut WalkTally,
) -> Option<U256> {
    if w <= crossing.crossing_output {
        return Some(crossing.crossing_gross_input);
    }
    let w_ending = w - crossing.crossing_output;
    // Profiles are byte-equivalent to the linear `simulate_v3_range_swap`
    // walk, so the inversion routes through the profile tables.
    let r = if let Some(p) = profile {
        word_profile_min_input_for_output(p, w_ending)?
    } else {
        let built = ConcentratedLiquidityWordProfile::build(&crossing.ending_range, tally)?;
        word_profile_min_input_for_output(&built, w_ending)?
    };
    crossing.crossing_gross_input.checked_add(r)
}

/// The predicted first-above input for tuple `ks`: the minimum over concentrated liquidity hops
/// of the nested exact-out inversion — hop `i`'s next-boundary gross demand
/// `T_i` propagated upstream through each hop's `min-input-for-output`
/// (each within its current landing, guarded by the next-boundary gross so
/// a preempted upstream exit skips the candidate). `None` = terminal piece
/// (no hop bounds the region).
///
/// The inversion routes through each hop's `min-input-for-output` tables;
/// `WalkEventCensus` records how often it agrees with the bisection ground
/// truth on captured states.
pub(super) fn walk_event_first_above_predicted(
    hops: &[PieceView],
    ks: &[usize],
    tally: &mut WalkTally,
) -> Option<U256> {
    let p_t0 = std::time::Instant::now();
    let out = walk_event_first_above_predicted_inner(hops, ks, tally);
    tally.add_pred_ns(u64::try_from(p_t0.elapsed().as_nanos()).unwrap_or(u64::MAX));
    out
}

fn walk_event_first_above_predicted_inner(
    hops: &[PieceView],
    ks: &[usize],
    tally: &mut WalkTally,
) -> Option<U256> {
    let mut best: Option<U256> = None;
    for i in 0..hops.len() {
        let Some(mut demand) = hops[i].next_boundary_gross(ks[i]) else {
            continue;
        };
        if demand.is_zero() {
            // Zero-cost boundary: the tuple is already exceeded at x = 0.
            return Some(U256::ZERO);
        }
        let mut reachable = true;
        for h in (0..i).rev() {
            if demand.is_zero() {
                break;
            }
            let Some(z) = hops[h].min_input_for_output(ks[h], demand, tally) else {
                reachable = false;
                break;
            };
            demand = z;
        }
        if reachable {
            best = Some(best.map_or(demand, |b| b.min(demand)));
        }
    }
    best
}

pub(super) fn landed_ending_range_index(
    crossings: &[IntTickRangeCrossing],
    available: U256,
) -> usize {
    debug_assert!(!crossings.is_empty());
    debug_assert!(crossings[0].crossing_gross_input.is_zero());
    crossings.partition_point(|c| c.crossing_gross_input <= available) - 1
}

/// First input of the tuple-`ks` window: the smallest `x` whose landed tuple
/// is componentwise ≥ `ks` (0 when `ks` is all zeros).
///
/// `landed(x)` is componentwise non-decreasing in `x`, so the predicate is
/// monotone and bisection is sound.
pub(super) fn piece_window_left_edge(
    hops: &[PieceView],
    ks: &[usize],
    hint: U256,
    tally: &mut WalkTally,
) -> Option<U256> {
    if ks.iter().all(|&k| k == 0) {
        return Some(U256::ZERO);
    }
    // Predicate: every landed component ≥ ks. lo = 0 is false (landed(0) is
    // all-zeros and ks has a positive component).
    let mut lo = U256::ZERO;
    let mut hi = hint.max(U256::ONE);
    let mut outcome = WalkPathOutcome::default();
    let mut confirmed = false;
    for _ in 0..256 {
        tally.bump_left_edge_sims(1);
        simulate_walk_path_into(hi, hops, tally, &mut outcome);
        if !outcome.landed.iter().zip(ks.iter()).any(|(a, &b)| *a < b) {
            confirmed = true;
            break; // predicate true
        }
        lo = hi;
        hi = match hi.checked_mul(U256::from(2u64)) {
            Some(v) => v,
            None => break, // domain edge: predicate never became true
        };
    }
    if !confirmed {
        return None; // unbounded/exhausted bracket, never a fabricated edge
    }
    // Bisect [lo (predicate false), hi (predicate true)] to a ≤64 bracket,
    // then scan for the exact first in-window input.
    while hi.saturating_sub(lo) > U256::from(64u64) {
        let mid = lo + (hi - lo) / U256::from(2u64);
        tally.bump_left_edge_sims(1);
        simulate_walk_path_into(mid, hops, tally, &mut outcome);
        if outcome.landed.iter().zip(ks.iter()).any(|(a, &b)| *a < b) {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    let mut x = lo + U256::from(1u64);
    while x < hi {
        tally.bump_left_edge_sims(1);
        simulate_walk_path_into(x, hops, tally, &mut outcome);
        if !outcome.landed.iter().zip(ks.iter()).any(|(a, &b)| *a < b) {
            return Some(x);
        }
        x += U256::from(1u64);
    }
    Some(hi)
}

/// Last input of the `≤ ks` region: the largest `x` whose landed tuple is
/// componentwise ≤ `ks`. Returns `None` when the region is unbounded (no hop
/// crosses any further — the piece is terminal).
///
/// Sound by the same monotonicity argument as [`piece_window_left_edge`].
pub(super) fn piece_window_right_edge(
    hops: &[PieceView],
    ks: &[usize],
    hint: U256,
    tally: &mut WalkTally,
) -> Option<U256> {
    piece_window_right_edge_seeded(hops, ks, hint, None, None, tally).0
}

pub(super) fn piece_window_right_edge_evented(
    hops: &[PieceView],
    ks: &[usize],
    hint: U256,
    lo_seed: Option<U256>,
    hi_seed: Option<U256>,
    cfg: &SolveRuntimeConfig,
    tally: &mut WalkTally,
) -> (Option<U256>, U256) {
    // Rollout gate: the runtime config's stance forces the legacy grow +
    // bisection (A/B toggle; packed by the owner at construction).
    if cfg.event_solver_legacy {
        return piece_window_right_edge_seeded(hops, ks, hint, lo_seed, hi_seed, tally);
    }
    if let Some(pa) = walk_event_first_above_predicted(hops, ks, tally) {
        let mut outcome = WalkPathOutcome::default();
        let usable = !pa.is_zero() && {
            simulate_walk_path_into(pa, hops, tally, &mut outcome);
            landed_any_above(&outcome.landed, ks)
        };
        if usable {
            simulate_walk_path_into(pa - U256::ONE, hops, tally, &mut outcome);
            tally.bump_right_edge_sims(2);
            if !landed_any_above(&outcome.landed, ks) {
                tally.bump_event_solver_ok(1);
                return (Some(pa - U256::ONE), pa);
            }
        }
    }
    tally.bump_event_solver_fallbacks(1);
    piece_window_right_edge_seeded(hops, ks, hint, lo_seed, hi_seed, tally)
}

/// [`piece_window_right_edge`] with warm-started bisection brackets.
///
/// Consecutive walked pieces advance `ks` componentwise and `landed(x)` is
/// componentwise non-decreasing in x, so the previous piece's right edge is
/// always a lower-bound seed for the next piece's edge — no probe needed.
/// The hi seed is the previous bisection's tight confirmed-above bound
/// (<= edge + 4 wei); the first probe of the grow loop doubles as its
/// validation (a stale seed simple falls into the standard grow loop from
/// there, never below the cold-path starting hi). Returns `(edge, hi_to_reuse)`
/// where `hi_to_reuse` is the final confirmed-above bound — the caller feeds
/// it back on the next piece.
fn piece_window_right_edge_seeded(
    hops: &[PieceView],
    ks: &[usize],
    hint: U256,
    lo_seed: Option<U256>,
    hi_seed: Option<U256>,
    tally: &mut WalkTally,
) -> (Option<U256>, U256) {
    let mut lo = U256::ZERO; // landed(0) = all zeros ≤ ks for any ks
    let mut hi = hint.max(U256::ONE);
    let mut confirmed = false;
    let mut outcome = WalkPathOutcome::default();

    // Lo warm start needs NO probe: ks advances componentwise between
    // consecutive pieces and landed(x) is componentwise non-decreasing in x,
    // so the previous piece's edge always lands ≤ the current ks. The seeded
    // lo can only be invalid if ks went DOWNWARD, which the walk never does
    // (landing scans return strictly-forward tuples; a jump tuple replaces ks
    // with its own landing, still ≥ landed(xr_prev)).
    if let Some(lseed) = lo_seed.filter(|s| !s.is_zero()) {
        lo = lseed;
    }
    // Hi seed is the previous bisection's tight confirmed-above bound
    // (≤ edge + 4): cold-quality lower bound so a stale seed cannot make
    // the grow loop start lower than the cold path would.
    if let Some(hseed) = hi_seed {
        hi = hseed.max(hint.max(U256::ONE));
    }
    for _ in 0..256 {
        tally.bump_right_edge_sims(1);
        simulate_walk_path_into(hi, hops, tally, &mut outcome);
        if landed_any_above(&outcome.landed, ks) {
            confirmed = true;
            break;
        }
        lo = hi;
        hi = match hi.checked_mul(U256::from(2u64)) {
            Some(v) => v,
            None => break,
        };
    }
    if !confirmed {
        return (None, hi); // unbounded region — terminal piece
    }
    // Bisect to a ≤4 bracket: lo is the largest known ≤ ks input.
    while hi.saturating_sub(lo) > U256::from(4u64) {
        let mid = lo + (hi - lo) / U256::from(2u64);
        tally.bump_right_edge_sims(1);
        simulate_walk_path_into(mid, hops, tally, &mut outcome);
        if landed_any_above(&outcome.landed, ks) {
            hi = mid;
        } else {
            lo = mid;
        }
    }
    (Some(lo), hi)
}

/// Pre-compute the crossing data for every ending-range index of a concentrated liquidity
/// sequence.
#[hotpath::measure(label = "concentrated_liquidity_solve.build_crossing_table")]
pub(super) fn build_crossing_table(seq: &IntV3TickRangeSequence) -> Vec<IntTickRangeCrossing> {
    // O(N) single pass via `crossings()`; byte-identical results (proven by
    // `crossings_matches_per_k_compute_crossing`).
    seq.crossings()
}

/// EVERY nonzero-liquidity range carries a profile (empty-boundary ranges
/// degenerate to one constant terminal step). Per-sim walk cost dominated live heavy
/// paths (7-17k word steps/path in release replay); profile queries collapse
/// each sim to a partition search against cumulative constants + ONE live
/// landing step, and full landings return constants with zero wide math.
/// Build is O(K) once per (pool, direction) per state resolve. When a range
/// reaches this many word boundaries the walk records it in
/// `WalkStats::max_dense_words`.
pub const DENSE_OBSERVE_THRESHOLD: usize = 64;

/// Precomputed forward word-boundary profiles, parallel to `crossings`. A dense
/// range re-walks the same word-boundary prefix on nearly every one of a path's
/// ~`sims` evaluations, so we precompute its forward profile once; a light range
/// stays `None` (linear walk, zero build overhead). Each dense range's profile is
/// `Arc`-backed so it is shared - not re-cloned - across every path that reuses
/// it (the hop-projection memoization).
#[hotpath::measure(label = "concentrated_liquidity_solve.build_word_profiles")]
pub(super) fn build_word_profiles(
    crossings: &[IntTickRangeCrossing],
    tally: &mut WalkTally,
) -> Vec<Option<Arc<ConcentratedLiquidityWordProfile>>> {
    for c in crossings {
        let n = c.ending_range.word_boundary_prices.len();
        tally.observe_max_dense_words(n);
    }
    crossings
        .iter()
        .map(|c| ConcentratedLiquidityWordProfile::build(&c.ending_range, tally).map(Arc::new))
        .collect()
}

/// Cache-less crossing data for a concentrated liquidity sequence (every ending-range index).
/// The projection wraps this in an `Arc` and stores it on the resolved hop so
/// the same table is shared across every path reusing the pool.
#[must_use]
pub fn build_concentrated_liquidity_crossing_table(
    seq: &IntV3TickRangeSequence,
) -> Vec<IntTickRangeCrossing> {
    build_crossing_table(seq)
}

/// Cache-less dense-range profiles for a concentrated liquidity sequence (offline replays and the
/// direct `solve_concentrated_liquidity_piecewise` path, which build per call). Result is parallel to
/// `seq.ranges`: `Some` for every ending range that carries word-boundary prices (a hop whose
/// `liquidity` is zero or whose range spans no word boundary gets `None`).
#[must_use]
pub fn build_concentrated_liquidity_word_profiles(
    seq: &IntV3TickRangeSequence,
) -> ConcentratedLiquidityProfileTable {
    // Offline table build: the dense-max observation lands in a throwaway
    // accumulator (the per-solve tally of the walk that later consumes these
    // profiles carries the real one).
    let mut tally = WalkTally::default();
    build_word_profiles(&build_crossing_table(seq), &mut tally)
}

/// Dense-range profiles derived from an already-built crossing table. The
/// projection builds crossings once and feeds them here so the O(n²) crossing
/// table is not rebuilt a second time just to derive word profiles.
#[must_use]
pub fn build_concentrated_liquidity_word_profiles_from_crossings(
    crossings: &[IntTickRangeCrossing],
) -> ConcentratedLiquidityProfileTable {
    let mut tally = WalkTally::default();
    build_word_profiles(crossings, &mut tally)
}

/// Build a `PieceView` for one concentrated liquidity
/// sequence - the single place a concentrated liquidity walk hop is assembled. `crossings`/`profiles`
/// are precomputed projection tables (Arc-shared through the hop memoization),
/// cloned in O(1); `None` builds that table here.
#[hotpath::measure(label = "concentrated_liquidity_solve.concentrated_liquidity_walk_hop")]
pub(super) fn concentrated_liquidity_walk_hop_cached<'a>(
    seq: &'a IntV3TickRangeSequence,
    crossings: Option<&Arc<ConcentratedLiquidityCrossingTable>>,
    profiles: Option<&Arc<ConcentratedLiquidityProfileTable>>,
) -> PieceView<'a> {
    let crossings = match crossings {
        Some(c) => Arc::clone(c),
        None => Arc::new(build_crossing_table(seq)),
    };
    let profiles = if let Some(p) = profiles {
        Arc::clone(p)
    } else {
        let mut tally = WalkTally::default();
        Arc::new(build_word_profiles(&crossings, &mut tally))
    };
    PieceView::concentrated_liquidity(seq, crossings, profiles)
}

/// Cache-less variant of [`concentrated_liquidity_walk_hop_cached`] for test callers that only
/// have a sequence (builds both tables per call).
#[cfg(test)]
pub(super) fn concentrated_liquidity_walk_hop<'a>(
    seq: &'a IntV3TickRangeSequence,
    profiles: Option<&Arc<ConcentratedLiquidityProfileTable>>,
) -> PieceView<'a> {
    concentrated_liquidity_walk_hop_cached(seq, None, profiles)
}

#[cfg(test)]
mod tests {
    use super::*;
    use degenbot_math::v2::IntHopState;

    #[test]
    fn left_edge_returns_none_when_bracket_never_confirms() {
        let hop = IntHopState::new(
            U256::from(1_000_000u64),
            U256::from(1_000_000u64),
            997,
            1_000,
        );
        let hops = [PieceView::constant_product(&hop)];
        let mut tally = WalkTally::default();
        assert_eq!(
            piece_window_left_edge(&hops, &[1], U256::from(1u64), &mut tally),
            None,
            "an unconfirmed bracket is unbounded, never a fabricated left edge"
        );
        assert_eq!(
            piece_window_left_edge(&hops, &[0], U256::from(1u64), &mut tally),
            Some(U256::ZERO)
        );
    }
}
