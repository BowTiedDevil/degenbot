//! V2 constant-product hop state + EVM-exact swap primitives.
//!
//! These types and functions moved here from
//! `degenbot-bot/src/solvers/mobius_int.rs` (the Möbius solver module): a
//! single-hop swap amount calc is a pool-specific, value-only concern, not an
//! arbitrage/path-optimization concern, so it does not belong inside the
//! solver module. See the crate-level docs for the full rationale.
//!
//! The Möbius solver in `degenbot-bot` imports [`IntHopState`] from here and
//! composes per-hop swaps into multi-hop arbitrage paths
//! (`compute_int_mobius_coefficients`, `anchored_mobius_solve`), which stay in
//! the solve tree — only the primitive swap surface lives here.

use alloy::primitives::{U256, U512};

// -----------------------------------------------------------------------
// SimulationResult
// -----------------------------------------------------------------------

/// One per-hop row: what the hop produced and what it actually consumed.
///
/// For V3/V4 hops the concentrated-liquidity clamp makes it possible for
/// `consumed_input < output` when the range boundary is hit; the unused
/// remainder is retained by the caller (ADR-025).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StepOutcome {
    /// Output after this hop.
    pub output: U256,
    /// Gross input this hop actually consumed (fees included).
    pub consumed_input: U256,
}

/// Result from simulating a multi-hop swap path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SimulationResult {
    /// Final output amount after all hops.
    pub final_output: U256,
    /// Per-hop rows; `steps[i].output` is the former `hop_outputs[i]`, and
    /// `final_output` equals `steps.last().map(|s| s.output)` for non-empty paths.
    pub steps: Box<[StepOutcome]>,
}

// -----------------------------------------------------------------------
// HopSwapError
// -----------------------------------------------------------------------

/// A single V2 constant-product hop swap reverted — mirrors the on-chain
/// `getAmountOut` revert conditions.
///
/// On-chain, Uniswap V2's `getAmountOut` computes in `uint256` with `SafeMath`
/// `.mul` / `.add`; an intermediate overflow reverts the call. The hop swap
/// primitive must surface the same condition (rather than silently widening
/// to a wider integer and returning a phantom output the chain would never
/// produce), so callers can treat the path as reverting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HopSwapError {
    /// A `uint256` intermediate (`amountIn * gamma`, `amountInWithFee *
    /// reserveOut`, `reserveIn * feeDenom`, or their sum) overflowed — the
    /// on-chain `getAmountOut` reverts here via `SafeMath`.
    Overflow,
    /// The requested exact output `y` is `>= reserve_out` (or the
    /// denominator of the exact-in inverse is degenerate) — a pool can never
    /// hand out more than it holds, so the inverse is undefined.
    InsufficientReserves,
    /// `fee_numer > fee_denom` — fee parameters above 100%.
    InvalidFee,
    /// The swap denominator `fee_denom * reserve_in + gamma_numer * x` is
    /// zero — a degenerate pool state whose quote is undefined, not a zero
    /// output.
    DegeneratePool,
}

// -----------------------------------------------------------------------
// IntHopState
// -----------------------------------------------------------------------

/// Fee parameters for a single pool hop.
///
/// In Uniswap V2, the fee is expressed as `gamma_numer / fee_denom`:
/// - 0.3% fee → `gamma_numer = 997`, `fee_denom = 1000`
/// - 0.05% fee → `gamma_numer = 9995`, `fee_denom = 10000`
///
/// `gamma_numer` is the retained fraction (what passes through after fees),
/// not the fee amount itself.
///
/// The swap formula is:
/// `y = gamma_numer * reserve_out * x / (fee_denom * reserve_in + gamma_numer * x)`
///
/// Reserves are held as `U256` to match the on-chain `getAmountOut` arithmetic
/// width (`uint256`): the pair contract stores reserves as `uint112`, but the
/// swap math widens them to `uint256` (`SafeMath`). Reserves sourced from
/// [`V2PoolState`](degenbot_pools::V2PoolState) (`uint112`) are
/// widened at the call site — the same widening `Solidity` performs.
///
/// `gamma_numer` / `fee_denom` are likewise held as `U256` (the swap-math
/// width), widened once in [`new`](IntHopState::new) from their natural `u64`
/// fee-parameter representation. This eliminates a per-swap `U256::from`
/// conversion in the hot path (the constructor runs once per pool-state
/// snapshot; [`swap`](IntHopState::swap) runs per candidate amount). They
/// remain small (e.g. 997 / 1000) and fit comfortably in `uint256`.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct IntHopState {
    /// Reserve of the input token (`uint256` swap-math width).
    pub reserve_in: U256,
    /// Reserve of the output token (`uint256` swap-math width).
    pub reserve_out: U256,
    /// Gamma numerator: the retained fraction (e.g. 997 for 0.3% fee), held as
    /// `uint256` swap-math width (widened once in `new`).
    pub gamma_numer: U256,
    /// Fee denominator (e.g. 1000 for 0.3% fee), held as `uint256` swap-math
    /// width (widened once in `new`).
    pub fee_denom: U256,
}

impl IntHopState {
    /// Create a new integer hop state.
    ///
    /// `gamma_numer` and `fee_denom` are widened to `U256` here (once per
    /// pool-state snapshot) so the per-swap hot path needs no conversion.
    #[must_use]
    pub fn new(reserve_in: U256, reserve_out: U256, gamma_numer: u64, fee_denom: u64) -> Self {
        Self {
            reserve_in,
            reserve_out,
            gamma_numer: U256::from(gamma_numer),
            fee_denom: U256::from(fee_denom),
        }
    }

    /// Validate the hop's registration invariants: the fee denominator must
    /// be non-zero, the retained numerator must not exceed it, and the input
    /// reserve must be positive (a zero reserve cannot define a quote).
    ///
    /// # Errors
    ///
    /// Returns [`HopSwapError::InvalidFee`] or
    /// [`HopSwapError::DegeneratePool`].
    pub fn validate(&self) -> Result<(), HopSwapError> {
        if self.fee_denom.is_zero() || self.gamma_numer > self.fee_denom {
            return Err(HopSwapError::InvalidFee);
        }
        if self.reserve_in.is_zero() {
            return Err(HopSwapError::DegeneratePool);
        }
        Ok(())
    }

    /// Simulate a swap through this hop using EVM-exact integer arithmetic.
    ///
    /// # Errors
    ///
    /// Returns [`HopSwapError::Overflow`] when a `uint256` intermediate
    /// overflows — mirroring the on-chain `getAmountOut` `SafeMath` revert —
    /// and [`HopSwapError::DegeneratePool`] when the denominator
    /// (`fee_denom * reserve_in + gamma_numer * x`) is zero. A zero
    /// denominator is a degenerate pool registration, never a legitimate
    /// zero quote.
    /// On-chain a wider-than-`uint256` result is never produced (the call
    /// reverts first), so the swap primitive surfaces the same condition
    /// instead of returning a phantom output via a wider integer.
    pub fn swap(&self, x: U256) -> Result<U256, HopSwapError> {
        // Mirror on-chain `getAmountOut` exactly: all arithmetic in `uint256`
        // with `SafeMath` `.mul` / `.add`, which revert on overflow. Reserves
        // and fee parameters arrive as `U256` (the swap-math width — `uint112`
        // storage widened at the call site, as `Solidity` does; fee params
        // widened once in `new`). Widening to a wider integer would here only
        // manufacture outputs the chain never produces: any `uint256`-
        // overflowing intermediate reverts on-chain, so we surface it as
        // `Overflow` rather than returning a phantom result.
        //
        // `getAmountOut`:
        //   amountInWithFee = amountIn * rate            (gamma_numer)
        //   numerator       = amountInWithFee * reserveOut
        //   denominator     = reserveIn * base + amountInWithFee
        //                  = reserveIn * fee_denom + amountInWithFee
        //   amountOut       = numerator / denominator   (EVM floor DIV)
        let amount_in_with_fee = x
            .checked_mul(self.gamma_numer)
            .ok_or(HopSwapError::Overflow)?;
        let numerator = amount_in_with_fee
            .checked_mul(self.reserve_out)
            .ok_or(HopSwapError::Overflow)?;
        let denom = self
            .reserve_in
            .checked_mul(self.fee_denom)
            .ok_or(HopSwapError::Overflow)?
            .checked_add(amount_in_with_fee)
            .ok_or(HopSwapError::Overflow)?;

        if denom.is_zero() {
            return Err(HopSwapError::DegeneratePool);
        }

        // Floor division — EVM `DIV` semantics.
        Ok(numerator / denom)
    }

    /// Compute the input `x` such that swapping `x` through this hop yields
    /// at least `y` output — the algebraic inverse of `getAmountOut` with the
    /// `+1` floor-division compensation, as the routers/keep-side Python
    /// reference implements it:
    ///
    /// `x = 1 + reserve_in * y * fee_denom / ((reserve_out - y) * gamma_numer)`
    ///
    /// Router-side math (no on-chain `getAmountIn` exists), so intermediates
    /// use `U512` — mirroring the arbitrary-precision Python reference — and
    /// the result is narrowed to `U256`.
    ///
    /// # Errors
    ///
    /// Returns [`HopSwapError::InsufficientReserves`] when `y >= reserve_out`
    /// or the denominator is zero, and [`HopSwapError::Overflow`] when the
    /// result does not fit `uint256`.
    pub fn swap_exact_out(&self, y: U256) -> Result<U256, HopSwapError> {
        if y >= self.reserve_out {
            return Err(HopSwapError::InsufficientReserves);
        }
        let numerator = U512::from(self.reserve_in) * U512::from(y) * U512::from(self.fee_denom);
        let denom = (U512::from(self.reserve_out - y)) * U512::from(self.gamma_numer);
        if denom.is_zero() {
            return Err(HopSwapError::InsufficientReserves);
        }
        let x = (numerator / denom) + U512::ONE;
        if x > U512::from(U256::MAX) {
            return Err(HopSwapError::Overflow);
        }
        let limbs = x.as_limbs();
        // Guarded above: the top four limbs (bits 256..512) are zero.
        Ok(U256::from_limbs([limbs[0], limbs[1], limbs[2], limbs[3]]))
    }
}

// -----------------------------------------------------------------------
// int_simulate_path
// -----------------------------------------------------------------------

/// Simulate a swap through all hops using EVM-exact integer arithmetic.
///
/// Each hop applies: `y = gamma_numer * reserve_out * x / (fee_denom * reserve_in + gamma_numer * x)`
/// with floor division (EVM semantics).
///
/// Returns a [`SimulationResult`] with per-hop output and consumed-input amounts.
///
/// # Errors
///
/// Returns [`HopSwapError`] if any hop reverts (on-chain `getAmountOut`
/// overflow) — the whole multi-hop swap reverts on-chain if any hop does.
pub fn int_simulate_path(x: U256, hops: &[IntHopState]) -> Result<SimulationResult, HopSwapError> {
    let mut amount = x;
    // V2 constant-product pools always consume the full input.
    let mut steps = Vec::with_capacity(hops.len());
    for hop in hops {
        if amount.is_zero() {
            // A zero amount yields a zero output and zero consumed input on
            // every remaining hop (getAmountOut(0) = 0), so the step slice
            // stays aligned with the hop path instead of truncating mid-path.
            steps.push(StepOutcome {
                output: U256::ZERO,
                consumed_input: U256::ZERO,
            });
            continue;
        }
        steps.push(StepOutcome {
            output: hop.swap(amount)?,
            consumed_input: amount,
        });
        amount = steps.last().map_or_default(|s| s.output);
    }
    Ok(SimulationResult {
        final_output: amount,
        steps: steps.into(),
    })
}

#[cfg(test)]
#[expect(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn u256(n: u64) -> U256 {
        U256::from(n)
    }

    #[test]
    fn new_widens_fee_params_to_u256_once() {
        // The fee parameters are widened to `U256` in `new` so the per-swap
        // hot path issues no `U256::from` conversion. This locks that
        // invariant: the struct holds the widened values, not the `u64` inputs.
        let hop = IntHopState::new(u256(1_000_000), u256(2_000_000), 997, 1000);
        assert_eq!(hop.gamma_numer, U256::from(997u64));
        assert_eq!(hop.fee_denom, U256::from(1000u64));
    }

    #[test]
    fn test_int_hop_swap_zero_input() {
        let hop = IntHopState::new(u256(1_000_000), u256(2_000_000), 997, 1000);
        let output = hop.swap(U256::ZERO).unwrap();
        assert!(output.is_zero());
    }

    #[test]
    fn test_int_hop_swap_basic() {
        let hop = IntHopState::new(u256(1_000_000), u256(2_000_000), 997, 1000);
        let output = hop.swap(u256(1000)).unwrap();
        assert!(!output.is_zero());
        assert!(output < u256(2000)); // Output < 2x input
    }

    #[test]
    fn test_int_hop_swap_inverse_round_trip() {
        // Swapping the output back through the reverse pool should recover
        // (approximately) the input — sanity check for the swap formula.
        let fwd = IntHopState::new(u256(1_000_000), u256(2_000_000), 997, 1000);
        let rev = IntHopState::new(u256(2_000_000), u256(1_000_000), 997, 1000);
        let mid = fwd.swap(u256(1000)).unwrap();
        let back = rev.swap(mid).unwrap();
        // After two 0.3% fees, recovered amount is strictly less than input.
        assert!(back < u256(1000));
    }

    #[test]
    fn int_simulate_path_zero_input_keeps_full_length_steps() {
        let hops = vec![
            IntHopState::new(u256(1_000_000), u256(2_000_000), 997, 1000),
            IntHopState::new(u256(2_000_000), u256(1_000_000), 997, 1000),
        ];
        let result = int_simulate_path(U256::ZERO, &hops).unwrap();
        assert!(result.final_output.is_zero());
        assert_eq!(result.steps.len(), hops.len());
        assert!(result
            .steps
            .iter()
            .all(|s| s.output.is_zero() && s.consumed_input.is_zero()));
    }

    #[test]
    fn validate_rejects_zero_reserve_and_bad_fee_before_projection() {
        assert_eq!(
            IntHopState::new(U256::ZERO, u256(1_000), 997, 1000).validate(),
            Err(HopSwapError::DegeneratePool)
        );
        assert_eq!(
            IntHopState::new(u256(1_000), u256(1_000), 997, 0).validate(),
            Err(HopSwapError::InvalidFee)
        );
        assert_eq!(
            IntHopState::new(u256(1_000), u256(1_000), 1001, 1000).validate(),
            Err(HopSwapError::InvalidFee)
        );
        assert_eq!(
            IntHopState::new(u256(1_000), u256(1_000), 997, 1000).validate(),
            Ok(())
        );
    }

    #[test]
    fn swap_rejects_zero_denominator_as_degenerate_pool() {
        let hop = IntHopState::new(U256::ZERO, u256(1_000), 997, 1000);
        assert_eq!(
            hop.swap(U256::ZERO),
            Err(HopSwapError::DegeneratePool),
            "a zero denominator is a degenerate pool, not Ok(0)"
        );
    }

    #[test]
    fn test_int_simulate_path_multi_hop() {
        let hops = vec![
            IntHopState::new(u256(1_000_000), u256(2_000_000), 997, 1000),
            IntHopState::new(u256(2_000_000), u256(1_000_000), 997, 1000),
        ];
        let result = int_simulate_path(u256(1000), &hops).unwrap();
        // Per-hop consumed input is the amount actually fed into that hop
        // (hop 0: the flash input 1000; hop 1: hop 0's output 1992). The
        // pre-merge array was `vec![x; n]` — a constant of the flash input —
        // which no consumer read; the merged row records the honest value.
        assert_eq!(
            result
                .steps
                .iter()
                .map(|s| s.consumed_input)
                .collect::<Vec<_>>(),
            vec![u256(1000), u256(1992)]
        );
        assert_eq!(result.steps.len(), 2);
        assert_eq!(
            result.final_output,
            result.steps.last().map(|s| s.output).unwrap()
        );
    }

    // ── on-chain revert parity (U512 removal) ──────────────────────────

    /// On-chain `getAmountOut` computes `amountInWithFee = amountIn * gamma`
    /// in `uint256` via `SafeMath` and reverts on overflow. With `x = MAX` and a
    /// non-trivial `gamma`, `x * gamma` overflows `uint256` — the trade
    /// reverts. The hop swap must surface this as `Overflow`, NOT return a
    /// phantom output by silently widening to a wider integer.
    #[test]
    fn swap_reverts_on_amount_in_times_gamma_overflow() {
        let hop = IntHopState::new(u256(1_000_000), u256(1_000_000), 997, 1000);
        // 997 * U256::MAX overflows uint256 → on-chain revert.
        assert_eq!(hop.swap(U256::MAX), Err(HopSwapError::Overflow));
    }

    /// `amountInWithFee * reserveOut` is the second `SafeMath` `mul`; an
    /// overflow here also reverts on-chain.
    #[test]
    fn swap_reverts_on_amount_in_with_fee_times_reserve_out_overflow() {
        // `amountIn * gamma` fits (gamma = 1), but `amountInWithFee *
        // reserveOut` = MAX * MAX overflows uint256 → revert.
        let hop = IntHopState::new(u256(1), U256::MAX, 1, 1000);
        assert_eq!(hop.swap(U256::MAX), Err(HopSwapError::Overflow));
    }

    /// `reserveIn * feeDenom` (a denominator term) overflows uint256 → revert.
    #[test]
    fn swap_reverts_on_reserve_in_times_fee_denom_overflow() {
        let hop = IntHopState::new(U256::MAX, u256(1), 1, u64::MAX);
        assert_eq!(hop.swap(u256(1)), Err(HopSwapError::Overflow));
    }

    /// A multi-hop path reverts if ANY hop reverts — matching on-chain
    /// (the whole multi-hop swap reverts).
    #[test]
    fn int_simulate_path_reverts_if_any_hop_overflows() {
        let good = IntHopState::new(u256(1_000_000), u256(1_000_000), 997, 1000);
        let reverting = IntHopState::new(u256(1_000_000), u256(1_000_000), 997, 1000);
        let hops = vec![good, reverting];
        assert_eq!(
            int_simulate_path(U256::MAX, &hops),
            Err(HopSwapError::Overflow),
        );
    }

    /// The exact-in / exact-out pair is an inverse up to floor-division:
    /// `swap_exact_out(swap(x)) <= x` and the exact-out `+1` compensation
    /// guarantees `swap(swap_exact_out(y)) >= y`.
    #[test]
    fn swap_exact_out_is_inverse_of_swap() {
        let hop = IntHopState::new(u256(1_000_000), u256(2_000_000), 997, 1000);
        let x = u256(12_345);
        let y = hop.swap(x).unwrap();
        assert!(!y.is_zero());
        let x2 = hop.swap_exact_out(y).unwrap();
        assert!(x2 <= x);
        assert!(hop.swap(x2).unwrap() >= y);

        // The closed form this pins:
        // `1 + r_in*y*fee_denom // ((r_out - y) * (fee_denom - fee_numer))`.
        let r_in: u128 = 1_000_000;
        let r_out: u128 = 2_000_000;
        let yy: u128 = 500;
        let expect: U256 = U256::from(r_in * yy * 1000u128 / ((r_out - yy) * 997u128) + 1);
        assert_eq!(hop.swap_exact_out(u256(500)).unwrap(), expect);
    }

    /// `y >= reserve_out` is undefined — the pool cannot hand out more than
    /// it holds.
    #[test]
    fn swap_exact_out_rejects_overdraw() {
        let hop = IntHopState::new(u256(1_000_000), u256(2_000_000), 997, 1000);
        assert_eq!(
            hop.swap_exact_out(U256::from(2_000_000u64)),
            Err(HopSwapError::InsufficientReserves),
        );
    }
}
