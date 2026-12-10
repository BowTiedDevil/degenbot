//! The render-wire dict shapes the FFI seam hands the Python driver.
//!
//! One serializer per record a Python renderer reads: the hop/path projection
//! the batch seam's `path_info_dict()` emits (the `[profit]` hop-detail log's
//! input) and the failure record the batch seam's `FailureDetail.record()`
//! emits (the `[sim-fail]`/`[sim-diag]` renderers' input, with its
//! captured-swap rows). Every serializer builds a plain `dict`, so the driver
//! reads named keys — no pyclass and no dataclass reconstruction crosses the
//! boundary.

use crate::prelude::*;
use alloy::primitives::U256;
use degenbot_arbitrage::{CapturedSwap, SimFailure};
use degenbot_execution::{HopInfo, PathInfo};
use degenbot_pools::RegisteredPoolFamily;
use pyo3::types::{PyDict, PyList};

/// Build a plain-Python-dict view of a `PathInfo` (the render shape).
///
/// `path_type` is the combined pool-type label (`"V2-V3"`, `"V4-V2"`, …);
/// `hops` is a list of per-hop dicts built by [`hop_to_py_dict`]. No Python
/// dataclass is reconstructed — the cockpit reads the dict fields directly.
pub(crate) fn path_info_to_py_dict<'py>(
    py: Python<'py>,
    path: &PathInfo,
) -> PyResult<Bound<'py, PyDict>> {
    let dict = PyDict::new(py);
    let mut type_names: Vec<&'static str> = Vec::with_capacity(path.hops.len());
    let hops_list = PyList::empty(py);
    for hop in &path.hops {
        let (family, hop_dict) = hop_to_py_dict(py, hop)?;
        type_names.push(family);
        hops_list.append(hop_dict)?;
    }
    dict.set_item("path_type", type_names.join("-"))?;
    dict.set_item("hops", hops_list)?;
    Ok(dict)
}

/// Build a plain-Python-dict view of a `HopInfo` (the per-hop render shape).
///
/// Returns the display label alongside the dict so the caller
/// (`path_info_to_py_dict`) can assemble the `path_type` summary without
/// reading the dict back. Two spellings, on purpose: the dict's `family` is
/// the registry's INTERNAL kebab tag (what the Python render seam decodes back
/// into a `PoolKind`), while the returned label is the display spelling the
/// `V2-V2`-shaped `path_type` joins. The dict carries that variant's display
/// fields; addresses are EIP-55 checksummed strings (alloy `Address::Display`).
fn hop_to_py_dict<'py>(
    py: Python<'py>,
    hop: &HopInfo,
) -> PyResult<(&'static str, Bound<'py, PyDict>)> {
    let dict = PyDict::new(py);
    let family = match hop {
        HopInfo::V2(v2) => {
            dict.set_item("family", RegisteredPoolFamily::V2.tag())?;
            dict.set_item("pool_address", format!("{}", v2.pool_address))?;
            dict.set_item("token0_address", format!("{}", v2.token0_address))?;
            dict.set_item("token1_address", format!("{}", v2.token1_address))?;
            dict.set_item("fee", v2.fee)?;
            dict.set_item("zfo", v2.zfo)?;
            "V2"
        }
        HopInfo::V3(v3) => {
            dict.set_item("family", RegisteredPoolFamily::V3.tag())?;
            dict.set_item("pool_address", format!("{}", v3.pool_address))?;
            dict.set_item("token0_address", format!("{}", v3.token0_address))?;
            dict.set_item("token1_address", format!("{}", v3.token1_address))?;
            dict.set_item("fee", v3.fee)?;
            dict.set_item("zfo", v3.zfo)?;
            "V3"
        }
        HopInfo::V4(v4) => {
            dict.set_item("family", RegisteredPoolFamily::V4.tag())?;
            dict.set_item(
                "pool_manager_address",
                format!("{}", v4.pool_manager_address),
            )?;
            dict.set_item("pool_id_hex", v4.pool_id_hex.clone())?;
            dict.set_item("currency0_address", format!("{}", v4.currency0_address))?;
            dict.set_item("currency1_address", format!("{}", v4.currency1_address))?;
            dict.set_item("fee", v4.fee)?;
            dict.set_item("tick_spacing", v4.tick_spacing)?;
            dict.set_item("hook_address", format!("{}", v4.hook_address))?;
            dict.set_item("zfo", v4.zfo)?;
            "V4"
        }
    };
    Ok((family, dict))
}

/// Build the per-failure render dict for one `SimFailure` — the ONE
/// failure-record shape the batch-executor seam's `FailureDetail.record()`
/// emits, so the Python `[sim-fail]` renderers see that shape on every entry
/// arm.
pub(crate) fn sim_failure_to_dict<'py>(
    py: Python<'py>,
    f: &SimFailure,
) -> PyResult<Bound<'py, PyDict>> {
    let dict = PyDict::new(py);
    dict.set_item(
        "candidate",
        crate::simulation::identity::candidate_id_to_dict(py, &f.candidate_id)?,
    )?;
    dict.set_item("bucket", &f.bucket)?;
    match f.fail_index {
        Some(idx) => dict.set_item("fail_index", idx)?,
        None => dict.set_item("fail_index", py.None())?,
    }
    let hex_str = alloy::hex::encode_prefixed(&f.revert_data);
    dict.set_item("revert_data", hex_str)?;
    match &f.reverting_frame {
        Some(rf) => {
            let rdict = PyDict::new(py);
            rdict.set_item("depth", rf.depth)?;
            rdict.set_item("target", format!("{:#x}", rf.target))?;
            rdict.set_item(
                "selector",
                format!("0x{}", alloy::primitives::hex::encode(rf.selector)),
            )?;
            rdict.set_item("revert_data", alloy::hex::encode_prefixed(&rf.revert_data))?;
            match rf.pool_id {
                Some(id) => rdict.set_item("pool_id", format!("{id:#x}"))?,
                None => rdict.set_item("pool_id", py.None())?,
            }
            rdict.set_item("label", &rf.label)?;
            rdict.set_item("outcome_kind", rf.outcome_kind)?;
            rdict.set_item("gas_used", rf.gas_used)?;
            dict.set_item("reverting_frame", rdict)?;
        }
        None => dict.set_item("reverting_frame", py.None())?,
    }
    // The captured swaps (before the revert) — per-swap dicts.
    let swaps_list = PyList::empty(py);
    for s in &f.captured_swaps {
        swaps_list.append(captured_swap_to_dict(py, s)?)?;
    }
    dict.set_item("captured_swaps", swaps_list)?;
    match f.log_hook_firings {
        Some(firings) => dict.set_item("log_hook_firings", firings)?,
        None => dict.set_item("log_hook_firings", py.None())?,
    }
    // Swaps emitted inside REVERTED frames (frame-misclassification diag), or
    // `None` when the capture classified no frames at all.
    match &f.reverted_swaps {
        Some(swaps) => {
            let rsw = PyList::empty(py);
            for s in swaps {
                rsw.append(captured_swap_to_dict(py, s)?)?;
            }
            dict.set_item("reverted_swaps", rsw)?;
        }
        None => dict.set_item("reverted_swaps", py.None())?,
    }
    // Compact per-frame EVM call-trace summary (no-profit diagnostic), or
    // `None` when the capture collected no trace at all.
    match &f.call_trace {
        Some(lines) => {
            let ct_list = PyList::empty(py);
            for s in lines {
                ct_list.append(s)?;
            }
            dict.set_item("call_trace", ct_list)?;
        }
        None => dict.set_item("call_trace", py.None())?,
    }
    // The solver's expected amounts — the [sim-diag] classifier's EXPECTED
    // half (the ACTUAL half is `captured_swaps`). The gap between
    // `hop_outputs[i]` and the i-th captured swap's amount is the SolverCalc
    // basis; `optimal_input` is the solver's expected input (context for the
    // expected-vs-actual render).
    //
    // An ABSENT figure renders `None` (the runner's `unset`), never a measured
    // `0`/`[]`: both keys stay on every record, so the shape is whole and the
    // difference between "no request beside this record" and "the solver said 0"
    // survives the boundary.
    match f.optimal_input {
        Some(v) => dict.set_item("optimal_input", alloy_py::u256_to_py(py, &U256::from(v))?)?,
        None => dict.set_item("optimal_input", py.None())?,
    }
    match &f.hop_outputs {
        Some(hop_outputs) => {
            let hop_outputs_list = PyList::empty(py);
            for ho in hop_outputs {
                let v = alloy_py::u256_to_py(py, &U256::from(*ho))?;
                hop_outputs_list.append(v)?;
            }
            dict.set_item("hop_outputs", hop_outputs_list)?;
        }
        None => dict.set_item("hop_outputs", py.None())?,
    }
    // The typed capital-policy deficit, or `None`: the same three fields the
    // `FailureDetail.zero_capital` getter returns, so the renderer dict and the
    // typed report never disagree about a refusal's data.
    match f.zero_capital {
        Some(deficit) => dict.set_item(
            "zero_capital",
            crate::simulation::batch::zero_capital_to_dict(py, deficit)?,
        )?,
        None => dict.set_item("zero_capital", py.None())?,
    }
    Ok(dict)
}

/// Build the per-swap dict for a captured swap
/// (family/emitter/amount0/amount1/`sqrt_price_x96`/liquidity/tick) — the
/// shape every captured-swap row carries (a failure's `captured_swaps` /
/// `reverted_swaps`, a survivor's capture), so the Python consumer sees one
/// captured-swap dict shape regardless of which arm produced it.
pub(crate) fn captured_swap_to_dict<'py>(
    py: Python<'py>,
    s: &CapturedSwap,
) -> PyResult<Bound<'py, PyDict>> {
    let sdict = PyDict::new(py);
    sdict.set_item("family", s.family.as_tag())?;
    sdict.set_item("emitter", format!("{:#x}", s.emitter))?;
    let amount0 = alloy_py::i256_to_py(py, &s.amount0)?;
    sdict.set_item("amount0", amount0)?;
    let amount1 = alloy_py::i256_to_py(py, &s.amount1)?;
    sdict.set_item("amount1", amount1)?;
    // A family whose event states no post-swap state (V2) renders NULL for the
    // three scalar keys: absence on the wire, never a `0` a consumer could read
    // as a measurement.
    if let Some(scalars) = s.post_swap_scalars() {
        sdict.set_item(
            "sqrt_price_x96",
            alloy_py::u256_to_py(py, &scalars.sqrt_price_x96)?,
        )?;
        sdict.set_item("liquidity", alloy_py::u256_to_py(py, &scalars.liquidity)?)?;
        sdict.set_item("tick", scalars.tick)?;
    } else {
        sdict.set_item("sqrt_price_x96", py.None())?;
        sdict.set_item("liquidity", py.None())?;
        sdict.set_item("tick", py.None())?;
    }
    Ok(sdict)
}
