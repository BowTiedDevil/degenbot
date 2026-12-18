//! Discriminant-domain characterization for the integer Möbius closed form.
//!
//! `compute_mobius_model_optimal_input` forms `K * M` to feed an integer
//! square root. The product needs `bit_len(K) + bit_len(M)` bits; the
//! production closed form widens both operands to U2048
//! (`u512_to_u2048(K) * u512_to_u2048(M)`, `isqrt_u2048`, `u2048_to_u512`),
//! so deep products that do not fit U512 stay exact rather than wrapping modulo
//! 2^512.
//!
//! This file pins the domain boundary on the all-V2 synthetic grid, verifies
//! that the widened closed form lands within the floor jog of the unified walk
//! on the diverging 3-hop paths, and checks bit-identity with
//! [`prefix_model_anchor`] everywhere the U512 discriminant fits.

#![expect(clippy::unwrap_used, clippy::many_single_char_names)]

use crate::solve::concentrated_liquidity::{solve_piecewise, MixedHopView};
use crate::solve::mobius_int::{
    compute_int_mobius_coefficients, floor_jog_bound, IntMobiusCoefficients,
};
use crate::solve::mobius_int_anchor::{anchored_mobius_solve, compute_mobius_model_optimal_input};
use crate::solve::runtime::SolveRuntimeConfig;
use alloy::primitives::U256;
use degenbot_math::bigint::{isqrt_u512, narrow_u512_to_u256};
use degenbot_math::v2::IntHopState;

/// The exact closed-form discriminant is trustworthy only when the U512
/// product does not wrap. This is the code-checkable precondition over the
/// composed coefficients.
fn u512_product_fits(coeffs: &IntMobiusCoefficients) -> bool {
    coeffs.K.checked_mul(coeffs.M).is_some()
}

/// The wrapped-`Mul` U512 closed form verbatim.
/// Meaningful as a reference only inside [`u512_product_fits`], where the
/// wrapped multiply is exact.
fn prefix_model_anchor(coeffs: &IntMobiusCoefficients) -> U256 {
    let km = coeffs.K * coeffs.M;
    let sqrt_km = isqrt_u512(km);
    let numerator = if sqrt_km >= coeffs.M {
        sqrt_km - coeffs.M
    } else {
        return U256::ZERO;
    };
    if coeffs.N.is_zero() {
        return U256::ZERO;
    }
    narrow_u512_to_u256(numerator / coeffs.N)
}

type Solve = Option<(U256, U256, Vec<U256>)>;

fn baseline(hops: &[IntHopState]) -> Solve {
    let r = anchored_mobius_solve(hops).ok()?;
    if !r.is_profitable || r.optimal_input.is_zero() || r.profit.is_zero() {
        return None;
    }
    Some((r.optimal_input, r.profit, r.hop_outputs))
}

fn walk(hops: &[IntHopState]) -> Solve {
    let views: Vec<MixedHopView<'_>> = hops.iter().map(MixedHopView::V2).collect();
    solve_piecewise(&views, None, None, &SolveRuntimeConfig::default(), None)
        .result
        .map(|solution| {
            (
                solution.optimal_input,
                solution.profit,
                solution.hop_outputs,
            )
        })
}

fn pow10(e: u32) -> U256 {
    let mut p = U256::from(1u64);
    for _ in 0..e {
        p *= U256::from(10u64);
    }
    p
}

fn hop3(base: U256, a: u64, b: u64, c: u64, g: u64, d: u64) -> Vec<IntHopState> {
    vec![
        IntHopState::new(base, base * U256::from(a), g, d),
        IntHopState::new(base * U256::from(b), base, g, d),
        IntHopState::new(base * U256::from(c), base, g, d),
    ]
}

const FEES: [(u64, u64); 3] = [(997, 1000), (9975, 10000), (9995, 10000)];
/// Profitable ratio triples: composed rate `a/(b*c) > 1`.
const RATIOS: [(u64, u64, u64); 4] = [(100, 1, 1), (100, 10, 1), (10, 1, 1), (100, 1, 10)];

#[test]
fn three_hop_1e24_discriminant_wraps_and_fixed_anchor_is_nonzero() {
    let base = pow10(24);
    for (g, d) in FEES {
        for (a, b, c) in RATIOS {
            let hops = hop3(base, a, b, c, g, d);
            let coeffs = compute_int_mobius_coefficients(&hops).unwrap();
            assert!(coeffs.is_profitable, "grid case must be profitable");
            assert!(
                !u512_product_fits(&coeffs),
                "K*M must exceed U512 for 3-hop 1e24 (a{a} b{b} c{c} g{g})"
            );
            assert!(
                !compute_mobius_model_optimal_input(&coeffs).is_zero(),
                "widened discriminant must yield a usable anchor"
            );
            // The fail-confident artifact (1-wei optimum or None) is gone:
            // the anchor-only solution lands within the floor jog of the walk.
            let base_sol = baseline(&hops).unwrap();
            let walk_sol = walk(&hops).unwrap();
            let miss = walk_sol.1.saturating_sub(base_sol.1);
            assert!(
                miss <= U256::from(1u64),
                "anchor-only solution must land within the floor jog of the walk \
                 (miss={miss} a{a} b{b} c{c} g{g})"
            );
        }
    }
}

#[test]
fn fixed_anchor_lands_within_floor_jog_of_the_walk_on_diverging_three_hop_paths() {
    let base = pow10(24);
    for (g, d) in FEES {
        for (a, b, c) in RATIOS {
            let hops = hop3(base, a, b, c, g, d);
            let coeffs = compute_int_mobius_coefficients(&hops).unwrap();
            let anchor = compute_mobius_model_optimal_input(&coeffs);
            assert!(
                anchor > pow10(20),
                "anchor must be a real e2x-scale input, not a micro fallback (a{a} b{b} c{c} g{g})"
            );
            let solved = anchored_mobius_solve(&hops).unwrap();
            let walk_sol = walk(&hops).unwrap();
            let miss = walk_sol.1.saturating_sub(solved.profit);
            let bound = floor_jog_bound(&hops);
            assert!(
                miss <= bound,
                "anchor-only residual {miss} > floor_jog_bound {bound} (a{a} b{b} c{c} g{g})"
            );
            assert_eq!(
                solved.optimal_input, anchor,
                "the solver evaluates the model anchor (a{a} b{b} c{c} g{g})"
            );
            // Regression: the old failure entered the micro-profit branch,
            // which reports input 1 when profitable.
            assert!(
                solved.is_profitable && solved.optimal_input != U256::from(1u64),
                "must not take the micro-profit fallback"
            );
        }
    }
}

#[test]
fn trustable_domain_fixed_anchor_is_bit_identical_to_prefix_formula() {
    // Grid over magnitudes that span the discriminant boundary. Inside the
    // U512 product budget the widened isqrt delegates to the 512-bit floor
    // square root, so the anchor must be bit-identical to [`prefix_model_anchor`].
    for (g, d) in FEES {
        for m in [12u32, 15, 18, 21, 24] {
            let base = pow10(m);
            for (a, b, c) in RATIOS {
                let hops3 = hop3(base, a, b, c, g, d);
                let coeffs3 = compute_int_mobius_coefficients(&hops3).unwrap();
                if u512_product_fits(&coeffs3) {
                    assert_eq!(
                        compute_mobius_model_optimal_input(&coeffs3),
                        prefix_model_anchor(&coeffs3),
                        "3-hop 1e{m} in-domain anchor must be bit-identical"
                    );
                }

                let hops2 = vec![
                    IntHopState::new(base, base * U256::from(a), g, d),
                    IntHopState::new(base * U256::from(b), base, g, d),
                ];
                let coeffs2 = compute_int_mobius_coefficients(&hops2).unwrap();
                if u512_product_fits(&coeffs2) {
                    assert_eq!(
                        compute_mobius_model_optimal_input(&coeffs2),
                        prefix_model_anchor(&coeffs2),
                        "2-hop 1e{m} in-domain anchor must be bit-identical"
                    );
                }
            }
        }
    }
}
