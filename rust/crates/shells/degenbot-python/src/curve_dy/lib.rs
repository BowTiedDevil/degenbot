//! `PyO3` binding for the Curve `get_dy` calculator layer.
//!
//! The Python companion (`CurveStableswapPool`) keeps its I/O orchestration
//! (`_resolve_calculation_inputs_via_io`, amp/rates/xp, provider fetches) but
//! delegates the **pure swap calculation** here. `DyCalculationInputs` is a
//! mutable builder python-class the companion fills; `calculate_dy` /
//! `calculate_dy_underlying` then call the `degenbot-curve-math` core.

use crate::prelude::*;
use alloy::primitives::{Address, U256};
use degenbot_math::curve::curve_dy_calculator::{
    calculate_dy as core_calculate_dy, calculate_dy_underlying as core_calculate_dy_underlying,
    CurveBasePoolPort as CoreBasePort, CurveSwapError, DyCalculationInputs as CoreInputs,
    MetapoolRateStyle, MetapoolUnderlyingStyle, SwapStyle,
};
use pyo3::{
    exceptions::PyValueError,
    types::{PyDict, PyList},
    PyTypeInfo,
};

type PyObject = pyo3::Py<pyo3::PyAny>;

use crate::conversion::alloy as alloy_py;

/// Extract a Python `int` (or `bytes`) into a `U256`.
fn extract_u256(obj: &Bound<'_, PyAny>) -> PyResult<U256> {
    if let Ok(v) = obj.extract::<u64>() {
        return Ok(U256::from(v));
    }
    if let Ok(v) = obj.extract::<u128>() {
        return Ok(U256::from(v));
    }
    let py = obj.py();
    if obj.is_instance(&pyo3::types::PyInt::type_object(py))? {
        let kwargs = PyDict::new(py);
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

/// Extract a Python `list[int]` into `Vec<U256>`.
fn extract_u256_vec(obj: &Bound<'_, PyAny>) -> PyResult<Vec<U256>> {
    let list = obj.cast::<PyList>()?;
    let mut out = Vec::with_capacity(list.len());
    for item in list.iter() {
        out.push(extract_u256(&item)?);
    }
    Ok(out)
}

/// Convert a `U256` into a Python `int`.
fn u256_to_py_obj(py: Python<'_>, v: U256) -> PyResult<PyObject> {
    Ok(alloy_py::u256_to_py(py, &v)?.unbind())
}

/// Decode one Curve strategy byte into its typed axis — the ONE conversion site
/// for the builder's setters.
///
/// The setters keep their `u8` FFI signature (the Python `DyCalculationInputs`
/// carries the enum `.value`s), so this is where a byte becomes an enum. An
/// unmapped byte names no axis: it raises instead of defaulting, because a
/// defaulted axis would silently change which arithmetic the calculator runs.
fn style_axis<T>(byte: u8, axis: &'static str, decode: fn(u8) -> Option<T>) -> PyResult<T> {
    decode(byte).ok_or_else(|| PyValueError::new_err(format!("Unknown {axis}: {byte}")))
}

/// Translate a `CurveSwapError` into a Python exception. Invariant failures
/// surface as `ValueError` (the Python `DyCalculator` re-wraps those as
/// `EVMRevertError`); wiring failures surface as `TypeError`/`ValueError`.
fn curve_swap_err(e: CurveSwapError) -> PyErr {
    match e {
        CurveSwapError::Invariant(inner) => PyValueError::new_err(format!("{inner:?}")),
        CurveSwapError::NotMetapool => {
            PyValueError::new_err("underlying calc requires a base pool")
        }
        other => PyValueError::new_err(other.to_string()),
    }
}

/// Extension helper: default (empty) core inputs the builder fills in.
fn empty_inputs() -> CoreInputs {
    CoreInputs {
        precision: U256::ZERO,
        fee_denominator: U256::ZERO,
        fee: U256::ZERO,
        n_coins: 0,
        balances: Vec::new(),
        rate_multipliers: Vec::new(),
        precision_multipliers: Vec::new(),
        offpeg_fee_multiplier: U256::ZERO,
        fee_gamma: U256::ZERO,
        mid_fee: U256::ZERO,
        out_fee: U256::ZERO,
        address: Address::ZERO,
        resolved_rates: Vec::new(),
        xp: Vec::new(),
        block_number: 0,
        block_timestamp: 0,
        amp: U256::ZERO,
        d_variant: degenbot_math::curve::DVariant::Standard,
        y_variant: degenbot_math::curve::YVariant::Standard,
        a_precision: U256::ZERO,
        swap_style: SwapStyle::Standard,
        metapool: false,
        metapool_rate_style: MetapoolRateStyle::Standard,
        metapool_underlying_style: MetapoolUnderlyingStyle::Standard,
        d: None,
        gamma: None,
        price_scale: None,
        live_balances: None,
        admin_balances: None,
        effective_balances: None,
        virtual_price: None,
        scaled_redemption_price: None,
    }
}

/// Required snapshot fields the calculator cannot invent a default for.
/// Each setter marks its bit; a snapshot missing one refuses at `calculate_dy`.
const REQUIRED_PRECISION: u32 = 1 << 0;
const REQUIRED_FEE_DENOMINATOR: u32 = 1 << 1;
const REQUIRED_FEE: u32 = 1 << 2;
const REQUIRED_N_COINS: u32 = 1 << 3;
const REQUIRED_BALANCES: u32 = 1 << 4;
const REQUIRED_RATE_MULTIPLIERS: u32 = 1 << 5;
const REQUIRED_PRECISION_MULTIPLIERS: u32 = 1 << 6;
const REQUIRED_RESOLVED_RATES: u32 = 1 << 7;
const REQUIRED_XP: u32 = 1 << 8;
const REQUIRED_AMP: u32 = 1 << 9;
const REQUIRED_D_VARIANT: u32 = 1 << 10;
const REQUIRED_Y_VARIANT: u32 = 1 << 11;
const REQUIRED_A_PRECISION: u32 = 1 << 12;
const REQUIRED_SWAP_STYLE: u32 = 1 << 13;
const REQUIRED_METAPOOL: u32 = 1 << 14;
const REQUIRED_METAPOOL_RATE_STYLE: u32 = 1 << 15;
const REQUIRED_METAPOOL_UNDERLYING_STYLE: u32 = 1 << 16;
const REQUIRED_FIELDS: [(u32, &str); 17] = [
    (REQUIRED_PRECISION, "precision"),
    (REQUIRED_FEE_DENOMINATOR, "fee_denominator"),
    (REQUIRED_FEE, "fee"),
    (REQUIRED_N_COINS, "n_coins"),
    (REQUIRED_BALANCES, "balances"),
    (REQUIRED_RATE_MULTIPLIERS, "rate_multipliers"),
    (REQUIRED_PRECISION_MULTIPLIERS, "precision_multipliers"),
    (REQUIRED_RESOLVED_RATES, "resolved_rates"),
    (REQUIRED_XP, "xp"),
    (REQUIRED_AMP, "amp"),
    (REQUIRED_D_VARIANT, "d_variant"),
    (REQUIRED_Y_VARIANT, "y_variant"),
    (REQUIRED_A_PRECISION, "a_precision"),
    (REQUIRED_SWAP_STYLE, "swap_style"),
    (REQUIRED_METAPOOL, "metapool"),
    (REQUIRED_METAPOOL_RATE_STYLE, "metapool_rate_style"),
    (
        REQUIRED_METAPOOL_UNDERLYING_STYLE,
        "metapool_underlying_style",
    ),
];

/// A mutable builder for the pure [`CoreInputs`] snapshot the calculator reads.
///
/// The Python companion fills each field via setters (named after the
/// `DyCalculationInputs` dataclass), then passes it to `calculate_dy` /
/// `calculate_dy_underlying`. The builder tracks which required fields were
/// set so an incomplete snapshot is refused instead of computing with zeros.
#[pyclass(module = "degenbot._ffi.curve_dy")]
pub struct DyCalculationInputs {
    inner: CoreInputs,
    fields_set: u32,
}

impl DyCalculationInputs {
    fn mark(&mut self, field: u32) {
        self.fields_set |= field;
    }

    /// Refuse a snapshot that never received every required field.
    ///
    /// # Errors
    ///
    /// `ValueError` naming the missing fields.
    fn validate(&self) -> PyResult<()> {
        let missing: Vec<&str> = REQUIRED_FIELDS
            .iter()
            .filter(|(bit, _)| self.fields_set & bit == 0)
            .map(|(_, name)| *name)
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        Err(PyValueError::new_err(format!(
            "incomplete DyCalculationInputs: missing {}",
            missing.join(", ")
        )))
    }
}

#[pymethods]
impl DyCalculationInputs {
    /// Create an empty snapshot; the companion sets every required field.
    #[new]
    fn py_new() -> Self {
        Self {
            inner: empty_inputs(),
            fields_set: 0,
        }
    }

    #[setter]
    fn set_precision(&mut self, v: &Bound<'_, PyAny>) -> PyResult<()> {
        self.inner.precision = extract_u256(v)?;
        self.mark(REQUIRED_PRECISION);
        Ok(())
    }
    #[setter]
    fn set_fee_denominator(&mut self, v: &Bound<'_, PyAny>) -> PyResult<()> {
        self.inner.fee_denominator = extract_u256(v)?;
        self.mark(REQUIRED_FEE_DENOMINATOR);
        Ok(())
    }
    #[setter]
    fn set_fee(&mut self, v: &Bound<'_, PyAny>) -> PyResult<()> {
        self.inner.fee = extract_u256(v)?;
        self.mark(REQUIRED_FEE);
        Ok(())
    }
    #[setter]
    fn set_n_coins(&mut self, v: usize) {
        self.inner.n_coins = v;
        self.mark(REQUIRED_N_COINS);
    }
    #[setter]
    fn set_balances(&mut self, v: &Bound<'_, PyAny>) -> PyResult<()> {
        self.inner.balances = extract_u256_vec(v)?;
        self.mark(REQUIRED_BALANCES);
        Ok(())
    }
    #[setter]
    fn set_rate_multipliers(&mut self, v: &Bound<'_, PyAny>) -> PyResult<()> {
        self.inner.rate_multipliers = extract_u256_vec(v)?;
        self.mark(REQUIRED_RATE_MULTIPLIERS);
        Ok(())
    }
    #[setter]
    fn set_precision_multipliers(&mut self, v: &Bound<'_, PyAny>) -> PyResult<()> {
        self.inner.precision_multipliers = extract_u256_vec(v)?;
        self.mark(REQUIRED_PRECISION_MULTIPLIERS);
        Ok(())
    }
    #[setter]
    fn set_offpeg_fee_multiplier(&mut self, v: &Bound<'_, PyAny>) -> PyResult<()> {
        self.inner.offpeg_fee_multiplier = extract_u256(v)?;
        Ok(())
    }
    #[setter]
    fn set_fee_gamma(&mut self, v: &Bound<'_, PyAny>) -> PyResult<()> {
        self.inner.fee_gamma = extract_u256(v)?;
        Ok(())
    }
    #[setter]
    fn set_mid_fee(&mut self, v: &Bound<'_, PyAny>) -> PyResult<()> {
        self.inner.mid_fee = extract_u256(v)?;
        Ok(())
    }
    #[setter]
    fn set_out_fee(&mut self, v: &Bound<'_, PyAny>) -> PyResult<()> {
        self.inner.out_fee = extract_u256(v)?;
        Ok(())
    }
    #[setter]
    fn set_address(&mut self, v: &str) -> PyResult<()> {
        self.inner.address = v
            .parse()
            .map_err(|_| PyValueError::new_err("invalid address"))?;
        Ok(())
    }
    #[setter]
    fn set_resolved_rates(&mut self, v: &Bound<'_, PyAny>) -> PyResult<()> {
        self.inner.resolved_rates = extract_u256_vec(v)?;
        self.mark(REQUIRED_RESOLVED_RATES);
        Ok(())
    }
    #[setter]
    fn set_xp(&mut self, v: &Bound<'_, PyAny>) -> PyResult<()> {
        self.inner.xp = extract_u256_vec(v)?;
        self.mark(REQUIRED_XP);
        Ok(())
    }
    #[setter]
    fn set_block_number(&mut self, v: u64) {
        self.inner.block_number = v;
    }
    #[setter]
    fn set_block_timestamp(&mut self, v: u64) {
        self.inner.block_timestamp = v;
    }
    #[setter]
    fn set_amp(&mut self, v: &Bound<'_, PyAny>) -> PyResult<()> {
        self.inner.amp = extract_u256(v)?;
        self.mark(REQUIRED_AMP);
        Ok(())
    }
    #[setter]
    fn set_d_variant(&mut self, v: u8) -> PyResult<()> {
        self.inner.d_variant =
            style_axis(v, "d_variant", degenbot_math::curve::DVariant::try_from_u8)?;
        self.mark(REQUIRED_D_VARIANT);
        Ok(())
    }
    #[setter]
    fn set_y_variant(&mut self, v: u8) -> PyResult<()> {
        self.inner.y_variant =
            style_axis(v, "y_variant", degenbot_math::curve::YVariant::try_from_u8)?;
        self.mark(REQUIRED_Y_VARIANT);
        Ok(())
    }
    #[setter]
    fn set_a_precision(&mut self, v: &Bound<'_, PyAny>) -> PyResult<()> {
        self.inner.a_precision = extract_u256(v)?;
        self.mark(REQUIRED_A_PRECISION);
        Ok(())
    }
    #[setter]
    fn set_swap_style(&mut self, v: u8) -> PyResult<()> {
        self.inner.swap_style = style_axis(v, "swap_style", SwapStyle::try_from_u8)?;
        self.mark(REQUIRED_SWAP_STYLE);
        Ok(())
    }
    #[setter]
    fn set_metapool(&mut self, v: bool) {
        self.inner.metapool = v;
        self.mark(REQUIRED_METAPOOL);
    }
    #[setter]
    fn set_metapool_rate_style(&mut self, v: u8) -> PyResult<()> {
        self.inner.metapool_rate_style =
            style_axis(v, "metapool_rate_style", MetapoolRateStyle::try_from_u8)?;
        self.mark(REQUIRED_METAPOOL_RATE_STYLE);
        Ok(())
    }
    #[setter]
    fn set_metapool_underlying_style(&mut self, v: u8) -> PyResult<()> {
        self.inner.metapool_underlying_style = style_axis(
            v,
            "metapool_underlying_style",
            MetapoolUnderlyingStyle::try_from_u8,
        )?;
        self.mark(REQUIRED_METAPOOL_UNDERLYING_STYLE);
        Ok(())
    }
    #[setter]
    fn set_d(&mut self, v: Option<&Bound<'_, PyAny>>) -> PyResult<()> {
        self.inner.d = v.map(extract_u256).transpose()?;
        Ok(())
    }
    #[setter]
    fn set_gamma(&mut self, v: Option<&Bound<'_, PyAny>>) -> PyResult<()> {
        self.inner.gamma = v.map(extract_u256).transpose()?;
        Ok(())
    }
    #[setter]
    fn set_price_scale(&mut self, v: Option<&Bound<'_, PyAny>>) -> PyResult<()> {
        self.inner.price_scale = v.map(extract_u256_vec).transpose()?;
        Ok(())
    }
    #[setter]
    fn set_effective_balances(&mut self, v: Option<&Bound<'_, PyAny>>) -> PyResult<()> {
        self.inner.effective_balances = v.map(extract_u256_vec).transpose()?;
        Ok(())
    }
    #[setter]
    fn set_virtual_price(&mut self, v: Option<&Bound<'_, PyAny>>) -> PyResult<()> {
        self.inner.virtual_price = v.map(extract_u256).transpose()?;
        Ok(())
    }
    #[setter]
    fn set_scaled_redemption_price(&mut self, v: Option<&Bound<'_, PyAny>>) -> PyResult<()> {
        self.inner.scaled_redemption_price = v.map(extract_u256).transpose()?;
        Ok(())
    }
}

/// A Rust [`CoreBasePort`] adapter that delegates to a Python base-pool object.
///
/// The Python `_LazyBasePool` / `CurveStableswapPool` base pool satisfies the
/// Python `BasePoolPort` Protocol surface; this adapter calls those same
/// methods (via `Python::attach`) so `calculate_dy_underlying` can recurse
/// through it.
struct PyBasePoolPort {
    obj: Py<PyAny>,
}

/// Map a Python-side failure into a recoverable base-pool error carrying the
/// Python error's own message, rather than fabricating a protocol verdict.
fn base_err(context: &str, error: &impl std::fmt::Display) -> CurveSwapError {
    CurveSwapError::BasePoolDelegate(format!("python base pool {context}: {error}"))
}

impl CoreBasePort for PyBasePoolPort {
    fn token_count(&self) -> Result<usize, CurveSwapError> {
        Python::attach(|py| {
            let tokens = self
                .obj
                .getattr(py, "tokens")
                .map_err(|error| base_err("tokens", &error))?;
            if let Ok(list) = tokens.extract::<Bound<'_, PyList>>(py) {
                return Ok(list.len());
            }
            if let Ok(tuple) = tokens.extract::<Bound<'_, pyo3::types::PyTuple>>(py) {
                return Ok(tuple.len());
            }
            Err(CurveSwapError::BasePoolDelegate(
                "python base pool tokens is neither a list nor a tuple".to_string(),
            ))
        })
    }

    fn fee(&self) -> Result<U256, CurveSwapError> {
        Python::attach(|py| {
            let value = self
                .obj
                .getattr(py, "fee")
                .map_err(|error| base_err("fee", &error))?
                .extract::<u128>(py)
                .map_err(|error| base_err("fee", &error))?;
            Ok(U256::from(value))
        })
    }

    fn calc_token_amount(&self, amounts: &[U256], block: u64) -> Result<U256, CurveSwapError> {
        Python::attach(|py| {
            let amount_pys: PyResult<Vec<PyObject>> =
                amounts.iter().map(|v| u256_to_py_obj(py, *v)).collect();
            let amount_pys = amount_pys.map_err(|error| base_err("calc_token_amount", &error))?;
            let amounts_list = PyList::new(py, amount_pys)
                .map_err(|error| base_err("calc_token_amount", &error))?;
            let kwargs = PyDict::new(py);
            kwargs
                .set_item("amounts", &amounts_list)
                .map_err(|error| base_err("calc_token_amount", &error))?;
            kwargs
                .set_item("deposit", true)
                .map_err(|error| base_err("calc_token_amount", &error))?;
            kwargs
                .set_item("block_identifier", block)
                .map_err(|error| base_err("calc_token_amount", &error))?;
            let res = self
                .obj
                .call_method(py, "calc_token_amount", (), Some(&kwargs))
                .map_err(|error| base_err("calc_token_amount", &error))?;
            let bound = res
                .extract::<Bound<'_, PyAny>>(py)
                .map_err(|error| base_err("calc_token_amount", &error))?;
            extract_u256(&bound).map_err(|error| base_err("calc_token_amount", &error))
        })
    }

    fn get_dy(&self, i: usize, j: usize, dx: U256, block: u64) -> Result<U256, CurveSwapError> {
        Python::attach(|py| {
            let kwargs = PyDict::new(py);
            kwargs
                .set_item("i", i)
                .map_err(|error| base_err("get_dy", &error))?;
            kwargs
                .set_item("j", j)
                .map_err(|error| base_err("get_dy", &error))?;
            let dx_py =
                alloy_py::u256_to_py(py, &dx).map_err(|error| base_err("get_dy", &error))?;
            kwargs
                .set_item("dx", &dx_py)
                .map_err(|error| base_err("get_dy", &error))?;
            kwargs
                .set_item("block_identifier", block)
                .map_err(|error| base_err("get_dy", &error))?;
            let res = self
                .obj
                .call_method(py, "get_dy", (), Some(&kwargs))
                .map_err(|error| base_err("get_dy", &error))?;
            let bound = res
                .extract::<Bound<'_, PyAny>>(py)
                .map_err(|error| base_err("get_dy", &error))?;
            extract_u256(&bound).map_err(|error| base_err("get_dy", &error))
        })
    }

    fn calc_withdraw_one_coin(
        &self,
        token_amount: U256,
        i: usize,
        block: u64,
    ) -> Result<U256, CurveSwapError> {
        Python::attach(|py| {
            let kwargs = PyDict::new(py);
            let amt_py = alloy_py::u256_to_py(py, &token_amount)
                .map_err(|error| base_err("calc_withdraw_one_coin", &error))?;
            kwargs
                .set_item("_token_amount", &amt_py)
                .map_err(|error| base_err("calc_withdraw_one_coin", &error))?;
            kwargs
                .set_item("i", i)
                .map_err(|error| base_err("calc_withdraw_one_coin", &error))?;
            kwargs
                .set_item("block_identifier", block)
                .map_err(|error| base_err("calc_withdraw_one_coin", &error))?;
            let res = self
                .obj
                .call_method(py, "calc_withdraw_one_coin", (), Some(&kwargs))
                .map_err(|error| base_err("calc_withdraw_one_coin", &error))?;
            // The Python method returns a tuple; take element 0.
            let tuple = res
                .extract::<Bound<'_, pyo3::types::PyTuple>>(py)
                .map_err(|error| base_err("calc_withdraw_one_coin", &error))?;
            let bound = tuple
                .get_item(0)
                .map_err(|error| base_err("calc_withdraw_one_coin", &error))?;
            extract_u256(&bound).map_err(|error| base_err("calc_withdraw_one_coin", &error))
        })
    }
}

/// `calculate_dy(i, j, dx, inputs)` — pure `get_dy` across all swap styles +
/// metapool fast-path.
///
/// # Errors
///
/// Returns `ValueError` on an invariant failure / bad index / unknown style.
#[pyfunction(signature = (i, j, dx, inputs))]
fn calculate_dy(
    i: usize,
    j: usize,
    dx: &Bound<'_, PyAny>,
    inputs: &Bound<'_, DyCalculationInputs>,
) -> PyResult<PyObject> {
    let py = dx.py();
    let borrowed = inputs.borrow();
    borrowed.validate()?;
    let inner = &borrowed.inner;
    let result = core_calculate_dy(i, j, extract_u256(dx)?, inner).map_err(curve_swap_err)?;
    u256_to_py_obj(py, result)
}

/// `calculate_dy_underlying(i, j, dx, inputs, base)` — metapool swap into/out
/// of an underlying base-pool coin. `base` is a Python object exposing the
/// `BasePoolPort` surface (`tokens`, `fee`, `calc_token_amount`, `get_dy`,
/// `calc_withdraw_one_coin`).
///
/// # Errors
///
/// Returns `ValueError` on an invariant failure / base-pool delegation failure.
#[pyfunction(signature = (i, j, dx, inputs, base))]
fn calculate_dy_underlying(
    i: usize,
    j: usize,
    dx: &Bound<'_, PyAny>,
    inputs: &Bound<'_, DyCalculationInputs>,
    base: &Bound<'_, PyAny>,
) -> PyResult<PyObject> {
    let py = dx.py();
    let borrowed = inputs.borrow();
    borrowed.validate()?;
    let inner = &borrowed.inner;
    let port = PyBasePoolPort {
        obj: base.clone().unbind(),
    };
    let result = core_calculate_dy_underlying(i, j, extract_u256(dx)?, inner, &port)
        .map_err(curve_swap_err)?;
    u256_to_py_obj(py, result)
}

#[cfg(test)]
#[expect(clippy::expect_used, reason = "test assertions fail loudly")]
mod tests {
    use super::*;

    /// A builder that never received its required fields is refused by name,
    /// never computed with the zeroed snapshot.
    #[test]
    fn an_incomplete_builder_snapshot_refuses_with_the_missing_fields() {
        let inputs = DyCalculationInputs::py_new();
        let error = inputs
            .validate()
            .expect_err("an empty snapshot is incomplete");
        let message = error.to_string();
        assert!(message.contains("precision"), "{message}");
        assert!(message.contains("balances"), "{message}");
        assert!(message.contains("swap_style"), "{message}");
    }
}

/// The `degenbot._ffi.curve_dy` Python submodule (declarative
/// `#[pymodule]`), carrying the `get_dy` calculator seam. The parent module
/// registers the submodule itself; the `sys.modules` entry lives in the
/// parent's shared helper.
#[pymodule(submodule)]
#[pyo3(module = "degenbot._ffi")]
pub mod curve_dy {
    #[pymodule_export]
    use super::{calculate_dy, calculate_dy_underlying, DyCalculationInputs};
}
