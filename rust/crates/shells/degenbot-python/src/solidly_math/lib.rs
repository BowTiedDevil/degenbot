//! `PyO3` wrappers for the Solidly / Aerodrome / Camelot stable-pool math.
//!
//! Thin binding layer that extracts Python arguments, calls the pure Rust core
//! (`degenbot_math::solidly`), and converts results back to Python `int`s.
//! Mirrors `balancer_math::lib` and `curve_math::lib` — `extract_u256` /
//! `u256_to_py_obj` round-trip helpers, an `solidly_err` error translator, and
//! one `#[pyfunction]` per wrapped entrypoint.

use crate::prelude::*;
use alloy::primitives::U256;
use degenbot_math::solidly::SolidlyMathError;
use pyo3::{exceptions::PyValueError, PyTypeInfo};

type PyObject = pyo3::Py<pyo3::PyAny>;

use crate::conversion::alloy as alloy_py;

/// Extract a Python `int` (or `bytes`) into a `U256`.
///
/// Mirrors `balancer_math::lib::extract_u256` /
/// `curve_math::lib::extract_u256` — small ints fast-path through
/// `u64`/`u128`; arbitrary-precision Python ints round-trip via `to_bytes`.
fn extract_u256(obj: &Bound<'_, PyAny>) -> PyResult<U256> {
    if let Ok(v) = obj.extract::<u64>() {
        return Ok(U256::from(v));
    }
    if let Ok(v) = obj.extract::<u128>() {
        return Ok(U256::from(v));
    }
    let py = obj.py();
    if obj.is_instance(&pyo3::types::PyInt::type_object(py))? {
        let kwargs = pyo3::types::PyDict::new(py);
        kwargs.set_item("signed", false)?;
        let bytes_obj = obj.call_method("to_bytes", (32, "big"), Some(&kwargs))?;
        let bytes: &[u8] = bytes_obj.extract()?;
        if bytes.len() != 32 {
            return Err(PyValueError::new_err("to_bytes returned unexpected length"));
        }
        let mut arr = [0u8; 32];
        arr.copy_from_slice(bytes);
        Ok(U256::from_be_bytes(arr))
    } else {
        Err(PyValueError::new_err("Expected int"))
    }
}

/// Convert a `U256` into a Python `int`.
fn u256_to_py_obj(py: Python<'_>, v: U256) -> PyResult<PyObject> {
    Ok(alloy_py::u256_to_py(py, &v)?.unbind())
}

/// Translate a [`SolidlyMathError`] into the matching Python exception.
///
/// Each variant names a revert the deployed pair can raise:
/// - `Overflow` (the contract's `require(x <= type(uint256).max)` guard on the
///   widened multiply) surfaces as a `ValueError` carrying the
///   `"EVM Revert: Not a valid uint256"` revert string.
/// - `InvalidTokenIn` surfaces as `ValueError` (the `DegenbotValueError`
///   parent class).
/// - `DidNotConverge` (the Newton solve's `"Failed to converge on a value for
///   y"` revert) surfaces as `ValueError` (the binding matches the
///   curve/balancer pattern of converting revert-tagged errors to
///   `ValueError`).
/// - `InsufficientOutputAmount` (the on-chain Solidly `getAmountIn` revert
///   `INSUFFICIENT_OUTPUT_AMOUNT`) surfaces as `ValueError` carrying the
///   Solidity revert string — matches how the on-chain pair reverts for a
///   zero `amountOut` rather than silently returning a wrong input.
fn solidly_err(e: SolidlyMathError) -> PyErr {
    match e {
        SolidlyMathError::Overflow => PyValueError::new_err("EVM Revert: Not a valid uint256"),
        SolidlyMathError::InvalidTokenIn => PyValueError::new_err("Invalid token_in identifier"),
        SolidlyMathError::DidNotConverge => {
            PyValueError::new_err("EVM Revert: Failed to converge on a value for y")
        }
        SolidlyMathError::InsufficientOutputAmount => {
            PyValueError::new_err("EVM Revert: INSUFFICIENT_OUTPUT_AMOUNT")
        }
    }
}

/// `calc_d` — the Solidly stable `D = 3*x0*y^2 + x0^3*y` analytic.
///
/// # Errors
///
/// Only surfaces `PyErr` if the result-`int` conversion fails (vanishingly
/// rare — the value is always a valid `uint256`).
#[pyfunction]
pub fn calc_d(x0: &Bound<'_, PyAny>, y: &Bound<'_, PyAny>) -> PyResult<PyObject> {
    let py = x0.py();
    let result = degenbot_math::solidly::calc_d(extract_u256(x0)?, extract_u256(y)?);
    u256_to_py_obj(py, result)
}

/// `calc_k` — the Solidly/Aerodrome invariant `k = a*b` over
/// decimal-scaled reserves. Surfaces the deployed-contract's
/// `InvalidUint256` revert as a `ValueError` carrying the revert string.
///
/// # Errors
///
/// Returns `ValueError` ("EVM Revert: Not a valid uint256") on overflow.
#[pyfunction]
pub fn calc_k(
    balance_0: &Bound<'_, PyAny>,
    balance_1: &Bound<'_, PyAny>,
    decimals_0: &Bound<'_, PyAny>,
    decimals_1: &Bound<'_, PyAny>,
) -> PyResult<PyObject> {
    let py = balance_0.py();
    let result = degenbot_math::solidly::calc_k(
        extract_u256(balance_0)?,
        extract_u256(balance_1)?,
        extract_u256(decimals_0)?,
        extract_u256(decimals_1)?,
    )
    .map_err(solidly_err)?;
    u256_to_py_obj(py, result)
}

/// `calc_f` — the Solidly/Aerodrome invariant `f(x0, y) = x0*y^3 + x0^3*y`.
///
/// # Errors
///
/// Only surfaces `PyErr` if the result-`int` conversion fails.
#[pyfunction]
pub fn calc_f(x0: &Bound<'_, PyAny>, y: &Bound<'_, PyAny>) -> PyResult<PyObject> {
    let py = x0.py();
    let result = degenbot_math::solidly::calc_f(extract_u256(x0)?, extract_u256(y)?);
    u256_to_py_obj(py, result)
}

/// `camelot_f` — the Camelot-variant invariant `f(x0, y)`.
///
/// # Errors
///
/// Only surfaces `PyErr` if the result-`int` conversion fails.
#[pyfunction]
pub fn camelot_f(x0: &Bound<'_, PyAny>, y: &Bound<'_, PyAny>) -> PyResult<PyObject> {
    let py = x0.py();
    let result = degenbot_math::solidly::f_camelot(extract_u256(x0)?, extract_u256(y)?);
    u256_to_py_obj(py, result)
}

/// `camelot_k` — the Camelot-variant `k = a*b` invariant.
///
/// # Errors
///
/// Returns `ValueError` on overflow.
#[pyfunction]
pub fn camelot_k(
    balance_0: &Bound<'_, PyAny>,
    balance_1: &Bound<'_, PyAny>,
    decimals_0: &Bound<'_, PyAny>,
    decimals_1: &Bound<'_, PyAny>,
) -> PyResult<PyObject> {
    let py = balance_0.py();
    let result = degenbot_math::solidly::k_camelot(
        extract_u256(balance_0)?,
        extract_u256(balance_1)?,
        extract_u256(decimals_0)?,
        extract_u256(decimals_1)?,
    )
    .map_err(solidly_err)?;
    u256_to_py_obj(py, result)
}

/// `get_y_solidly` — Newton's-method `y` solve for the Solidly/Aerodrome
/// invariant. Direct port of the deployed `Pool.sol`'s `get_y`.
///
/// # Errors
///
/// Returns `ValueError` on non-convergence (after 255 iterations) or overflow.
#[pyfunction(signature = (x0, xy, y, decimals_0, decimals_1))]
pub fn get_y_solidly(
    x0: &Bound<'_, PyAny>,
    xy: &Bound<'_, PyAny>,
    y: &Bound<'_, PyAny>,
    decimals_0: &Bound<'_, PyAny>,
    decimals_1: &Bound<'_, PyAny>,
) -> PyResult<PyObject> {
    let py = x0.py();
    let result = degenbot_math::solidly::get_y_solidly(
        extract_u256(x0)?,
        extract_u256(xy)?,
        extract_u256(y)?,
        extract_u256(decimals_0)?,
        extract_u256(decimals_1)?,
    )
    .map_err(solidly_err)?;
    u256_to_py_obj(py, result)
}

/// `camelot_get_y_camelot` — Newton's-method `y` solve for the Camelot
/// invariant. Direct port of the deployed Camelot pool's `get_y_camelot`.
/// Takes `x_0, xy, y_seed` (the decimals pair plays no part in the solve).
///
/// # Errors
///
/// Raises the deployed contract's own reverts: `ValueError` when the Newton
/// walk exhausts its 255-iteration cap ("Failed to converge on a value for y"),
/// or when the inner `calc_d` overflow guard refuses.
#[pyfunction(signature = (x_0, xy, y))]
pub fn camelot_get_y_camelot(
    x_0: &Bound<'_, PyAny>,
    xy: &Bound<'_, PyAny>,
    y: &Bound<'_, PyAny>,
) -> PyResult<PyObject> {
    let py = x_0.py();
    let result = degenbot_math::solidly::get_y_camelot(
        extract_u256(x_0)?,
        extract_u256(xy)?,
        extract_u256(y)?,
    )
    .map_err(solidly_err)?;
    u256_to_py_obj(py, result)
}

/// `calc_exact_in_volatile` — Solidly volatile (`x*y >= k`) amount-out.
/// Direct port of the deployed `Pool.sol`'s volatile `getAmountOut`.
///
/// # Errors
///
/// Returns `ValueError` ("Invalid `token_in` identifier") if `token_in` is not
/// 0 or 1.
#[pyfunction(signature = (amount_in, token_in, reserves_0, reserves_1, fee_numer, fee_denom))]
pub fn calc_exact_in_volatile(
    amount_in: &Bound<'_, PyAny>,
    token_in: u8,
    reserves_0: &Bound<'_, PyAny>,
    reserves_1: &Bound<'_, PyAny>,
    fee_numer: &Bound<'_, PyAny>,
    fee_denom: &Bound<'_, PyAny>,
) -> PyResult<PyObject> {
    let py = amount_in.py();
    let result = degenbot_math::solidly::calc_exact_in_volatile(
        extract_u256(amount_in)?,
        token_in,
        extract_u256(reserves_0)?,
        extract_u256(reserves_1)?,
        extract_u256(fee_numer)?,
        extract_u256(fee_denom)?,
    )
    .map_err(solidly_err)?;
    u256_to_py_obj(py, result)
}

/// `calc_exact_in_stable_solidly` — Solidly / Aerodrome stable
/// amount-out. Pre-baked variant using `calc_k` + `get_y_solidly`.
///
/// # Errors
///
/// Returns `ValueError` on invalid `token_in`, overflow, or non-convergence.
#[pyfunction(signature = (amount_in, token_in, reserves_0, reserves_1, decimals_0, decimals_1, fee_numer, fee_denom))]
#[expect(clippy::too_many_arguments)]
pub fn calc_exact_in_stable_solidly(
    amount_in: &Bound<'_, PyAny>,
    token_in: u8,
    reserves_0: &Bound<'_, PyAny>,
    reserves_1: &Bound<'_, PyAny>,
    decimals_0: &Bound<'_, PyAny>,
    decimals_1: &Bound<'_, PyAny>,
    fee_numer: &Bound<'_, PyAny>,
    fee_denom: &Bound<'_, PyAny>,
) -> PyResult<PyObject> {
    let py = amount_in.py();
    let result = degenbot_math::solidly::calc_exact_in_stable_solidly(
        extract_u256(amount_in)?,
        token_in,
        extract_u256(reserves_0)?,
        extract_u256(reserves_1)?,
        extract_u256(decimals_0)?,
        extract_u256(decimals_1)?,
        extract_u256(fee_numer)?,
        extract_u256(fee_denom)?,
    )
    .map_err(solidly_err)?;
    u256_to_py_obj(py, result)
}

/// `calc_exact_out_stable_solidly` — Solidly / Aerodrome stable
/// amount-in (the inverse of `calc_exact_in_stable_solidly`). Pre-baked
/// variant using `calc_k` + `get_y_solidly`.
///
/// # Errors
///
/// Returns `ValueError` on invalid `token_in`, overflow, or non-convergence.
#[pyfunction(signature = (amount_out, token_in, reserves_0, reserves_1, decimals_0, decimals_1, fee_numer, fee_denom))]
#[expect(clippy::too_many_arguments)]
pub fn calc_exact_out_stable_solidly(
    amount_out: &Bound<'_, PyAny>,
    token_in: u8,
    reserves_0: &Bound<'_, PyAny>,
    reserves_1: &Bound<'_, PyAny>,
    decimals_0: &Bound<'_, PyAny>,
    decimals_1: &Bound<'_, PyAny>,
    fee_numer: &Bound<'_, PyAny>,
    fee_denom: &Bound<'_, PyAny>,
) -> PyResult<PyObject> {
    let py = amount_out.py();
    let result = degenbot_math::solidly::calc_exact_out_stable_solidly(
        extract_u256(amount_out)?,
        token_in,
        extract_u256(reserves_0)?,
        extract_u256(reserves_1)?,
        extract_u256(decimals_0)?,
        extract_u256(decimals_1)?,
        extract_u256(fee_numer)?,
        extract_u256(fee_denom)?,
    )
    .map_err(solidly_err)?;
    u256_to_py_obj(py, result)
}

/// `calc_exact_in_stable_camelot` — Camelot stable amount-out.
/// Pre-baked variant using `k_camelot` + `get_y_camelot`.
///
/// # Errors
///
/// Returns `ValueError` on invalid `token_in`, overflow, or non-convergence.
#[pyfunction(signature = (amount_in, token_in, reserves_0, reserves_1, decimals_0, decimals_1, fee_numer, fee_denom))]
#[expect(clippy::too_many_arguments)]
pub fn calc_exact_in_stable_camelot(
    amount_in: &Bound<'_, PyAny>,
    token_in: u8,
    reserves_0: &Bound<'_, PyAny>,
    reserves_1: &Bound<'_, PyAny>,
    decimals_0: &Bound<'_, PyAny>,
    decimals_1: &Bound<'_, PyAny>,
    fee_numer: &Bound<'_, PyAny>,
    fee_denom: &Bound<'_, PyAny>,
) -> PyResult<PyObject> {
    let py = amount_in.py();
    let result = degenbot_math::solidly::calc_exact_in_stable_camelot(
        extract_u256(amount_in)?,
        token_in,
        extract_u256(reserves_0)?,
        extract_u256(reserves_1)?,
        extract_u256(decimals_0)?,
        extract_u256(decimals_1)?,
        extract_u256(fee_numer)?,
        extract_u256(fee_denom)?,
    )
    .map_err(solidly_err)?;
    u256_to_py_obj(py, result)
}

/// The `degenbot._ffi.solidly_math` Python submodule (declarative
/// `#[pymodule]`), carrying the Solidly / Aerodrome / Camelot stable-math
/// pyfunctions. The companion `src/degenbot/aerodrome/math/` package
/// re-exports these as the stable import path, decoupling Python consumers
/// from `degenbot._ffi`. The parent module registers the submodule itself;
/// the `sys.modules` entry lives in the parent's shared helper.
#[pymodule(submodule)]
#[pyo3(module = "degenbot._ffi")]
pub mod solidly_math {
    #[pymodule_export]
    use super::{
        calc_d, calc_exact_in_stable_camelot, calc_exact_in_stable_solidly, calc_exact_in_volatile,
        calc_exact_out_stable_solidly, calc_f, calc_k, camelot_f, camelot_get_y_camelot, camelot_k,
        get_y_solidly,
    };
}

#[cfg(test)]
mod tests {
    use super::solidly_err;
    use degenbot_math::solidly::SolidlyMathError;
    use pyo3::exceptions::{PyValueError, PyZeroDivisionError};
    use pyo3::Python;

    #[test]
    fn solidly_overflow_surfaces_as_value_error_not_zero_division_error() {
        Python::attach(|py| {
            let err = solidly_err(SolidlyMathError::Overflow);
            assert!(
                err.is_instance_of::<PyValueError>(py),
                "an overflow is a ValueError carrying the revert string"
            );
            assert!(
                !err.is_instance_of::<PyZeroDivisionError>(py),
                "an overflow is never a ZeroDivisionError"
            );
        });
    }
}
