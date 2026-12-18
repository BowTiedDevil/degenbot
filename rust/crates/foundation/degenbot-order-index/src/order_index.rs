//! The [`OrderIndex`] trait and the shared net/seam helpers.
//!
//! An `OrderIndex` ranks stored path results by **net profit** for a given
//! per-block gas price `X`:
//!
//! ```text
//! net(X) = gross - gas * X
//! ```
//!
//! `gross` and `gas` are static per result; `X = base_fee_next + priority_fee`
//! is one number, shared by every result in a block. The index answers "the
//! most net-profitable `k` results at `X`" (`top_k`) and "the single best"
//! (`best`), descending, needing to scale to millions of stored results.

use alloy_primitives::{I256, U256};
use core::hash::Hash;
use std::fmt::Debug;

/// Const-time parse of a cap's self-documenting hex literal. The `Err` arm is
/// unreachable: the literals are valid `U256` strings, and `panic!` is the
/// only way to abort a failed const evaluation (const code cannot propagate
/// errors).
#[expect(
    clippy::panic,
    reason = "const-eval abort for an unreachable Err arm; the literals are valid U256 hex, and const evaluation cannot propagate errors"
)]
const fn cap_from_hex(literal: &str) -> U256 {
    match U256::from_str_radix(literal, 16) {
        Ok(v) => v,
        Err(_) => panic!("cap hex literal is a valid U256"),
    }
}

/// The seam-guard caps.
///
/// Every input outside the guard is refused at the boundary rather than
/// clamped: two distinct absurd grosses must not collapse into one ranking key,
/// and an overflowing `gas * X` must not become `I256::MIN`.
///
/// `net` and the hull cross product are `I256` (Alloy `Signed`). To keep them
/// overflow-free and *exact* without any custom wide math:
///
/// - `gross <= GROSS_CAP = 2^127 - 1` (sign bit of `I256` clear ->
///   `I256::from_raw` is a non-negative value equal to `gross`);
/// - `gas  <= GAS_CAP   = 2^120`  and `X <= X_CAP = 2^120`, so
///   `gas * X <= 2^240` fits `U256`, and every hull cross-product
///   (`< 2^127 * 2^120 = 2^247`) fits `I256`.
///
/// Realistic magnitudes (gross ~1e30 wei, gas ~1e7, X ~1e13) are orders of
/// magnitude inside these caps, so the guard never rejects real data; it exists
/// to turn a malformed/absurd input into a typed refusal instead of a wrap.
pub const GROSS_CAP: U256 = cap_from_hex("7fffffffffffffffffffffffffffffff"); // 2^127 - 1
pub const GAS_CAP: U256 = cap_from_hex("1000000000000000000000000000000"); // 2^120
pub const X_CAP: U256 = cap_from_hex("1000000000000000000000000000000"); // 2^120

/// A point or query left the seam guard; the index refuses instead of
/// clamping or saturating.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OrderIndexError {
    /// `gross` exceeds [`GROSS_CAP`].
    GrossExceedsCap {
        /// The refused value.
        value: U256,
        /// The guard cap.
        cap: U256,
    },
    /// `gas` exceeds [`GAS_CAP`].
    GasExceedsCap {
        /// The refused value.
        value: U256,
        /// The guard cap.
        cap: U256,
    },
    /// The query gas price `X` exceeds [`X_CAP`].
    GasPriceExceedsCap {
        /// The refused value.
        value: U256,
        /// The guard cap.
        cap: U256,
    },
}

impl std::fmt::Display for OrderIndexError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::GrossExceedsCap { value, cap } => {
                write!(f, "gross {value} exceeds seam guard cap {cap}")
            }
            Self::GasExceedsCap { value, cap } => {
                write!(f, "gas {value} exceeds seam guard cap {cap}")
            }
            Self::GasPriceExceedsCap { value, cap } => {
                write!(f, "gas price {value} exceeds seam guard cap {cap}")
            }
        }
    }
}

impl std::error::Error for OrderIndexError {}

/// Validate a point against the seam guard instead of clamping it.
#[inline]
pub(crate) fn validate_point(gas: U256, gross: U256) -> Result<(U256, U256), OrderIndexError> {
    if gas > GAS_CAP {
        return Err(OrderIndexError::GasExceedsCap {
            value: gas,
            cap: GAS_CAP,
        });
    }
    if gross > GROSS_CAP {
        return Err(OrderIndexError::GrossExceedsCap {
            value: gross,
            cap: GROSS_CAP,
        });
    }
    Ok((gas, gross))
}

/// Validate a query gas price against the seam guard.
#[inline]
pub(crate) fn validate_gas_price(x: U256) -> Result<(), OrderIndexError> {
    if x > X_CAP {
        return Err(OrderIndexError::GasPriceExceedsCap {
            value: x,
            cap: X_CAP,
        });
    }
    Ok(())
}

/// `net(X) = gross - gas * X` as an exact `I256`.
///
/// Callers validate `gas <= GAS_CAP` and `X <= X_CAP`, so the signed product
/// is at most `2^240` and the difference fits `I256` exactly.
#[inline]
pub(crate) fn net_of(gross: U256, gas: U256, x: U256) -> I256 {
    I256::from_raw(gross) - I256::from_raw(gas) * I256::from_raw(x)
}

/// An order index over path results, ranked by net profit.
///
/// `Id` is an opaque, copyable key the caller uses to resolve a result back to
/// a path; the index only ranks ids. Every implementation must satisfy the
/// contract that `top_k(X, k)` and `best(X)` select the true `k`/1 most
/// net-profitable ids at gas price `X` (documented in each impl's raw invariant
/// tests).
pub trait OrderIndex<Id> {
    /// Insert (or, if `id` already present, re-rank) a result.
    ///
    /// # Errors
    /// [`OrderIndexError`] when `gas` or `gross` exceeds the seam-guard cap.
    fn insert(&mut self, id: Id, gas: U256, gross: U256) -> Result<(), OrderIndexError>;

    /// Remove a result by id. Returns whether it was present.
    fn remove(&mut self, id: &Id) -> bool;

    /// Re-rank an existing result. Returns whether the id existed.
    ///
    /// # Errors
    /// [`OrderIndexError`] when `gas` or `gross` exceeds the seam-guard cap.
    fn update(&mut self, id: Id, gas: U256, gross: U256) -> Result<bool, OrderIndexError>;

    /// The single most net-profitable id at gas price `X`.
    ///
    /// # Errors
    /// [`OrderIndexError`] when `X` exceeds the seam-guard cap.
    fn best(&self, x: U256) -> Result<Option<Id>, OrderIndexError>;

    /// The exact top-`k` ids by net at `X`, descending (ties by ascending id).
    ///
    /// # Errors
    /// [`OrderIndexError`] when `X` exceeds the seam-guard cap.
    fn top_k(&self, x: U256, k: usize) -> Result<Vec<Id>, OrderIndexError>;

    /// The exact top-`k` ids by net at `X`, but only among results whose net is
    /// `>= min_net` — the **per-block profit floor** housekeeping control (a
    /// `min_net` that depends on the current block's `X`, not a static wei
    /// floor). Same ordering (net desc, id asc) as `top_k`.
    ///
    /// # Errors
    /// [`OrderIndexError`] when `X` exceeds the seam-guard cap.
    fn top_k_floor(&self, x: U256, k: usize, min_net: I256) -> Result<Vec<Id>, OrderIndexError>;

    /// Number of stored results.
    fn len(&self) -> usize;

    /// Whether the index is empty.
    fn is_empty(&self) -> bool;
}

/// A generic bound for ids usable across implementations.
pub trait IdKey: Copy + Eq + Hash + Debug + Ord + 'static {}
impl<T: Copy + Eq + Hash + Debug + Ord + 'static> IdKey for T {}
