//! The inline-sim payload seam — one categorization for both entry arms.
//!
//! Two entry arms reach one sim seam: the FFI batch executor (`simulation::batch`)
//! and the engine's inline-sim payload records. [`merge_payload_results_py`]
//! resolves each payload's
//! typed hops through the engine and drives the SAME crate-owned join
//! (`degenbot_batch_executor::assembly::merge_payload_results`) the batch arm
//! uses, so the mutual-exclusion pool keys and the profit-floor verdict have one
//! home. Python renders the returned rows/verdicts only.
//!
//! Boundary discipline (ADR-005): argument extraction under the GIL, the join
//! crate-side, and the Python view built at the boundary — no business logic in
//! this wrapper.

use crate::conversion::alloy::{extract_python_i256, extract_python_u256};
use crate::prelude::*;
use crate::simulation::render::path_info_to_py_dict;
use degenbot_arbitrage::CapturedSwap;
use degenbot_batch_executor::assembly::{merge_payload_results, AssemblyError, PayloadArm};
use degenbot_batch_executor::row::{PayloadFailure, PayloadRow};
use degenbot_batch_executor::PathResolver;
use degenbot_execution::{CandidateId, PathInfo};
use degenbot_pools::RegisteredPoolFamily;
use degenbot_simulation::sim::capture::SwapFamily;
use degenbot_submission::SubmitCandidate;
use pyo3::exceptions::PyValueError;
use pyo3::types::{PyBytes, PyDict, PyList};
use std::collections::HashMap;

/// A resolved-map bridge over the crate's `PathResolver`: the GIL-held
/// resolve phase (below) feeds it, and the crate merge consumes it — plain
/// map data, so it is `Send + Sync` where a GIL token cannot be.
struct ResolvedPaths<'a> {
    map: &'a HashMap<u64, PathInfo>,
}

impl PathResolver for ResolvedPaths<'_> {
    fn resolve(&self, path_id: u64) -> Option<PathInfo> {
        self.map.get(&path_id).cloned()
    }
}

/// The payload arm of the sim seam: derive the dispatch-policy
/// facts for the engine's inline-sim payload records Rust-side, through the
/// SAME row builder the FFI batch join uses.
///
/// Each payload dict is the `result_channel` serializer's primitive field-set
/// (`path_id` / `gross_profit` / `net_profit` / `gas_used` / `priority_fee` /
/// `base_fee_next` / `execute_calldata` / `access_list` / `failure`). Per entry:
///
/// 1. The registered path's typed hops are resolved via the SAME
///    engine projection the FFI batch candidates use
///    (`PyArbEngine::path_info_for_core`) and routed through
///    `join_sim_result` → `derive_path_pools` — the mutual-exclusion set is
///    byte-identical to the FFI batch row for the same path id, by
///    construction (V4 → `pool_id_hex`; V2/V3 → EIP-55 Display).
/// 2. Categorization applies the core's `is_gas_profitable` predicate ONCE
///    (the same `MIN_PROFIT_NET` floor the FFI batch fan-out applies: a net
///    at or above the floor submits; below counts gas-unprofitable). A
///    failure payload becomes a sim-fail row.
///    Python receives the verdict as a `kind` string only — it never reads
///    the threshold value.
/// 3. The boundary extracts the payload's primitive fields into the crate
///    `PayloadRow`, and the crate-owned join reassembles the core row, so a
///    submit row is the exact shape the submit seam consumes.
///
/// Args:
///     payloads: list of payload dicts (one per inline-sim entry).
///     engine: the `PyArbEngine` (the typed-hop resolver — the same
///         engine the payload-producing result batch came from).
///     `executor_address`: the session executor contract (the join stamps it
///         identically on every row, like the batch arm's join does).
///
/// Returns:
///     `PayloadOutcome` — the merged record set Python renders (submit rows,
///     unprofitable tally, sim-fail rows, `path_infos`, captured swaps are
///     empty on the payload arm: the engine's inspector capture rides the
///     render dict, not a `CapturedSwap` vector).
///
/// # Errors
///
/// `ValueError`: a payload dict is missing a required field, the calldata is
/// not bytes, a `path_id` is not registered in the engine (the pool-key
/// derivation needs the typed hops), a payload's `deployment_id` is not this
/// session's built-in deployment — a foreign payload would carry another
/// deployment's calldata into the built-in submit lane — or two payload rows for
/// one candidate would BOTH join that lane: one `CandidateId` is one live submit
/// row (`AssemblyError::DuplicateCandidateId`), so Python reads the identity and
/// the row count instead of receiving two submit rows for one candidate.
///
/// The corruption arm's message is the bare `detail` (`payload row carries
/// deployment 2, but this batch executes deployment 1`), exactly as before the
/// error grew a second variant; only the identity refusal renders the crate's
/// `Display`.
#[pyfunction]
#[pyo3(signature = (payloads, engine, executor_address))]
pub fn merge_payload_results_py(
    py: Python<'_>,
    payloads: &Bound<'_, PyList>,
    engine: &crate::bot::engine::PyArbEngine,
    executor_address: &str,
) -> PyResult<PyPayloadOutcome> {
    let executor = crate::address_utils::parse_address(executor_address)
        .map_err(|e| PyValueError::new_err(format!("Invalid executor address: {e}")))?;

    // Boundary extraction only: each payload dict → the crate's `PayloadRow`.
    // The join + categorization policy is crate-owned
    // (`degenbot_batch_executor::assembly::merge_payload_results`) — the ONE
    // home the core batch executor's stage 1 and this seam both drive.
    let rows: Vec<PayloadRow> = payloads
        .iter()
        .map(|item| {
            let entry = item
                .cast::<PyDict>()
                .map_err(|_| PyValueError::new_err("payloads must be a list of payload dicts"))?;
            payload_row_from_dict(entry)
        })
        .collect::<PyResult<Vec<_>>>()?;

    // Resolve phase (GIL-held): one registered PathInfo per DISTINCT payload
    // path id through the engine projection. A resolve miss here is the
    // loud-abort arm — a payload row is engine-born (the engine simulated the
    // path inline), so a miss evidences batch/registry divergence and aborts
    // — surfacing as the `ValueError` Python reads here, with the crate
    // merge's message.
    let mut resolved: HashMap<u64, PathInfo> = HashMap::with_capacity(rows.len());
    for row in &rows {
        if resolved.contains_key(&row.candidate_id.path_id()) {
            continue;
        }
        let info = engine
            .path_info_for_core(py, row.candidate_id.path_id())
            .and_then(std::result::Result::ok)
            .ok_or_else(|| {
                PyValueError::new_err(format!(
                    "path_id {} is not registered in this engine; \
                     the payload pool keys cannot be derived",
                    row.candidate_id.path_id()
                ))
            })?;
        resolved.insert(row.candidate_id.path_id(), info);
    }

    // The join + categorization run crate-side over the resolved map. The
    // expected identity is the session's built-in deployment — the caller never
    // supplies it, so a payload minted by another deployment cannot ride this
    // seam into the built-in submit lane (the crate merge refuses the mismatch).
    let merged = merge_payload_results(
        &rows,
        &ResolvedPaths { map: &resolved },
        executor,
        degenbot_batch_executor::ExecutorConfig::BUILTIN_DEPLOYMENT_ID,
    )
    .map_err(|e| match e {
        // The corruption arm keeps the bare `detail`: Python reads the bare
        // detail here, and the crate `Display` prefix (`batch assembly corrupt
        // at path N: …`) is crate-side framing the driver's logs never carry.
        AssemblyError::Corrupt { detail, .. } => PyValueError::new_err(detail),
        // The identity refusal's message is the crate's own: the identity, the
        // row count, and the rule.
        refusal @ AssemblyError::DuplicateCandidateId { .. } => {
            PyValueError::new_err(refusal.to_string())
        }
    })?;

    // The [profit]-render path_info dicts — the ONE serializer shape
    // (`path_info_to_py_dict`) both outcomes' path_infos emit, in
    // first-appearance order over DISTINCT path ids.
    let path_info_dicts: Vec<(u64, Py<PyDict>)> = merged
        .path_infos
        .iter()
        .map(|(path_id, info)| Ok((*path_id, path_info_to_py_dict(py, info)?.unbind())))
        .collect::<PyResult<Vec<_>>>()?;
    // Python switches its render branch on `kind` and reads nothing else —
    // the threshold comparison ran crate-side.
    let verdicts = merged
        .verdicts
        .iter()
        .map(|(candidate_id, arm)| {
            let kind = match arm {
                PayloadArm::Submit => "submit",
                PayloadArm::Unprofitable => "unprofitable",
            };
            PyPayloadVerdict::wrap(py, *candidate_id, kind)
        })
        .collect();

    Ok(PyPayloadOutcome {
        candidates: merged.submits,
        unprofitable_count: merged.unprofitable_count,
        failures: merged.failures,
        path_info_dicts,
        verdicts,
    })
}

/// Extract the composite candidate identity from a record dict's nested
/// `{"path_id", "deployment_id"}` mapping (seam helper).
///
/// The identity is ONE value, so a record that carries only a bare path id —
/// the retired wire shape — is refused here rather than guessed at: a payload
/// row is engine-born, and an unnamed deployment cannot be joined to a
/// deployment's submit lane.
fn required_candidate_id(entry: &Bound<'_, PyDict>, key: &str) -> PyResult<CandidateId> {
    let mapping = entry
        .get_item(key)?
        .ok_or_else(|| {
            PyValueError::new_err(format!(
                "payload dict missing '{key}' (the composite candidate identity: path_id + deployment_id)"
            ))
        })?
        .cast_into::<PyDict>()
        .map_err(|_| PyValueError::new_err(format!("payload field '{key}' must be a dict")))?;
    let path_id = required_u64(&mapping, "path_id")?;
    let deployment_id = required_u64(&mapping, "deployment_id")?;
    Ok(CandidateId::new(
        path_id,
        degenbot_execution::DeploymentId::new(deployment_id),
    ))
}

fn required_u64(entry: &Bound<'_, PyDict>, key: &str) -> PyResult<u64> {
    entry
        .get_item(key)?
        .ok_or_else(|| PyValueError::new_err(format!("payload dict missing '{key}'")))?
        .extract()
        .map_err(|_| PyValueError::new_err(format!("payload field '{key}' must be an int")))
}

/// Extract one payload dict → the crate's `PayloadRow` — the boundary
/// translation (field names + Python types) only. The `access_list` rows the
/// serializer emitted (the EIP-2930 JSON shape) are parsed back into the
/// alloy `AccessList` so the crate join stamps the row exactly like the FFI
/// batch survivor.
pub(crate) fn payload_row_from_dict(entry: &Bound<'_, PyDict>) -> PyResult<PayloadRow> {
    let candidate_id = required_candidate_id(entry, "candidate")?;
    let gross_obj = entry
        .get_item("gross_profit")?
        .ok_or_else(|| PyValueError::new_err("payload dict missing 'gross_profit'"))?;
    let gross_profit: alloy::primitives::U256 =
        crate::conversion::alloy::extract_python_u256(&gross_obj)?;
    let net_obj = entry
        .get_item("net_profit")?
        .ok_or_else(|| PyValueError::new_err("payload dict missing 'net_profit'"))?;
    let net_profit: alloy::primitives::U256 =
        crate::conversion::alloy::extract_python_u256(&net_obj)?;
    let calldata = entry
        .get_item("execute_calldata")?
        .ok_or_else(|| PyValueError::new_err("payload dict missing 'execute_calldata'"))?;
    let calldata_bytes: &[u8] = calldata
        .cast::<PyBytes>()
        .map_err(|_| PyValueError::new_err("payload field 'execute_calldata' must be bytes"))?
        .as_bytes();

    let access_list = match entry.get_item("access_list")? {
        Some(v) if !v.is_none() => Some(parse_payload_access_list(&v)?),
        _ => None,
    };

    let failure = match entry.get_item("failure")? {
        Some(fobj) if !fobj.is_none() => {
            let fdict = fobj
                .cast::<PyDict>()
                .map_err(|_| PyValueError::new_err("payload field 'failure' must be a dict"))?;
            Some(payload_failure_from_dict(fdict)?)
        }
        _ => None,
    };

    Ok(PayloadRow {
        candidate_id,
        gross_profit,
        net_profit,
        gas_used: required_u64(entry, "gas_used")?,
        priority_fee: required_u128(entry, "priority_fee")?,
        base_fee_next: required_u128(entry, "base_fee_next")?,
        execute_calldata: alloy::primitives::Bytes::copy_from_slice(calldata_bytes),
        access_list,
        failure,
        captured_swaps: captured_swaps_from_payload(entry)?,
    })
}

/// Build the crate's captured-swap rows from the payload's `captured_swaps`
/// list — the result-channel dict shape (`family` / `emitter` / `amount0` /
/// `amount1` / `sqrt_price_x96` / `liquidity` / `tick`).
///
/// A payload dict without the key (or with `None`) parses as EMPTY rather than
/// failing: the capture is diagnostic detail, and a producer that predates it
/// must still reach the batch. A row that IS present but malformed is loud (the
/// seam never guesses an amount).
fn captured_swaps_from_payload(entry: &Bound<'_, PyDict>) -> PyResult<Vec<CapturedSwap>> {
    let Some(rows) = entry.get_item("captured_swaps")? else {
        return Ok(Vec::new());
    };
    if rows.is_none() {
        return Ok(Vec::new());
    }
    rows.try_iter()?
        .map(|row| captured_swap_from_dict(&row?))
        .collect()
}

/// The capture family a registry tag names, or `None` when the tag is not a
/// captured-swap family at all (`v2`/`v3`/`v4` are the only families that
/// emit a decodable `Swap` log; the multi-token families have no capture arm).
fn swap_family_from_tag(raw: &str) -> Option<SwapFamily> {
    match RegisteredPoolFamily::from_tag(raw)? {
        RegisteredPoolFamily::V2 => Some(SwapFamily::V2),
        RegisteredPoolFamily::V3 => Some(SwapFamily::V3),
        RegisteredPoolFamily::V4 => Some(SwapFamily::V4),
        RegisteredPoolFamily::AerodromeV2
        | RegisteredPoolFamily::BalancerWeighted
        | RegisteredPoolFamily::BalancerStable
        | RegisteredPoolFamily::Curve => None,
    }
}

/// Extract one captured-swap row dict into the core's [`CapturedSwap`].
fn captured_swap_from_dict(row: &Bound<'_, PyAny>) -> PyResult<CapturedSwap> {
    let row = row
        .cast::<PyDict>()
        .map_err(|_| PyValueError::new_err("payload captured_swaps rows must be dicts"))?;
    let family_raw: String = row
        .get_item("family")?
        .ok_or_else(|| PyValueError::new_err("captured swap missing 'family'"))?
        .extract()
        .map_err(|_| PyValueError::new_err("captured swap 'family' must be a string"))?;
    // Exact match on the core's internal family tag: the producer of this row
    // is the result channel, which spells `SwapFamily::as_tag`, so a near miss
    // is a caller bug rather than a spelling to tolerate.
    let family = swap_family_from_tag(&family_raw).ok_or_else(|| {
        PyValueError::new_err(format!(
            "unknown captured-swap family '{family_raw}' (expected v2|v3|v4)"
        ))
    })?;
    let emitter_raw: String = row
        .get_item("emitter")?
        .ok_or_else(|| PyValueError::new_err("captured swap missing 'emitter'"))?
        .extract()
        .map_err(|_| PyValueError::new_err("captured swap 'emitter' must be a string"))?;
    let emitter = degenbot_core::address_utils::parse_address(&emitter_raw)
        .map_err(|e| PyValueError::new_err(format!("bad captured-swap emitter: {e}")))?;
    let field = |key: &str| -> PyResult<Bound<'_, PyAny>> {
        row.get_item(key)?
            .ok_or_else(|| PyValueError::new_err(format!("captured swap missing '{key}'")))
    };
    let tick: i32 = field("tick")?
        .extract()
        .map_err(|_| PyValueError::new_err("captured swap 'tick' must be an int"))?;
    Ok(CapturedSwap {
        emitter,
        family,
        amount0: extract_python_i256(&field("amount0")?)?,
        amount1: extract_python_i256(&field("amount1")?)?,
        sqrt_price_x96: extract_python_u256(&field("sqrt_price_x96")?)?,
        liquidity: extract_python_u256(&field("liquidity")?)?,
        tick,
    })
}

/// Parse the payload's access-list rows (the EIP-2930 JSON shape
/// `result_channel` emits: [{`address`, `storageKeys`: ["0x…32-byte hex", …]}, …])
/// into the alloy `AccessList` (the same decode the submission seam's
/// `parse_access_list` applies to `PySubmitCandidate`'s optional rows).
fn parse_payload_access_list(v: &Bound<'_, PyAny>) -> PyResult<alloy::rpc::types::AccessList> {
    let entries = v
        .try_iter()?
        .map(|row_any| {
            let row_ob = row_any?;
            let row = row_ob
                .cast::<PyDict>()
                .map_err(|_| PyValueError::new_err("access-list row must be a dict"))?;
            let addr_str: String = row
                .get_item("address")?
                .ok_or_else(|| PyValueError::new_err("access-list row missing 'address'"))?
                .extract()?;
            let address: alloy::primitives::Address =
                degenbot_core::address_utils::parse_address(&addr_str)
                    .map_err(|e| PyValueError::new_err(format!("bad access-list address: {e}")))?;
            let mut storage_keys: Vec<alloy::primitives::FixedBytes<32>> = Vec::new();
            if let Some(keys) = row.get_item("storageKeys")? {
                if !keys.is_none() {
                    for key in keys.try_iter()? {
                        let key = key.map_err(|_| {
                            PyValueError::new_err("storageKeys must be a list of hex strings")
                        })?;
                        let hex: String = key.extract().map_err(|_| {
                            PyValueError::new_err("storage key must be a hex string")
                        })?;
                        let bytes = alloy::primitives::hex::decode(&hex)
                            .map_err(|e| PyValueError::new_err(format!("bad storage key: {e}")))?;
                        let fb = alloy::primitives::FixedBytes::<32>::try_from(bytes.as_slice())
                            .map_err(|_| PyValueError::new_err("storage key must be 32 bytes"))?;
                        storage_keys.push(fb);
                    }
                }
            }
            Ok::<_, PyErr>(alloy::rpc::types::AccessListItem {
                address,
                storage_keys,
            })
        })
        .collect::<PyResult<Vec<_>>>()?;
    Ok(alloy::rpc::types::AccessList(entries))
}

fn required_u128(entry: &Bound<'_, PyDict>, key: &str) -> PyResult<u128> {
    entry
        .get_item(key)?
        .ok_or_else(|| PyValueError::new_err(format!("payload dict missing '{key}'")))?
        .extract()
        .map_err(|_| PyValueError::new_err(format!("payload field '{key}' must be an int")))
}

/// Build the crate's payload-failure record from the payload's failure
/// sub-dict — the FFI failures row keys (`bucket` / `fail_index` /
/// `revert_data`; the path id rides on the row). The revert bytes stay
/// `Bytes` here; the Python-facing hex string renders at the getter.
fn payload_failure_from_dict(failure: &Bound<'_, PyDict>) -> PyResult<PayloadFailure> {
    let bucket = match failure.get_item("bucket")? {
        Some(v) if !v.is_none() => v.extract::<String>()?,
        _ => "inline-fail".to_string(),
    };
    let fail_index = match failure.get_item("fail_index")? {
        Some(v) if !v.is_none() => Some(v.extract::<usize>().map_err(|_| {
            PyValueError::new_err("payload field 'fail_index' must be an int or null")
        })?),
        _ => None,
    };
    let revert_data = match failure.get_item("revert_data")? {
        Some(v) if !v.is_none() => {
            if let Ok(s) = v.extract::<String>() {
                let bytes =
                    alloy::primitives::hex::decode(s.trim_start_matches("0x")).map_err(|e| {
                        PyValueError::new_err(format!(
                            "payload field 'revert_data' is not hex: {e}"
                        ))
                    })?;
                alloy::primitives::Bytes::from(bytes)
            } else {
                let bytes: &[u8] = v.extract().map_err(|_| {
                    PyValueError::new_err("payload field 'revert_data' must be hex str or bytes")
                })?;
                alloy::primitives::Bytes::copy_from_slice(bytes)
            }
        }
        _ => alloy::primitives::Bytes::new(),
    };
    let reverting_frame = match failure.get_item("reverting_frame")? {
        Some(v) if !v.is_none() => {
            let frame = v.cast::<PyDict>().map_err(|_| {
                PyValueError::new_err("payload field 'reverting_frame' must be a dict or null")
            })?;
            Some(reverting_frame_from_dict(frame)?)
        }
        _ => None,
    };
    let zero_capital = match failure.get_item("zero_capital")? {
        Some(v) if !v.is_none() => {
            let deficit = v.cast::<PyDict>().map_err(|_| {
                PyValueError::new_err("payload field 'zero_capital' must be a dict or null")
            })?;
            Some(zero_capital_from_dict(deficit)?)
        }
        _ => None,
    };
    Ok(PayloadFailure {
        bucket,
        fail_index,
        revert_data,
        reverting_frame,
        zero_capital,
    })
}

/// One hex string from `frame`, decoded to bytes.
fn hex_bytes(entry: &Bound<'_, PyDict>, key: &str) -> PyResult<alloy::primitives::Bytes> {
    let raw: String = entry
        .get_item(key)?
        .ok_or_else(|| PyValueError::new_err(format!("payload failure frame missing '{key}'")))?
        .extract()
        .map_err(|_| {
            PyValueError::new_err(format!(
                "payload failure frame '{key}' must be a hex string"
            ))
        })?;
    let bytes = alloy::primitives::hex::decode(raw.trim_start_matches("0x")).map_err(|e| {
        PyValueError::new_err(format!("payload failure frame '{key}' is not hex: {e}"))
    })?;
    Ok(alloy::primitives::Bytes::from(bytes))
}

/// Build the attributed failing frame from its sub-dict — the fields
/// [`crate::simulation::render::sim_failure_to_dict`] renders, so the two
/// arms' dict shapes stay one.
fn reverting_frame_from_dict(
    frame: &Bound<'_, PyDict>,
) -> PyResult<degenbot_arbitrage::RevertingFrame> {
    let target_raw: String = frame
        .get_item("target")?
        .ok_or_else(|| PyValueError::new_err("payload failure frame missing 'target'"))?
        .extract()
        .map_err(|_| PyValueError::new_err("payload failure frame 'target' must be a string"))?;
    let target = degenbot_core::address_utils::parse_address(&target_raw)
        .map_err(|e| PyValueError::new_err(format!("bad failure-frame target: {e}")))?;
    let selector_bytes = hex_bytes(frame, "selector")?;
    let selector: [u8; 4] = selector_bytes.as_ref().try_into().map_err(|_| {
        PyValueError::new_err("payload failure frame 'selector' must be exactly 4 bytes")
    })?;
    let pool_id = match frame.get_item("pool_id")? {
        Some(v) if !v.is_none() => {
            let raw: String = v.extract().map_err(|_| {
                PyValueError::new_err(
                    "payload failure frame 'pool_id' must be a hex string or null",
                )
            })?;
            Some(raw.parse().map_err(|e| {
                PyValueError::new_err(format!(
                    "payload failure frame 'pool_id' is not a 32-byte hex word: {e}"
                ))
            })?)
        }
        _ => None,
    };
    let label: String = frame
        .get_item("label")?
        .ok_or_else(|| PyValueError::new_err("payload failure frame missing 'label'"))?
        .extract()
        .map_err(|_| PyValueError::new_err("payload failure frame 'label' must be a string"))?;
    let outcome_raw: String = frame
        .get_item("outcome_kind")?
        .ok_or_else(|| PyValueError::new_err("payload failure frame missing 'outcome_kind'"))?
        .extract()
        .map_err(|_| {
            PyValueError::new_err("payload failure frame 'outcome_kind' must be a string")
        })?;
    // The record vocabulary is the three spellings its constructors emit; any
    // other spelling is a payload defect, never a fourth kind.
    let outcome_kind = match outcome_raw.as_str() {
        "revert" => "revert",
        "success-unexpected" => "success-unexpected",
        "halt" => "halt",
        other => {
            return Err(PyValueError::new_err(format!(
                "payload failure frame 'outcome_kind' is not a frame outcome: {other}"
            )));
        }
    };
    let gas_used: u64 = frame
        .get_item("gas_used")?
        .ok_or_else(|| PyValueError::new_err("payload failure frame missing 'gas_used'"))?
        .extract()
        .map_err(|_| PyValueError::new_err("payload failure frame 'gas_used' must be an int"))?;
    Ok(degenbot_arbitrage::RevertingFrame {
        depth: required_usize(frame, "depth")?,
        target,
        selector,
        pool_id,
        revert_data: hex_bytes(frame, "revert_data")?,
        label,
        outcome_kind,
        gas_used,
    })
}

/// Build the typed capital deficit from its sub-dict (`asset` / `required` /
/// `available`) — the shape `zero_capital_to_dict` renders.
fn zero_capital_from_dict(
    entry: &Bound<'_, PyDict>,
) -> PyResult<degenbot_execution::ZeroCapitalDeficit> {
    let asset_raw: String = entry
        .get_item("asset")?
        .ok_or_else(|| PyValueError::new_err("payload deficit missing 'asset'"))?
        .extract()
        .map_err(|_| PyValueError::new_err("payload deficit 'asset' must be a string"))?;
    let asset = degenbot_core::address_utils::parse_address(&asset_raw)
        .map_err(|e| PyValueError::new_err(format!("bad deficit asset: {e}")))?;
    Ok(degenbot_execution::ZeroCapitalDeficit {
        asset,
        required: required_u128(entry, "required")?,
        available: required_u128(entry, "available")?,
    })
}

/// One required `usize` from `entry`.
fn required_usize(entry: &Bound<'_, PyDict>, key: &str) -> PyResult<usize> {
    entry
        .get_item(key)?
        .ok_or_else(|| PyValueError::new_err(format!("payload failure frame missing '{key}'")))?
        .extract()
        .map_err(|_| PyValueError::new_err(format!("payload failure frame '{key}' must be an int")))
}

/// The per-entry categorization verdict — Python switches its render
/// branch on kind and reads nothing else. (submit / unprofitable; failure
/// entries surface through the failures rows, not a verdict.)
impl PyPayloadVerdict {
    fn wrap(py: Python<'_>, candidate_id: CandidateId, kind: &'static str) -> Py<PyPayloadVerdict> {
        #[expect(clippy::unwrap_used)] // PyResult from Bound::new for a plain
        // pyclass cannot fail (no __new__ override, no GC-tracked fields).
        Py::new(py, PyPayloadVerdict { candidate_id, kind }).unwrap()
    }
}
#[pyclass(name = "PayloadVerdict", module = "degenbot._ffi.simulation")]
pub struct PyPayloadVerdict {
    /// The payload's candidate identity.
    pub(crate) candidate_id: CandidateId,
    pub(crate) kind: &'static str,
}

#[pymethods]
impl PyPayloadVerdict {
    /// The candidate the verdict belongs to.
    #[getter]
    fn candidate_id(&self) -> crate::simulation::identity::PyCandidateId {
        crate::simulation::identity::PyCandidateId::wrap(self.candidate_id)
    }

    /// "submit" | "unprofitable" — the arm tag (the threshold comparison ran
    /// Rust-side; Python renders the branch, it does not re-apply the rule).
    #[getter]
    fn kind(&self) -> &'static str {
        self.kind
    }
}

/// The merged inline-sim payload record set, built by
/// `merge_payload_results_py`. Rust owns every policy fact; Python renders +
/// stitches these getters into the merged outcome view.
#[pyclass(name = "PayloadOutcome", module = "degenbot._ffi.simulation")]
pub struct PyPayloadOutcome {
    /// The joined submit rows (the element type `dispatch_and_submit`
    /// re-extracts unchanged).
    pub(crate) candidates: Vec<SubmitCandidate>,
    /// Valid sims below the threshold (Rust-categorized).
    pub(crate) unprofitable_count: usize,
    /// The [sim-fail] rows (FFI failures-row shape).
    pub(crate) failures: Vec<(CandidateId, PayloadFailure)>,
    /// The [profit]-render `path_info` dicts (`path_info_to_py_dict` shape).
    pub(crate) path_info_dicts: Vec<(u64, Py<PyDict>)>,
    /// The per-entry arm verdicts (`candidate_id` + `kind`).
    pub(crate) verdicts: Vec<Py<PyPayloadVerdict>>,
}

#[pymethods]
impl PyPayloadOutcome {
    /// The submit rows — `list[SubmitCandidate]`, the `gas_profitable`
    /// handoff shape (each element re-extracts as a `PySubmitCandidate`).
    #[getter]
    fn candidates<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyList>> {
        let list = PyList::empty(py);
        for c in &self.candidates {
            let bound = Bound::new(
                py,
                crate::submission::submit::PySubmitCandidate { inner: c.clone() },
            )?;
            list.append(bound)?;
        }
        Ok(list)
    }

    /// Valid sims whose net profit fell below the threshold — the merged
    /// outcome's `gas_unprofitable_count` slice.
    #[getter]
    fn unprofitable_count(&self) -> usize {
        self.unprofitable_count
    }

    /// The [sim-fail] rows — list[dict] with the FFI failures row keys
    /// (`candidate` / `bucket` / `fail_index` / `revert_data`).
    #[getter]
    fn failures<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyList>> {
        let list = PyList::empty(py);
        for (candidate_id, failure) in &self.failures {
            let dict = PyDict::new(py);
            dict.set_item(
                "candidate",
                crate::simulation::identity::candidate_id_to_dict(py, candidate_id)?,
            )?;
            dict.set_item("bucket", &failure.bucket)?;
            match failure.fail_index {
                Some(idx) => dict.set_item("fail_index", idx)?,
                None => dict.set_item("fail_index", py.None())?,
            }
            // The revert bytes render as plain hex — the inline-sim payload
            // arm's historical shape (empty bytes → the empty string).
            dict.set_item(
                "revert_data",
                alloy::primitives::hex::encode(&failure.revert_data),
            )?;
            list.append(dict)?;
        }
        Ok(list)
    }

    /// `{path_id: path_info dict}` — the [profit]-render source (the SAME
    /// one-serializer shape the batch seam's `path_info_dict()` emits). The key
    /// is the PATH id: a path-info lookup precedes target selection and is
    /// shared by every deployment's candidate for that path.
    #[getter]
    fn path_infos<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        let dict = PyDict::new(py);
        for (pid, info) in &self.path_info_dicts {
            dict.set_item(pid, info.bind(py))?;
        }
        Ok(dict)
    }

    /// The per-entry verdicts — `list[PayloadVerdict]` (`path_id` + `kind`).
    #[getter]
    fn verdicts<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyList>> {
        let list = PyList::empty(py);
        for v in &self.verdicts {
            list.append(v.bind(py))?;
        }
        Ok(list)
    }
}
