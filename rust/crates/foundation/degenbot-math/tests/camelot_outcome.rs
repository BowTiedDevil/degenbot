//! `get_y_camelot` refuses instead of approximating: a Newton walk that
//! exhausts its 255-iteration cap, and a zero invariant `D` the deployed
//! Camelot contract reverts on, are typed non-answers rather than the last
//! iterate dressed as a quote.

use alloy::primitives::U256;
use degenbot_math::solidly::{calc_exact_in_stable_camelot, get_y_camelot, SolidlyMathError, ONE};

fn u(x: u64) -> U256 {
    U256::from(x)
}

#[test]
fn get_y_camelot_reports_non_convergence() {
    let x_0 = u(1);
    let xy =
        U256::from(1_000_000_000_000_000_000u64).wrapping_mul(U256::from(1_000_000_000_000u64));
    let y_seed = ONE;
    assert_eq!(
        get_y_camelot(x_0, xy, y_seed),
        Err(SolidlyMathError::DidNotConverge),
        "255 iterations with a step above 1 wei is the contract's convergence revert"
    );
}

#[test]
fn a_converged_walk_still_quotes() {
    let x_0 = u(2_000_000_000_000_000_000);
    let xy = u(4_000_000_000_000_000_000);
    let y_seed = ONE;
    let y = match get_y_camelot(x_0, xy, y_seed) {
        Ok(y) => y,
        Err(e) => unreachable!("a converged walk must quote, got {e:?}"),
    };
    assert!(y > U256::ZERO, "a converged walk yields a positive y");
}

#[test]
fn get_y_camelot_zero_invariant_is_not_a_quote() {
    let y_seed = u(7);
    let got = get_y_camelot(u(1), u(1), y_seed);
    assert_eq!(
        got,
        Err(SolidlyMathError::Overflow),
        "a zero `D` is the contract's division-by-zero revert, never the seed returned unchanged"
    );
    assert_ne!(got.ok(), Some(y_seed));
}

#[test]
fn camelot_exact_in_does_not_quote_a_diverged_y() {
    let got = calc_exact_in_stable_camelot(u(1), 0, u(1), u(1), ONE, ONE, u(998), u(1000));
    assert_eq!(
        got,
        Err(SolidlyMathError::Overflow),
        "a zero-invariant hop refuses instead of quoting a zero-output swap"
    );
}
