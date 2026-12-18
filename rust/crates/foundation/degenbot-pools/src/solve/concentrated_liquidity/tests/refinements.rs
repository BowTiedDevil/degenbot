//! Refinement and bound-stance measurements with behavioral invariants.
//!
//! Contains soundness invariants (the envelope never under-cuts the oracle,
//! the walker tracks a dense scan, and stance changes preserve the argmax)
//! plus comparison tables for model-anchor refinement, mass-weighted tangent
//! sampling, envelope-pruned windows, and the event solver.
#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::similar_names,
    clippy::print_stdout,
    clippy::cast_lossless,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::map_unwrap_or,
    clippy::match_wildcard_for_single_variants,
    clippy::uninlined_format_args
)]

use std::borrow::Cow;

use crate::state::int_v3_hop::{IntV3TickRangeHop, IntV3TickRangeSequence};
use alloy::primitives::U256;
use degenbot_math::concentrated_liquidity::swap_math::compute_swap_step_v3;
use degenbot_math::concentrated_liquidity::tick_math::get_sqrt_ratio_at_tick_internal;
use degenbot_math::v2::IntHopState;

use crate::families::concentrated_liquidity::solve::{refine_bounds, ConcentratedLiquidityHop};
use crate::solve::concentrated_liquidity::{
    build_concentrated_liquidity_crossing_table, derive_and_solve_concentrated_liquidity_piecewise,
    solve_concentrated_liquidity_piecewise, solve_piecewise, ConcentratedLiquidityPathSim,
    MixedHopView,
};
use crate::solve::gate::{
    path_bound_lines, path_output_bound_at, path_profit_bound, GateDeps, HopMath,
};
use crate::solve::runtime::{AnchorSweep, SolveRuntimeConfig};

// ---------------------------------------------------------------- helpers --

fn sp_at(tick: i32) -> U256 {
    U256::from(get_sqrt_ratio_at_tick_internal(tick).expect("tick within V3 bounds"))
}

#[test]
#[should_panic(expected = "tick within V3 bounds")]
fn sp_at_rejects_out_of_bounds_tick_instead_of_zero_price() {
    let _ = sp_at(i32::MAX);
}

fn rng_next(state: &mut u64) -> u64 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    *state
}

fn liq_from(r: u64) -> u128 {
    10_000_000_000_000u128 * (1 + (r % 64) as u128)
}

fn local_seq(
    anchor_tick: i32,
    step: i32,
    zfo: bool,
    liquidities: &[u128],
    gamma_numer: u64,
) -> IntV3TickRangeSequence {
    let ranges: Vec<IntV3TickRangeHop> = liquidities
        .iter()
        .enumerate()
        .map(|(i, &liquidity)| {
            let i = i32::try_from(i).unwrap();
            let (tick_lo, tick_hi) = if zfo {
                (anchor_tick - (i + 1) * step, anchor_tick - i * step)
            } else {
                (anchor_tick + i * step, anchor_tick + (i + 1) * step)
            };
            let sqrt_price_x96 = if i == 0 {
                sp_at(anchor_tick)
            } else if zfo {
                sp_at(anchor_tick - i * step)
            } else {
                sp_at(anchor_tick + i * step)
            };
            IntV3TickRangeHop {
                liquidity,
                sqrt_price_x96,
                sqrt_price_lower_x96: sp_at(tick_lo),
                sqrt_price_upper_x96: sp_at(tick_hi),
                gamma_numer,
                fee_denom: 1_000_000,
                zero_for_one: zfo,
                word_boundary_prices: Vec::new(),
            }
        })
        .collect();
    IntV3TickRangeSequence::new(ranges).unwrap()
}

fn v2_hop(r_in_tokens: u128, r_out_tokens: u128) -> IntHopState {
    IntHopState::new(
        U256::from(r_in_tokens) * U256::from(1_000u128),
        U256::from(r_out_tokens) * U256::from(1_000u128),
        997,
        1000,
    )
}

/// Independent oracle: exact-in walk over one sequence's ranges.
fn walk_v3_seq(seq: &IntV3TickRangeSequence, x: U256) -> Option<U256> {
    let mut remaining = x;
    let mut out = U256::ZERO;
    for r in &seq.ranges {
        if remaining.is_zero() {
            break;
        }
        let exit = if r.zero_for_one {
            r.sqrt_price_lower_x96
        } else {
            r.sqrt_price_upper_x96
        };
        let fee = U256::from(r.fee_denom.saturating_sub(r.gamma_numer));
        let liq = i128::try_from(r.liquidity).ok()?;
        let rem = alloy::primitives::I256::try_from(remaining).ok()?;
        let step = compute_swap_step_v3(r.sqrt_price_x96, exit, liq, rem, fee).ok()?;
        out = out.checked_add(step.amount_out)?;
        let consumed = step.amount_in.saturating_add(step.fee_amount);
        remaining = remaining.checked_sub(consumed)?;
        if r.sqrt_price_x96 == exit {
            break;
        }
    }
    Some(out)
}

fn chain_oracle(seqs: &[&IntV3TickRangeSequence], x: U256) -> Option<U256> {
    let mut y = x;
    for s in seqs {
        y = walk_v3_seq(s, y)?;
    }
    Some(y)
}

fn dense_scan_profit(seqs: &[&IntV3TickRangeSequence], cap: U256) -> U256 {
    let mut best = U256::ZERO;
    for i in 0..=2048u64 {
        let x = cap * U256::from(i) / U256::from(2048u64);
        if let Some(output) = chain_oracle(seqs, x) {
            if output > x {
                best = best.max(output - x);
            }
        }
    }
    best
}

/// The documented profit-ε allowance: at most 10 ppm of the dense scan's best
/// profit, with no additive wei floor.
fn profit_epsilon(scan_best: U256) -> U256 {
    scan_best / U256::from(100_000u64)
}

fn seq_cap(seq: &IntV3TickRangeSequence) -> U256 {
    build_concentrated_liquidity_crossing_table(seq)
        .last()
        .map(|c| {
            c.crossing_gross_input
                .saturating_add(c.ending_range.max_gross_input_in_range())
        })
        .unwrap_or(U256::ZERO)
}

fn concentrated_liquidity_view<'a>(
    seq: &'a IntV3TickRangeSequence,
    table: &'a std::sync::Arc<Vec<crate::solve::concentrated_liquidity::IntTickRangeCrossing>>,
) -> HopMath<'a> {
    HopMath::ConcentratedLiquidity(ConcentratedLiquidityHop {
        seq,
        crossings: Cow::Borrowed(table),
    })
}

fn cp_seq_tables(
    seqs: &[&IntV3TickRangeSequence],
) -> (
    Vec<std::sync::Arc<Vec<crate::solve::concentrated_liquidity::IntTickRangeCrossing>>>,
    Vec<crate::solve::concentrated_liquidity::PreparedConcentratedLiquidityHop>,
) {
    let prep: Vec<crate::solve::concentrated_liquidity::PreparedConcentratedLiquidityHop> = seqs
        .iter()
        .map(|seq| {
            crate::solve::concentrated_liquidity::PreparedConcentratedLiquidityHop::derive(
                std::sync::Arc::new((*seq).clone()),
            )
        })
        .collect();
    let tables = prep.iter().map(|hop| hop.crossings.clone()).collect();
    (tables, prep)
}

#[expect(dead_code)]
fn mix_views<'a>(
    hops_mix: &[bool], // false => concentrated liquidity at this slot (index into env seqs)
    seqs: &'a [&'a IntV3TickRangeSequence],
    tables: &'a [std::sync::Arc<Vec<crate::solve::concentrated_liquidity::IntTickRangeCrossing>>],
) -> Vec<Option<HopMath<'a>>> {
    let mut si = 0usize;
    hops_mix
        .iter()
        .map(|&is_v2| {
            if is_v2 {
                None
            } else {
                let v = concentrated_liquidity_view(seqs[si], &tables[si]);
                si += 1;
                Some(v)
            }
        })
        .collect()
}

/// Deterministic pseudo-random corpus of 1-3 hop concentrated liquidity chains.
pub(super) fn concentrated_liquidity_corpus() -> Vec<(String, Vec<IntV3TickRangeSequence>)> {
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    let mut out = Vec::new();
    for case in 0..12 {
        let n_hops = 1 + (rng_next(&mut state) as usize) % 3;
        let mut seqs = Vec::new();
        for i in 0..n_hops {
            let k = 1 + (rng_next(&mut state) as usize) % 5;
            let liquidities: Vec<u128> = (0..k).map(|_| liq_from(rng_next(&mut state))).collect();
            let step = [10, 60, 200][(rng_next(&mut state) as usize) % 3];
            let anchor = -(i as i32) * 1499;
            let gamma = if (rng_next(&mut state) & 1) == 0 {
                997_000
            } else {
                999_900
            };
            seqs.push(local_seq(anchor, step, i % 2 == 0, &liquidities, gamma));
        }
        out.push((format!("case{case}"), seqs));
    }
    out
}

// ------------------------------------------- Envelope and scan invariants --

#[test]
fn mixed_bound_debug_readout() {
    for (name, seqs) in concentrated_liquidity_corpus() {
        if name != "case1" {
            continue;
        }
        let refs: Vec<&IntV3TickRangeSequence> = seqs.iter().collect();
        let (tables, _prep) = cp_seq_tables(&refs);
        let views: Vec<Option<HopMath<'_>>> = refs
            .iter()
            .zip(tables.iter())
            .map(|(s, t)| Some(concentrated_liquidity_view(s, t)))
            .collect();
        let cap = seq_cap(refs[0]);
        let bound = path_profit_bound(&views, &GateDeps::offline());
        println!("case1 n_hops={} cap={cap}", refs.len());
        for (i, r) in seqs.iter().enumerate() {
            for (j, rge) in r.ranges.iter().enumerate() {
                println!(
                    "  hop{i}.range{j}: L={} zfo={} gamma={} p_entry={} lo={} hi={}",
                    rge.liquidity,
                    rge.zero_for_one,
                    rge.gamma_numer,
                    rge.sqrt_price_x96,
                    rge.sqrt_price_lower_x96,
                    rge.sqrt_price_upper_x96
                );
            }
            println!("  hop{i} cap={}", seq_cap(r));
        }
        println!("bound = {bound:?}");
        let mut sound_samples = 0usize;
        for i in 0..=12u64 {
            let x = cap * U256::from(i) / U256::from(12u64);
            let o = chain_oracle(&refs, x);
            let b_at = path_output_bound_at(&views, &x, &SolveRuntimeConfig::default());
            if let Some(oracle_out) = o {
                let bound_out = b_at.expect("the bound projects at the sampled input");
                assert!(
                    bound_out >= oracle_out,
                    "case1 x={x}: envelope bound {bound_out} under-cuts oracle output {oracle_out}"
                );
                sound_samples += 1;
            }
            println!("  x={x} oracle={o:?} bound_at={b_at:?}");
        }
        assert!(
            sound_samples > 0,
            "the readout must check at least one oracle sample"
        );
        // mixed debug: V2 -> concentrated liquidity -> V2
        let v2s = [v2_hop(1000, 2000), v2_hop(2000, 500)];
        let v2_mixed: Vec<Option<HopMath<'_>>> = vec![
            Some(HopMath::V2(&v2s[0])),
            views[1].clone(),
            Some(HopMath::V2(&v2s[1])),
        ];
        let ml = path_bound_lines(&v2_mixed, &SolveRuntimeConfig::default());
        println!(
            "mixed walk_env lines = {}",
            ml.as_ref().map_or(0, |p| p.lines.len())
        );
        let r0 = U256::from(1000u128) * U256::from(1_000u128);
        println!("v2 hop0 r_in={r0}");
    }
}

#[test]
fn walker_matches_dense_scan_and_envelope_never_undercuts() {
    for (name, seqs) in concentrated_liquidity_corpus() {
        let refs: Vec<&IntV3TickRangeSequence> = seqs.iter().collect();
        let (tables, _prep) = cp_seq_tables(&refs);
        let views: Vec<Option<HopMath<'_>>> = refs
            .iter()
            .zip(tables.iter())
            .map(|(s, t)| Some(concentrated_liquidity_view(s, t)))
            .collect();
        let cap = seq_cap(refs[0]);
        let cfg = SolveRuntimeConfig::default();

        // walker solve
        let out = derive_and_solve_concentrated_liquidity_piecewise(&refs, &cfg);
        let walk_profit = out
            .result
            .as_ref()
            .map_or(U256::ZERO, |solution| solution.profit);

        // envelope bound + per-x soundness
        let bound = path_profit_bound(&views, &GateDeps::offline());
        let b_val = match bound {
            crate::solve::gate::Envelope::Bound(b) => b,
            other => panic!("{name}: gate unsupported: {other:?}"),
        };
        let mut samples_checked = 0u32;
        for i in 0..=24u64 {
            let x = cap * U256::from(i) / U256::from(24u64);
            let o = chain_oracle(&refs, x).expect("oracle drained inside domain");
            let b_at = path_output_bound_at(&views, &x, &cfg).expect("bound derivable");
            assert!(
                b_at >= o,
                "{name}: envelope under-cuts the oracle at x={x}: bound={b_at} out={o}"
            );
            if o > x {
                assert!(
                    b_val >= o - x,
                    "{name}: gate max bound smaller than a realized profit"
                );
            }
            let o2 = chain_oracle(&refs, cap * U256::from(7717) / U256::from(8192))
                .expect("off-grid oracle");
            let b2 =
                path_output_bound_at(&views, &(cap * U256::from(7717) / U256::from(8192)), &cfg)
                    .expect("bound derivable off-grid");
            assert!(b2 >= o2, "{name}: off-grid envelope under-cut");
            samples_checked += 2;
        }

        // walker dominance vs dense scan
        let scan_best = dense_scan_profit(&refs, cap);
        // The walk's refine is a documented PROFIT-ε search (see
        // REFINE_BRACKET_WEI / "the profit-ε gate"): the dense scan may find
        // an input whose realized profit is a hair above the walk's iterate.
        // Gate the dominance at 10ppm exactly, with no additive wei floor.
        let shortfall_eps = profit_epsilon(scan_best);
        assert!(
            walk_profit + shortfall_eps >= scan_best,
            "{name}: walker shortfall exceeded the profit-ε allowance: walk={walk_profit} scan={scan_best}"
        );
        assert!(
            b_val >= walk_profit,
            "{name}: gate bound smaller than the walker's profit"
        );
        let _ = samples_checked;
        println!(
            "{name}: hops={} walker=+{} scan=+{} bound=+{}",
            refs.len(),
            walk_profit,
            scan_best,
            b_val
        );
    }
}

// ----------------------------------------------------- Model-anchor refine --

#[test]
fn default_refinement_matches_dense_scan_with_model_anchor_comparison() {
    for (name, seqs) in concentrated_liquidity_corpus() {
        let refs: Vec<&IntV3TickRangeSequence> = seqs.iter().collect();
        let cfg_off = SolveRuntimeConfig::default();
        let cfg_on = SolveRuntimeConfig {
            refine_model_anchor: true,
            ..cfg_off
        };
        let a = derive_and_solve_concentrated_liquidity_piecewise(&refs, &cfg_off);
        let b = derive_and_solve_concentrated_liquidity_piecewise(&refs, &cfg_on);
        // The ±REFINE_BRACKET_WEI model-anchor bracket is not sufficient on
        // wei-scale synthetic reserves: the smooth Möbius anchor and discrete
        // top can be further apart than one bracket width when the piece's
        // price span is small. The stance stays opt-in-off; this harness
        // records its profit and simulation delta without requiring equality.
        let profit_off = a
            .result
            .as_ref()
            .map_or(U256::ZERO, |solution| solution.profit);
        let profit_on = b
            .result
            .as_ref()
            .map_or(U256::ZERO, |solution| solution.profit);
        let scan_best = dense_scan_profit(&refs, seq_cap(refs[0]));
        let shortfall_eps = profit_epsilon(scan_best);
        assert!(
            profit_off + shortfall_eps >= scan_best,
            "{name}: default refinement under-shoots the independent dense scan: walk={profit_off} scan={scan_best}"
        );
        if profit_off > U256::ZERO {
            let (delta_kind, delta) = if profit_off >= profit_on {
                ("reduction", profit_off - profit_on)
            } else {
                ("increase", profit_on - profit_off)
            };
            println!(
                "{name}: profit off={} on={} ({delta_kind} {delta}) · sims off={} on={}",
                profit_off, profit_on, a.stats.sims, b.stats.sims
            );
        }
    }
}

// ------------------------------------------------------ Mass-weighted sampling --

#[test]
fn mass_sampling_bounds_stay_sound_and_measure_tightness() {
    let mut state = 0x5eed_1234u64;
    let mut even_worse = 0usize;
    let mut fat_cases = 0usize;
    let mut oracle_bests: Vec<U256> = Vec::new();
    for case in 0..6 {
        let case_seed = rng_next(&mut state);
        // case1's profitable 2-hop shape with fat tables: 30 tiny-liquidity
        // tail ranges (K>32 ⇒ the tangent-cap sampler engages; tails are
        // beyond the operating region so the profit profile is case1's). The
        // first ranges keep case1's strongly uneven mass for the mass-weighted
        // sampler to rank; the case seed varies their scale so every iteration
        // exercises a distinct shape.
        let bump = u128::from(case_seed % 64) * 1_000_000_000_000u128;
        let mut seqs = Vec::new();
        for i in 0..2 {
            let mut liquidities: Vec<u128> = match i {
                0 => vec![400_000_000_000_000u128, 6_200_000_000_000_000u128],
                _ => vec![
                    570_000_000_000_000u128,
                    540_000_000_000_000u128,
                    160_000_000_000_000u128,
                    260_000_000_000_000u128,
                ],
            };
            for liquidity in &mut liquidities {
                *liquidity += bump;
            }
            liquidities.extend(std::iter::repeat_n(1_000_000_000u128, 200));
            let step = if i == 0 { 60 } else { 10 };
            seqs.push(local_seq(
                if i == 0 { 0 } else { -1499 },
                step,
                i % 2 == 0,
                &liquidities,
                997_000,
            ));
        }
        let refs: Vec<&IntV3TickRangeSequence> = seqs.iter().collect();
        let (tables, _prep) = cp_seq_tables(&refs);
        let views: Vec<Option<HopMath<'_>>> = refs
            .iter()
            .zip(tables.iter())
            .map(|(s, t)| Some(concentrated_liquidity_view(s, t)))
            .collect();
        let cap = seq_cap(refs[0]);
        let cfg_even = SolveRuntimeConfig::default();
        let cfg_mass = SolveRuntimeConfig {
            tangent_sample_by_mass: true,
            ..cfg_even
        };
        let deps_even = GateDeps::offline_with_runtime(cfg_even);
        let b_even = match path_profit_bound(&views, &deps_even) {
            crate::solve::gate::Envelope::Bound(b) => b,
            other => panic!("case{case}: even gate failed: {other:?}"),
        };
        let deps_mass = GateDeps::offline_with_runtime(cfg_mass);
        let b_mass = match path_profit_bound(&views, &deps_mass) {
            crate::solve::gate::Envelope::Bound(b) => b,
            other => panic!("case{case}: mass gate failed: {other:?}"),
        };
        // soundness: neither bound may under-cut the oracle's max profit
        let mut oracle_best = U256::ZERO;
        for i in 0..=512u64 {
            let x = cap * U256::from(i) / U256::from(512u64);
            if let Some(o) = chain_oracle(&refs, x) {
                if o > x {
                    oracle_best = oracle_best.max(o - x);
                }
            }
        }
        assert!(b_even >= oracle_best, "case{case}: even bound under-cuts");
        assert!(b_mass >= oracle_best, "case{case}: mass bound under-cuts");
        oracle_bests.push(oracle_best);
        if b_mass < b_even {
            even_worse += 1;
        }
        fat_cases += 1;
        println!(
            "case{case}: fat pools → even bound +{} · mass bound +{} · oracle +{}",
            b_even, b_mass, oracle_best
        );
    }
    assert_eq!(fat_cases, 6);
    assert!(
        oracle_bests.iter().any(|best| *best != oracle_bests[0]),
        "the case seeds must vary the sampled shape"
    );
    assert!(
        even_worse > 0,
        "mass-weighted sampling must tighten at least one fat case"
    );
    println!("mass-sampling summary: tighter bounds in {even_worse}/{fat_cases} cases");
}

// --------------------------------------------------- Envelope-pruned refine --

#[test]
fn envelope_pruned_refinement_preserves_argmax_without_extra_sims() {
    let mut total_off = 0usize;
    let mut total_on = 0usize;
    for (name, seqs) in concentrated_liquidity_corpus() {
        let refs: Vec<&IntV3TickRangeSequence> = seqs.iter().collect();
        let (tables, prep) = cp_seq_tables(&refs);
        let views: Vec<Option<HopMath<'_>>> = refs
            .iter()
            .zip(tables.iter())
            .map(|(s, t)| Some(concentrated_liquidity_view(s, t)))
            .collect();
        let cfg = SolveRuntimeConfig::default();
        let env = path_bound_lines(&views, &cfg);
        assert!(env.is_some(), "{name}: walk bound lines derivable");
        let bounds = env.as_ref().map(|e| refine_bounds(&e.lines));
        let off = solve_concentrated_liquidity_piecewise(&prep, None, None, &cfg, None);
        let on = solve_concentrated_liquidity_piecewise(&prep, None, None, &cfg, bounds.as_deref());
        assert_eq!(
            off.result, on.result,
            "{name}: envelope-pruned refine moved the argmax"
        );
        assert!(
            on.stats.sims <= off.stats.sims,
            "{name}: pruned walk spent MORE sims ({} > {})",
            on.stats.sims,
            off.stats.sims
        );
        total_off += off.stats.sims;
        total_on += on.stats.sims;
        println!(
            "{name}: refuse-sims off={} on={} sims off={} on={}",
            off.stats.refine_sims, on.stats.refine_sims, off.stats.sims, on.stats.sims
        );
    }
    println!("envelope-prune totals: sims off={total_off} on={total_on}");
}

// --------------------------------------------------- Event-solver comparison --

#[test]
fn event_solver_preserves_legacy_bisection_profit() {
    for (name, seqs) in concentrated_liquidity_corpus() {
        let refs: Vec<&IntV3TickRangeSequence> = seqs.iter().collect();
        let cfg_new = SolveRuntimeConfig::default();
        let cfg_legacy = SolveRuntimeConfig {
            event_solver_legacy: true,
            ..cfg_new
        };
        let a = derive_and_solve_concentrated_liquidity_piecewise(&refs, &cfg_new);
        let b = derive_and_solve_concentrated_liquidity_piecewise(&refs, &cfg_legacy);
        // The two stances may land on different points of an equal-profit
        // plateau: compare profit exactly and report the input delta; the
        // plateau points can be far apart across stances.
        let profit_eq = a.result.as_ref().map(|solution| solution.profit)
            == b.result.as_ref().map(|solution| solution.profit);
        assert!(
            profit_eq,
            "{name}: evented edge solve changed the PROFIT (a={:?} b={:?})",
            a.result, b.result
        );
        if let (Some(ra), Some(rb)) = (a.result.as_ref(), b.result.as_ref()) {
            let d = if ra.optimal_input > rb.optimal_input {
                ra.optimal_input - rb.optimal_input
            } else {
                rb.optimal_input - ra.optimal_input
            };
            // Equal-profit plateau points can be far apart across stances:
            // same profit, different input commitments (delivery policy may
            // care about a min-input tiebreak).
            println!("{name}: stance input Δ={d} wei at equal profit");
        }
        println!(
            "{name}: event_ok={} fallbacks={}",
            a.stats.event_solver_ok, a.stats.event_solver_fallbacks
        );
    }
}

// Anchor-sweep profit and exact-output equivalence

#[test]
fn anchor_sweep_modes_preserve_profit_and_exact_outputs() {
    for (name, seqs) in concentrated_liquidity_corpus() {
        let refs: Vec<&IntV3TickRangeSequence> = seqs.iter().collect();
        let mut results = Vec::new();
        for (label, sweep) in [
            ("Full", AnchorSweep::Full),
            ("CenterOnly", AnchorSweep::CenterOnly),
            ("Off", AnchorSweep::Off),
        ] {
            let cfg = SolveRuntimeConfig {
                anchor_sweep: sweep,
                ..SolveRuntimeConfig::default()
            };
            let outcome = derive_and_solve_concentrated_liquidity_piecewise(&refs, &cfg);
            let res = outcome.result.clone();
            if let Some(solution) = &res {
                let sim = ConcentratedLiquidityPathSim::new(&refs, None);
                let exact = sim.output(solution.optimal_input);
                assert_eq!(
                    solution.hop_outputs, exact.hop_outputs,
                    "{name}: sweep {label} returned inexact hop outputs"
                );
                assert_eq!(
                    solution.profit,
                    exact.final_output - solution.optimal_input,
                    "{name}: sweep {label} returned inexact profit"
                );
            }
            results.push((label, res, outcome.stats.sims));
        }
        let baseline_profit = results
            .first()
            .and_then(|(_, result, _)| result.as_ref().map(|solution| solution.profit));
        for (label, result, _) in results.iter().skip(1) {
            assert_eq!(
                result.as_ref().map(|solution| solution.profit),
                baseline_profit,
                "{name}: sweep {label} moved the profit optimum"
            );
        }
        let sims: Vec<_> = results
            .iter()
            .map(|(label, _, sims)| (*label, *sims))
            .collect();
        println!("{name}: sweep-sims {sims:?}");
    }
}

// Mixed-path envelope-pruning equality through solve_piecewise

#[test]
fn mixed_path_envelope_pruned_refinement_preserves_argmax() {
    // V2 → concentrated liquidity → V2 with a rich middle pool
    let v2s = [v2_hop(1000, 2000), v2_hop(2000, 500)];
    let seqs = [local_seq(
        -2100,
        200,
        true,
        &[8_000_000_000_000, 12_000_000_000_000, 4_000_000_000_000],
        3000,
    )];
    let refs: Vec<&IntV3TickRangeSequence> = seqs.iter().collect();
    let (tables, prep) = cp_seq_tables(&refs);
    let views: Vec<Option<HopMath<'_>>> = vec![
        Some(HopMath::V2(&v2s[0])),
        Some(concentrated_liquidity_view(refs[0], &tables[0])),
        Some(HopMath::V2(&v2s[1])),
    ];
    let cfg = SolveRuntimeConfig::default();
    let env = path_bound_lines(&views, &cfg).expect("mixed bound derivable");
    let bounds = refine_bounds(&env.lines);
    // ONE borrowed hop view: V2 borrows the states, concentrated liquidity borrows the
    // projection's prepared value (V2 → concentrated liquidity → V2 order).
    let hops = [
        MixedHopView::V2(&v2s[0]),
        MixedHopView::ConcentratedLiquidity(&prep[0]),
        MixedHopView::V2(&v2s[1]),
    ];
    let off = solve_piecewise(&hops, None, None, &cfg, None);
    let on = solve_piecewise(&hops, None, None, &cfg, Some(&bounds));
    assert_eq!(
        off.result, on.result,
        "envelope pruning moved the mixed-path argmax"
    );
    assert!(on.stats.sims <= off.stats.sims);
    println!(
        "mixed: sims off={} on={} refine off={} on={}",
        off.stats.sims, on.stats.sims, off.stats.refine_sims, on.stats.refine_sims
    );
}

#[test]
fn refinement_stances_are_quiet_on_single_piece_paths() {
    // single-range concentrated liquidity hop: refine runs once with the corner guard; both
    // stances must produce the identical iterate.
    let seqs = [local_seq(
        0,
        60,
        true,
        &[5_000_000_000_000u128, 1_000_000_000_000_000u128],
        3000,
    )];
    let refs: Vec<&IntV3TickRangeSequence> = seqs.iter().collect();
    let cfg_off = SolveRuntimeConfig::default();
    let cfg_on = SolveRuntimeConfig {
        refine_model_anchor: true,
        tangent_sample_by_mass: true,
        ..cfg_off
    };
    let a = derive_and_solve_concentrated_liquidity_piecewise(&refs, &cfg_off);
    let b = derive_and_solve_concentrated_liquidity_piecewise(&refs, &cfg_on);
    assert_eq!(a.result, b.result);
}
