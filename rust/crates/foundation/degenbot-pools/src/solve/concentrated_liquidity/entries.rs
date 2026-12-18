use degenbot_math::v2::IntHopState;

use super::active_set::{solve_active_set_path, PieceView, WalkOutcome, WalkRefusal};
use super::crossings::{
    build_concentrated_liquidity_crossing_table,
    build_concentrated_liquidity_word_profiles_from_crossings,
    concentrated_liquidity_walk_hop_cached,
};
use super::memo::{walk_views_fingerprint, MemoProbe, WalkMemo};
use super::tally::WalkTelemetry;
use super::window::RefineBound;
use super::{
    ConcentratedLiquidityCrossingTable, ConcentratedLiquidityProfileTable, IntV3TickRangeSequence,
};
use crate::solve::runtime::SolveRuntimeConfig;

/// One concentrated liquidity hop's DERIVATION value: the tick-range sequence it was derived from,
/// paired with the crossing table + word profiles built from that sequence,
/// built ONCE per (pool, direction) by the projection.
///
/// This is the projection-carried shape `ResolvedHop::V3`/`V4` carries (see
/// `mixed::ResolvedHop`) AND the solve entries' intake: the sequence and its
/// tables travel as one value, so the pairing the deleted gate defended is
/// structural — and that structural pairing is this value's whole point.
#[derive(Clone, Debug)]
pub struct PreparedConcentratedLiquidityHop {
    /// The tick-range sequence these tables were derived from, `Arc`-shared
    /// across every path reusing the projection.
    pub int_seq: std::sync::Arc<IntV3TickRangeSequence>,
    /// The per-ending-range crossing table ([`build_concentrated_liquidity_crossing_table`]).
    pub crossings: std::sync::Arc<ConcentratedLiquidityCrossingTable>,
    /// The dense-range word-boundary profiles, derived from `crossings` (the
    /// fused-epoch winner: ONE crossing build derives both artifacts).
    pub profiles: std::sync::Arc<ConcentratedLiquidityProfileTable>,
}

impl PreparedConcentratedLiquidityHop {
    /// Derive the crossing table + word profiles from `int_seq` — the
    /// projection's construction.
    ///
    /// The crossing table is built directly and the word profiles derived from
    /// that same table (not rebuilt from the sequence), so the O(n²) crossing
    /// build runs exactly once per (pool, direction).
    #[must_use]
    pub fn derive(int_seq: std::sync::Arc<IntV3TickRangeSequence>) -> Self {
        let crossings = std::sync::Arc::new(build_concentrated_liquidity_crossing_table(&int_seq));
        let profiles = std::sync::Arc::new(
            build_concentrated_liquidity_word_profiles_from_crossings(&crossings),
        );
        Self {
            int_seq,
            crossings,
            profiles,
        }
    }

    /// Wrap an already-built sequence + tables (offline/replay callers that
    /// build the tables themselves).
    #[must_use]
    pub fn from_parts(
        int_seq: std::sync::Arc<IntV3TickRangeSequence>,
        crossings: std::sync::Arc<ConcentratedLiquidityCrossingTable>,
        profiles: std::sync::Arc<ConcentratedLiquidityProfileTable>,
    ) -> Self {
        Self {
            int_seq,
            crossings,
            profiles,
        }
    }
}

/// One hop of a mixed V2+concentrated liquidity path as the walk consumes it — the mixed entry's
/// WHOLE intake, one borrowed view per position: either a V2 constant-product
/// state or the projection's prepared concentrated liquidity hop. One slice of these makes the
/// positional pairing (which position is which family, and where the prepared
/// tables live) structural, so the parallel positional slices and the
/// per-solve table rebuild they forced are gone.
#[derive(Clone, Copy)]
pub enum MixedHopView<'a> {
    /// V2 constant-product hop: the walk borrows the resolved state.
    V2(&'a IntHopState),
    /// concentrated liquidity hop: the projection's [`PreparedConcentratedLiquidityHop`] derivation value.
    ConcentratedLiquidity(&'a PreparedConcentratedLiquidityHop),
}

impl<'a> MixedHopView<'a> {
    /// This hop's walk [`PieceView`]: V2 borrows the state; concentrated liquidity O(1)-clones the
    /// projection's `Arc` tables (nothing is derived or rebuilt per solve).
    fn piece_view(self) -> PieceView<'a> {
        match self {
            Self::V2(state) => PieceView::constant_product(state),
            Self::ConcentratedLiquidity(prepared) => concentrated_liquidity_walk_hop_cached(
                prepared.int_seq.as_ref(),
                Some(&prepared.crossings),
                Some(&prepared.profiles),
            ),
        }
    }
}

/// Shared memo replay arm for both solve entries: probe the cross-block
/// composition memo at the caller's exact-key `fp` (each entry computes and
/// documents its own fingerprint). `Some` means a `Hit` or `Negative`
/// answered the probe and the caller returns the outcome as-is, skipping the
/// walk; `None` (`Miss`) falls through to hop assembly + solve +
/// [`memo_commit`].
fn memo_replay(memo: &WalkMemo, fp: u128) -> Option<WalkOutcome> {
    match memo.probe(fp) {
        MemoProbe::Hit(hit) => Some(WalkOutcome::from_result(Some(hit))),
        // Cached negative: this composition already walked to None under
        // identical inputs (exact-key soundness documented at the Negative
        // arm in memo.rs). Skip the inner solve, note_cost, and store — the
        // negative is already stored.
        MemoProbe::Negative => Some(WalkOutcome::none()),
        MemoProbe::Miss => None,
    }
}

/// Shared memo commit arm for both solve entries: charge the walk's cost
/// against the memo slot and store the outcome's result (`None` included —
/// that is what turns a later identical probe into a cached negative).
fn memo_commit(memo: &WalkMemo, fp: u128, outcome: &WalkOutcome) {
    memo.note_cost(fp, outcome.stats.sims as u64);
    if outcome.refusal.is_none() {
        memo.store(fp, outcome.result.as_ref());
    }
}

/// Convenience for callers that only have sequences (tests, examples,
/// golden-reference harnesses): derives each hop's [`PreparedConcentratedLiquidityHop`] per call
/// (cost is the caller's) and runs the entry with no memo and no telemetry
/// collector (both ride in as `None`).
#[must_use]
pub fn derive_and_solve_concentrated_liquidity_piecewise(
    sequences: &[&IntV3TickRangeSequence],
    cfg: &SolveRuntimeConfig,
) -> WalkOutcome {
    let prepared: Vec<PreparedConcentratedLiquidityHop> = sequences
        .iter()
        .map(|s| {
            PreparedConcentratedLiquidityHop::derive(std::sync::Arc::new(
                IntV3TickRangeSequence::clone(s),
            ))
        })
        .collect();
    solve_concentrated_liquidity_piecewise(&prepared, None, None, cfg, None)
}

/// The all-concentrated-liquidity intake convenience: the projection's prepared hops plus the
/// caller's engine-owned cross-block memo handle, forwarded to the ONE solve
/// body ([`solve_piecewise`]) over borrowed [`MixedHopView::ConcentratedLiquidity`] views.
/// This is an intake shape, not a second solve body — the memo fold, hop
/// assembly, and walk are the unified entry's — and its contract matches the
/// unified entry's exactly (a path shorter than two hops is refused).
///
/// `prepared[k]` IS the hop — the tick-range sequence it was derived from plus
/// the crossing table and word profiles built from it (built once per
/// `(pool, direction)` in `HopProjectionCache`, shared via `Arc` across paths)
/// — so the table source and the tables travel as one value and no positional
/// re-derivation is needed.
///
/// Memo keys are the unified entry's: a concentrated-liquidity-only composition folds through
/// the one composition key like every other composition (the key values are
/// transient in-memory memo keys; the all-concentrated-liquidity-only key this replaces was
/// retired with the duplicated solve body).
#[must_use]
#[hotpath::measure(label = "concentrated_liquidity_solve.int_solve_concentrated_liquidity_path")]
pub fn solve_concentrated_liquidity_piecewise(
    prepared: &[PreparedConcentratedLiquidityHop],
    memo: Option<&WalkMemo>,
    tele: Option<&WalkTelemetry>,
    cfg: &SolveRuntimeConfig,
    // Kernel-side refine-window data: the concentrated liquidity family module translates the
    // envelope's composed bound lines into [`RefineBound`]s at the seam, so no
    // envelope type reaches into the kernel.
    env: Option<&[RefineBound]>,
) -> WalkOutcome {
    let hops: Vec<MixedHopView<'_>> = prepared
        .iter()
        .map(MixedHopView::ConcentratedLiquidity)
        .collect();
    solve_piecewise(&hops, memo, tele, cfg, env)
}

// ---------------------------------------------------------------------------
// Integer V3 Exact Solver
// ---------------------------------------------------------------------------

/// Solve an N-hop mixed V2 + concentrated liquidity (V3/V4) arbitrage path with the active-set
/// piecewise Möbius walk (replaces the capped mixed-radix
/// enumeration over concentrated liquidity ending ranges — there is no tuple budget any more).
///
/// `hops` is ONE borrowed [`MixedHopView`] per position — `V2(&IntHopState)`
/// for a constant-product position, `ConcentratedLiquidity(&PreparedConcentratedLiquidityHop)` for a prepared concentrated liquidity
/// hop — so which family each position carries, and where the prepared
/// tables live, are structural rather than positional. Offline/replay callers
/// that only hold sequences derive a [`PreparedConcentratedLiquidityHop`] per hop (their cost).
///
/// Returns `(optimal_input, profit, hop_outputs)` or `None` if not profitable.
///
/// THE solve entry — the ONE solve body for every walkable composition
/// (all-concentrated-liquidity, V2+concentrated liquidity mixed, pure-V2). `memo` (mirroring [`solve_concentrated_liquidity_piecewise`]
/// position-for-position) is the caller's engine-owned cross-block
/// composition memo: the entry probes by `walk_mixed_path_fingerprint`
/// BEFORE hop assembly — the key needs only the hop states, sequences, and
/// order, so a cached `Hit` replays the solution and a cached `Negative`
/// skips the walk, `note_cost`, and store without paying for assembly; a
/// `Miss` falls through to hop assembly + solve + `note_cost` + `store`.
/// Pure-V2 compositions (no concentrated liquidity hops at all) route through this entry from
/// `mixed::solve` too, so they gain memo coverage here as well. (The
/// per-concentrated-liquidity-hop table source gate this entry once ran is gone: the projection
/// hands each hop a prepared value paired with its own sequence, so the
/// pairing is structural and no table is rebuilt per solve.)
#[must_use]
#[hotpath::measure(label = "concentrated_liquidity_solve.exact_solve_mixed_path_n")]
pub fn solve_piecewise(
    hops: &[MixedHopView<'_>],
    memo: Option<&WalkMemo>,
    tele: Option<&WalkTelemetry>,
    cfg: &SolveRuntimeConfig,
    env: Option<&[RefineBound]>,
) -> WalkOutcome {
    if hops.len() < 2 {
        return WalkOutcome::refused(WalkRefusal::TooShort);
    }

    // Cross-block composition memo: the fingerprint is the exact correctness
    // key (the tables are pure derivations of the hop states), so an
    // identical key cannot carry a stale result. The probe runs BEFORE hop
    // assembly — the key needs only the hop states, sequences, and order, so
    // a `Hit` or `Negative` returns without paying the `PieceView` builds.
    // `None` memo = disabled run never pays the fingerprint or the lock.
    let mut commit = None;
    if let Some(memo) = memo {
        if memo.active() {
            // The key folds straight off the views — no intermediate vectors,
            // no state clones; the capture-schema fold over Option slots is
            // the memo module's other front door over the same position core.
            let fp = walk_views_fingerprint(hops);
            if let Some(outcome) = memo_replay(memo, fp) {
                return outcome;
            }
            commit = Some((memo, fp));
        }
    }

    // Hop assembly, after the memo probe: each view becomes its `PieceView`
    // (V2 borrows the state; concentrated liquidity O(1)-clones the projection's `Arc` tables, so
    // nothing is derived or rebuilt per solve). Constant-product hop state is
    // validated here so a degenerate projection is refused, never priced as a
    // zero-profit path.
    let mut pieces = Vec::with_capacity(hops.len());
    for hop in hops {
        if let MixedHopView::V2(state) = hop {
            if state.validate().is_err() {
                return WalkOutcome::refused(WalkRefusal::InvalidConstantProductHop);
            }
        }
        pieces.push(hop.piece_view());
    }

    let outcome = solve_active_set_path(&pieces, cfg, env, tele);
    if let Some((memo, fp)) = commit {
        memo_commit(memo, fp, &outcome);
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::U256;

    #[test]
    fn degenerate_constant_product_hop_is_refused_at_projection() {
        let good = IntHopState::new(
            U256::from(1_000_000u64),
            U256::from(1_000_000u64),
            997,
            1_000,
        );
        let bad = IntHopState::new(U256::ZERO, U256::from(1_000_000u64), 997, 1_000);
        let hops = [MixedHopView::V2(&good), MixedHopView::V2(&bad)];
        let cfg = SolveRuntimeConfig::default();
        let outcome = solve_piecewise(&hops, None, None, &cfg, None);
        assert_eq!(
            outcome.refusal,
            Some(WalkRefusal::InvalidConstantProductHop),
            "a degenerate V2 hop must refuse at projection, not price as zero profit"
        );
    }
}
