//! `PyO3` seam for the `degenbot_executor` core crate (feature = `"executor"`).
//!
//! Thin `#[pyfunction]` wrappers over the Rust command-stream encoding core:
//! [`compute_simulation_warmup_slots`], [`pack_config`], [`mapping_slot`],
//! [`nested_mapping_slot`].
//!
//! Architecture (ADR-005, the thin PyO3-wrapper layer): each wrapper extracts
//! Python args → releases
//! the GIL via `py.detach()` for the encode/warmup compute → calls the core →
//! wraps the result into `bytes`/`dict`/`int`. No business logic lives here.

use alloy::primitives::U256;
use pyo3::exceptions::{PyTypeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyInt};

use degenbot_executor::config::{self, ConfigError};
use degenbot_executor::{
    compute_simulation_warmup_slots as core_warmup_slots, mapping_slot as core_mapping_slot,
    nested_mapping_slot as core_nested_mapping_slot,
};

use crate::address_utils::{parse_address, to_checksum_address_str};
use crate::conversion::alloy::u256_to_py;

/// A U256 text at the executor's Python boundary under the boundary's own
/// dispatch: the text is TRIMMED (both baseline arms trimmed) and then a
/// LOWERCASE `0x` prefix selects hex, otherwise the text is decimal — an
/// uppercase `0X` was never the hex arm and falls to the decimal read's
/// refusal. The family's no-trim body readers own the digits and the
/// digit-free rule (`""`, `"_"`, `"0x"` refuse rather than fabricating zero).
fn parse_u256_text(text: &str) -> PyResult<U256> {
    let text = text.trim();
    if text.starts_with("0x") {
        degenbot_core::hex_utils::parse_hex_digits::<U256>(text.strip_prefix("0x").unwrap_or(text))
            .map_err(|e| PyValueError::new_err(e.to_string()))
    } else {
        degenbot_core::hex_utils::parse_decimal_body::<U256>(text)
            .map_err(|e| PyValueError::new_err(e.to_string()))
    }
}

/// Extract a `U256` from a Python int-like object (`int`, `float`, `str`).
fn extract_u256(obj: &Bound<'_, PyAny>) -> PyResult<U256> {
    if let Ok(i) = obj.extract::<i128>() {
        if i < 0 {
            return Err(PyValueError::new_err("negative value for U256"));
        }
        return U256::try_from(i).map_err(|e| PyValueError::new_err(e.to_string()));
    }
    // Fallback: PyInt → BigInt path via its decimal string repr.
    if obj.is_instance_of::<PyInt>() {
        let rendered = obj.str()?;
        return parse_u256_text(rendered.to_str()?);
    }
    // String: try hex (0x…) then decimal.
    if let Ok(raw) = obj.extract::<String>() {
        return parse_u256_text(&raw);
    }
    Err(PyTypeError::new_err("expected int/str for U256"))
}

/// `degenbot._ffi.executor.compute_simulation_warmup_slots(executor_address,
/// weth_address, pool_manager_address) -> dict`
///
/// Compute the `eth_simulateV1` `stateDiff` overrides replicating
/// `cmd_executor.initialize()`'s three warmed storage slots (WETH9
/// `balanceOf(executor)`, `PoolManager` ERC6909 `balanceOf(executor, weth_id)`,
/// `PoolManager` ERC6909 `balanceOf(executor, native_id)`). Each is set to 1 wei
/// to warm the slot and avoid cold-access gas penalties.
#[pyfunction]
fn compute_simulation_warmup_slots<'py>(
    py: Python<'py>,
    executor_address: &str,
    weth_address: &str,
    pool_manager_address: &str,
) -> PyResult<Bound<'py, PyDict>> {
    let executor = parse_address(executor_address)
        .map_err(|e| PyValueError::new_err(format!("Invalid executor address: {e}")))?;
    let weth = parse_address(weth_address)
        .map_err(|e| PyValueError::new_err(format!("Invalid weth address: {e}")))?;
    // `pool_manager_address` is the dict KEY of the PoolManager override entry
    // — the slot math itself needs only executor + weth (the PM's ERC6909 id
    // slots are canonical mainnet constants, not address-derived).
    let slots = py.detach(|| core_warmup_slots(executor, weth));

    let weth_addr_str =
        to_checksum_address_str(weth_address).map_err(|e| PyValueError::new_err(e.to_string()))?;
    let pm_addr_str = to_checksum_address_str(pool_manager_address)
        .map_err(|e| PyValueError::new_err(e.to_string()))?;
    let executor_addr_str = to_checksum_address_str(executor_address)
        .map_err(|e| PyValueError::new_err(e.to_string()))?;

    let one_wei_hex = "0x0000000000000000000000000000000000000000000000000000000000000001";
    let weth_slot_hex = format!("0x{:064x}", slots.weth_balance);
    let erc6909_weth_slot_hex = format!("0x{:064x}", slots.erc6909_weth);
    let erc6909_native_slot_hex = format!("0x{:064x}", slots.erc6909_native);

    let dict = PyDict::new(py);

    // WETH9 entry
    let weth_entry = PyDict::new(py);
    weth_entry.set_item("stateDiff", {
        let sd = PyDict::new(py);
        sd.set_item(&weth_slot_hex, one_wei_hex)?;
        sd
    })?;
    dict.set_item(&weth_addr_str, weth_entry)?;

    // PoolManager entry (two ERC6909 slots)
    let pm_entry = PyDict::new(py);
    pm_entry.set_item("stateDiff", {
        let sd = PyDict::new(py);
        sd.set_item(&erc6909_weth_slot_hex, one_wei_hex)?;
        sd.set_item(&erc6909_native_slot_hex, one_wei_hex)?;
        sd
    })?;
    dict.set_item(&pm_addr_str, pm_entry)?;

    // Executor entry: residual balance (0)
    let exec_entry = PyDict::new(py);
    exec_entry.set_item("balance", "0x0")?;
    dict.set_item(&executor_addr_str, exec_entry)?;

    Ok(dict)
}

/// `degenbot._ffi.executor.pack_config(profit_mode, min_profit, *, bribe_bips=0,
/// bribe_recipient_idx=0) -> int`
///
/// Pack the `execute(commands, config)` ABI `config` `uint256`. Thin wrapper
/// over [`config::pack_config`].
#[pyfunction]
#[pyo3(signature = (profit_mode, min_profit, *, bribe_bips=0, bribe_recipient_idx=0))]
fn pack_config<'py>(
    py: Python<'py>,
    profit_mode: u8,
    min_profit: &Bound<'_, PyAny>,
    bribe_bips: u16,
    bribe_recipient_idx: u8,
) -> PyResult<Bound<'py, PyAny>> {
    let min_profit = extract_u256(min_profit)?;
    let result = py
        .detach(|| config::pack_config(profit_mode, min_profit, bribe_bips, bribe_recipient_idx))
        .map_err(config_err_to_py)?;
    u256_to_py(py, &result)
}

/// `degenbot._ffi.executor.mapping_slot(base_slot, key) -> int`
///
/// Compute a Solidity mapping storage slot: `keccak256(pad(key,32) || pad(base,32))`.
/// Thin wrapper over [`core_mapping_slot`] (the Rust warmup-slot leaf).
#[pyfunction]
fn mapping_slot<'py>(
    py: Python<'py>,
    base_slot: &Bound<'_, PyAny>,
    key: &Bound<'_, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let base = extract_u256(base_slot)?;
    let k = extract_u256(key)?;
    let result = py.detach(|| core_mapping_slot(base, k));
    u256_to_py(py, &result)
}

/// `degenbot._ffi.executor.nested_mapping_slot(base_slot, key1, key2) -> int`
///
/// Compute a nested Solidity mapping storage slot:
/// `keccak256(pad(key2,32) || keccak256(pad(key1,32) || pad(base,32)))`.
/// Thin wrapper over [`core_nested_mapping_slot`].
#[pyfunction]
fn nested_mapping_slot<'py>(
    py: Python<'py>,
    base_slot: &Bound<'_, PyAny>,
    key1: &Bound<'_, PyAny>,
    key2: &Bound<'_, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let base = extract_u256(base_slot)?;
    let k1 = extract_u256(key1)?;
    let k2 = extract_u256(key2)?;
    let result = py.detach(|| core_nested_mapping_slot(base, k1, k2));
    u256_to_py(py, &result)
}

/// Map a [`ConfigError`] to a Python `ValueError`.
fn config_err_to_py(err: ConfigError) -> PyErr {
    PyValueError::new_err(err.to_string())
}

/// The `degenbot._ffi.executor` Python submodule (declarative
/// `#[pymodule]`), carrying the command-stream encoding pyfunctions. The
/// parent module registers the submodule itself and its `sys.modules` entry.
#[pymodule(submodule)]
#[pyo3(module = "degenbot._ffi")]
pub mod executor {
    #[pymodule_export]
    use super::{compute_simulation_warmup_slots, mapping_slot, nested_mapping_slot, pack_config};
}

#[cfg(test)]
#[expect(clippy::unwrap_used)]
mod u256_text_tests {
    use super::parse_u256_text;

    /// The empty-body family at the executor's u256 text door: "" (the empty string), `"  "`,
    /// `"0x"` and `"0X"` refuse instead of fabricating zero.
    #[test]
    fn the_u256_text_door_refuses_empty_bodies_in_every_spelling() {
        for text in ["", "  ", "0x", "0X", "0x  ", " 0X "] {
            assert!(
                parse_u256_text(text).is_err(),
                "{text:?} must refuse an empty body"
            );
        }
        assert_eq!(
            parse_u256_text("0xff").unwrap(),
            alloy::primitives::U256::from(255u64)
        );
        assert_eq!(
            parse_u256_text("255").unwrap(),
            alloy::primitives::U256::from(255u64)
        );

        // The baseline dispatch trimmed and then stripped a LOWERCASE `0x` only:
        // an uppercase prefix fell to the radix-10 arm and refused.
        for text in ["0X12", "0Xff", "0x0x12"] {
            assert!(
                parse_u256_text(text).is_err(),
                "{text:?} must refuse a non-lowercase prefix"
            );
        }
        // Both baseline arms trimmed, so a padded spelling reads.
        assert_eq!(
            parse_u256_text(" 12 ").unwrap(),
            alloy::primitives::U256::from(12u64)
        );
        assert_eq!(
            parse_u256_text(" 0x10 ").unwrap(),
            alloy::primitives::U256::from(16u64)
        );
    }
}
