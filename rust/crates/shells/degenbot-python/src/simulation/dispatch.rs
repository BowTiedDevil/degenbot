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
use crate::submission::params::{decode_hex_one_prefix, decode_hex_one_prefix_b256};
use degenbot_arbitrage::{CapturedSwap, PostSwapScalars, PostSwapState};
use degenbot_batch_executor::assembly::{merge_payload_results, AssemblyError, PayloadArm};
use degenbot_batch_executor::record::FailureDetail;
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
///
/// Every list-valued slot is PRESENCE: a missing key, or any non-list object
/// (`{}`, `''`, `b''` all iterate to nothing), is refused rather than read as
/// "no rows" — an empty sequence the sim never measured reads downstream as
/// measured-empty evidence. An explicit `None` and an empty `[]` stay distinct
/// answers: the record states there are no rows, or states there are none.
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

    let access_list = payload_access_list_slot(entry)?;

    let failure = payload_failure_slot(entry)?;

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
/// A missing key (or `None`) is REFUSED rather than parsed as an empty set: the
/// payload row is engine-born and its serializer always emits the list, so
/// absence means the dict was built by something else — and an absent capture
/// silently flattened to `[]` reads downstream as "the sim saw no swap", the
/// same fabricated-empty that mislabels a silent capture. `[]` stays a real
/// answer: it is what a run with no swap emits.
fn captured_swaps_from_payload(entry: &Bound<'_, PyDict>) -> PyResult<Vec<CapturedSwap>> {
    let Some(rows) = entry.get_item("captured_swaps")? else {
        return Err(PyValueError::new_err(
            "payload dict missing 'captured_swaps' (the inline sim's capture; an absent key is not an empty capture)",
        ));
    };
    if rows.is_none() {
        return Err(PyValueError::new_err(
            "payload field 'captured_swaps' is null (the inline sim's capture; null is not an empty capture)",
        ));
    }
    let rows = rows.cast_into::<PyList>().map_err(|_| {
        PyValueError::new_err(
            "payload field 'captured_swaps' must be a list of swap dicts (an iterable that yields nothing is not an empty capture)",
        )
    })?;
    rows.iter()
        .map(|row| captured_swap_from_dict(&row))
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
    // The render arm writes NULL scalars for a family that states none, so a
    // V2 row carries no post-swap state rather than three zeros; a V3/V4 row's
    // scalars are a measurement and must be present.
    let state = if family == SwapFamily::V2 {
        PostSwapState::AmountsOnly
    } else {
        let tick: i32 = field("tick")?
            .extract()
            .map_err(|_| PyValueError::new_err("captured swap 'tick' must be an int"))?;
        PostSwapState::Concentrated(PostSwapScalars {
            sqrt_price_x96: extract_python_u256(&field("sqrt_price_x96")?)?,
            liquidity: extract_python_u256(&field("liquidity")?)?,
            tick,
        })
    };
    Ok(CapturedSwap {
        emitter,
        family,
        amount0: extract_python_i256(&field("amount0")?)?,
        amount1: extract_python_i256(&field("amount1")?)?,
        state,
    })
}

/// The payload's `access_list` slot: an EXPLICIT null is a row whose sim
/// produced no warm slots, a list is the EIP-2930 rows that sim produced.
///
/// The slot is PRESENCE for the same reason `failure` is: the inline sim's
/// record always states it, so a row that lost the key would submit calldata
/// stripped of the warm slots the simulation priced — silently, on the money
/// path — while reading as "this sim warmed nothing".
fn payload_access_list_slot(
    entry: &Bound<'_, PyDict>,
) -> PyResult<Option<alloy::rpc::types::AccessList>> {
    // The family's dispatch row at this site (the central-matcher census
    // counts it, ADR-073 D2): absent, explicit null, or the rows.
    match entry.get_item("access_list")? {
        None => Err(PyValueError::new_err(
            "payload dict missing 'access_list' (an explicit null states the sim warmed nothing; an absent key is not that)",
        )),
        Some(v) if v.is_none() => Ok(None),
        Some(v) => Ok(Some(parse_payload_access_list(&v)?)),
    }
}

/// Parse the payload's access-list rows (the EIP-2930 JSON shape
/// `result_channel` emits: [{`address`, `storageKeys`: ["0x…32-byte hex", …]}, …])
/// into the alloy `AccessList`.
///
/// The storage keys decode through the submission seam's
/// [`decode_hex_one_prefix_b256`] — the same rule as the payload's own hex
/// fields and `parse_access_list`'s storage keys, because it is the same
/// function: one prefix in at most one case spelling, then a 32-byte word. The
/// two doors cannot disagree about `0x0x…` or `0X…` because neither owns a
/// rule of its own.
///
/// The rows are a LIST and each row states `storageKeys` (`[]` for an
/// address-only item): an iterable that yields nothing, or an entry that never
/// said which slots it warms, is malformed input rather than an empty access
/// list.
fn parse_payload_access_list(v: &Bound<'_, PyAny>) -> PyResult<alloy::rpc::types::AccessList> {
    let rows = v.cast::<PyList>().map_err(|_| {
        PyValueError::new_err(
            "payload field 'access_list' must be a list of {address, storageKeys} dicts",
        )
    })?;
    let entries = rows
        .iter()
        .map(|row_ob| {
            let row = row_ob
                .cast::<PyDict>()
                .map_err(|_| PyValueError::new_err("access-list row must be a dict"))?;
            let addr_str: String = row
                .get_item("address")?
                .ok_or_else(|| PyValueError::new_err("access-list row missing 'address'"))?
                .extract()
                .map_err(|_| PyValueError::new_err("access-list 'address' must be a hex string"))?;
            let address: alloy::primitives::Address =
                degenbot_core::address_utils::parse_address(&addr_str)
                    .map_err(|e| PyValueError::new_err(format!("bad access-list address: {e}")))?;
            let keys = row.get_item("storageKeys")?.ok_or_else(|| {
                PyValueError::new_err(
                    "access-list row missing 'storageKeys' (an address-only item states [])",
                )
            })?;
            if keys.is_none() {
                return Err(PyValueError::new_err(
                    "access-list row 'storageKeys' is null (an address-only item states [])",
                ));
            }
            let keys = keys.cast_into::<PyList>().map_err(|_| {
                PyValueError::new_err(
                    "access-list row 'storageKeys' must be a list of 32-byte hex strings",
                )
            })?;
            let storage_keys = keys
                .iter()
                .map(|key| {
                    let hex: String = key
                        .extract()
                        .map_err(|_| PyValueError::new_err("storage key must be a hex string"))?;
                    decode_hex_one_prefix_b256(&hex, "storage key")
                        .map_err(|e| PyValueError::new_err(format!("bad storage key: {e}")))
                })
                .collect::<PyResult<Vec<_>>>()?;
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

/// The payload's `failure` slot: an EXPLICIT null is a successful sim, a dict
/// is the failure record.
///
/// An absent key is REFUSED rather than read as success: a failed payload that
/// lost its record would be counted as ordinary unprofitable — or submitted, if
/// the row also carried a passing net — so the verdict would report a
/// simulation the engine never ran.
fn payload_failure_slot(entry: &Bound<'_, PyDict>) -> PyResult<Option<PayloadFailure>> {
    // The family's ONE dispatch row at this site (the central-matcher census
    // counts it, ADR-073 D2): absent, explicit null, or the failure dict.
    match entry.get_item("failure")? {
        None => Err(PyValueError::new_err(
            "payload dict missing 'failure' (an explicit null is a successful sim; an absent key is not)",
        )),
        Some(v) if v.is_none() => Ok(None),
        Some(v) => {
            let fdict = v
                .cast::<PyDict>()
                .map_err(|_| PyValueError::new_err("payload field 'failure' must be a dict or null"))?;
            Ok(Some(payload_failure_from_dict(fdict)?))
        }
    }
}

/// Build the crate's payload-failure record from the payload's failure
/// sub-dict — the FFI failures row keys (`bucket` / `fail_index` /
/// `revert_data`; the path id rides on the row). The revert bytes stay
/// `Bytes` here; the Python-facing hex string renders at the getter.
///
/// `bucket` and `revert_data` are REQUIRED: both are facts the sim measured,
/// so a default would report a classification and a revert payload it never
/// produced. An empty revert is the real answer `"0x"`, never an absent field.
/// `fail_index`, `reverting_frame`, and `zero_capital` are genuinely optional
/// (the core records `None` for an orchestration-only bucket), so absence
/// there reads as absence.
fn payload_failure_from_dict(failure: &Bound<'_, PyDict>) -> PyResult<PayloadFailure> {
    let bucket = required_bucket(failure)?;
    let revert_data = required_revert_data(failure)?;
    let fail_index = match failure.get_item("fail_index")? {
        Some(v) if !v.is_none() => Some(v.extract::<usize>().map_err(|_| {
            PyValueError::new_err("payload field 'fail_index' must be an int or null")
        })?),
        _ => None,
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
    // The three capture diagnostics: genuinely optional (the seam capture
    // counts no hooks, classifies no frames, and keeps no trace), so absence
    // reads as absence and never as a zero count or an empty trace.
    let log_hook_firings = match failure.get_item("log_hook_firings")? {
        Some(v) if !v.is_none() => Some(v.extract::<usize>().map_err(|_| {
            PyValueError::new_err("payload field 'log_hook_firings' must be an int or null")
        })?),
        _ => None,
    };
    let reverted_swaps = match failure.get_item("reverted_swaps")? {
        Some(v) if !v.is_none() => {
            let rows = v.cast::<PyList>().map_err(|_| {
                PyValueError::new_err(
                    "payload field 'reverted_swaps' must be a list of swap dicts or null",
                )
            })?;
            Some(
                rows.iter()
                    .map(|row| captured_swap_from_dict(&row))
                    .collect::<PyResult<Vec<_>>>()?,
            )
        }
        _ => None,
    };
    let call_trace = match failure.get_item("call_trace")? {
        Some(v) if !v.is_none() => {
            let lines = v.cast::<PyList>().map_err(|_| {
                PyValueError::new_err(
                    "payload field 'call_trace' must be a list of strings or null",
                )
            })?;
            Some(
                lines
                    .iter()
                    .map(|line| {
                        line.extract::<String>().map_err(|_| {
                            PyValueError::new_err(
                                "payload field 'call_trace' must be a list of strings or null",
                            )
                        })
                    })
                    .collect::<PyResult<Vec<_>>>()?,
            )
        }
        _ => None,
    };
    Ok(PayloadFailure {
        bucket,
        fail_index,
        revert_data,
        reverting_frame,
        zero_capital,
        log_hook_firings,
        reverted_swaps,
        call_trace,
    })
}

/// The failure record's bucket label — REQUIRED, never defaulted.
///
/// The label is the sim's own classification (the core `classify_revert` output,
/// or the orchestration bucket it recorded), so absence means the dict was built
/// by something else. The retired default (`inline-fail`) named no engine
/// producer at all: it reported a classification nothing ever made.
fn required_bucket(failure: &Bound<'_, PyDict>) -> PyResult<String> {
    let Some(v) = failure.get_item("bucket")? else {
        return Err(PyValueError::new_err(
            "payload failure dict missing 'bucket' (the sim's classification; there is no default)",
        ));
    };
    if v.is_none() {
        return Err(PyValueError::new_err(
            "payload field 'bucket' is null (the sim's classification; null is not a bucket)",
        ));
    }
    let bucket: String = v
        .extract()
        .map_err(|_| PyValueError::new_err("payload field 'bucket' must be a string"))?;
    if bucket.is_empty() {
        return Err(PyValueError::new_err(
            "payload field 'bucket' is empty (a bucket label names the failure)",
        ));
    }
    Ok(bucket)
}

/// The failure record's raw revert bytes — REQUIRED, never defaulted.
///
/// An empty revert is the real, frequent answer (an orchestration bucket never
/// reached the EVM, so nothing reverted): it is spelled `"0x"` or `b""`. A null
/// or absent field is not that answer — it says the record never stated its
/// revert bytes, and defaulting it to empty would print an empty revert the sim
/// never reported.
fn required_revert_data(failure: &Bound<'_, PyDict>) -> PyResult<alloy::primitives::Bytes> {
    let Some(v) = failure.get_item("revert_data")? else {
        return Err(PyValueError::new_err(
            "payload failure dict missing 'revert_data' (an empty revert is '0x', not an absent field)",
        ));
    };
    if v.is_none() {
        return Err(PyValueError::new_err(
            "payload field 'revert_data' is null (an empty revert is '0x', not null)",
        ));
    }
    if let Ok(raw) = v.extract::<String>() {
        return decode_hex_one_prefix(&raw).map_err(|e| {
            PyValueError::new_err(format!("payload field 'revert_data' is not hex: {e}"))
        });
    }
    let bytes: &[u8] = v.extract().map_err(|_| {
        PyValueError::new_err("payload field 'revert_data' must be hex str or bytes")
    })?;
    Ok(alloy::primitives::Bytes::copy_from_slice(bytes))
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
    decode_hex_one_prefix(&raw).map_err(|e| {
        PyValueError::new_err(format!("payload failure frame '{key}' is not hex: {e}"))
    })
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
    // The 8-key frame's `pool_id` is the same bytes32 the storage-key doors
    // name, so it decodes through the same width-parameterized function — one
    // byte rule and one case rule for every hex field on this seam, instead of
    // `B256::from_str`'s own tolerance beside it. Presence, like every other
    // frame key: the renderer writes it on all 8-key frames, and an absent key
    // would read as "this frame names no pool" without the frame saying so.
    let pool_id = match frame.get_item("pool_id")? {
        None => {
            return Err(PyValueError::new_err(
                "payload failure frame missing 'pool_id' (an explicit null states the call names no V4 pool)",
            ));
        }
        Some(v) if v.is_none() => None,
        Some(v) => {
            let raw: String = v.extract().map_err(|_| {
                PyValueError::new_err(
                    "payload failure frame 'pool_id' must be a hex string or null",
                )
            })?;
            Some(
                decode_hex_one_prefix_b256(&raw, "payload failure frame 'pool_id'").map_err(
                    |e| {
                        PyValueError::new_err(format!(
                            "payload failure frame 'pool_id' is not a 32-byte hex word: {e}"
                        ))
                    },
                )?,
            )
        }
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
    /// The [sim-fail] rows — the core per-candidate `FailureDetail` records
    /// (the fan-out's own `SimFailure`), rendered at the getter through the ONE
    /// failure serializer every entry arm uses.
    pub(crate) failures: Vec<FailureDetail>,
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

    /// The [sim-fail] rows — the ONE failure-record dict shape
    /// (`FailureDetail.record()`'s `[sim-fail]`/`[sim-diag]` keys: candidate /
    /// bucket / `fail_index` / `revert_data` / `reverting_frame` / `captured_swaps` /
    /// `log_hook_firings` / `reverted_swaps` / `call_trace` / `optimal_input` /
    /// `hop_outputs` / `zero_capital`), so a renderer reads one shape whichever arm
    /// produced the failure.
    #[getter]
    fn failures<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyList>> {
        let list = PyList::empty(py);
        for failure in &self.failures {
            list.append(crate::simulation::render::sim_failure_to_dict(py, failure)?)?;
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

#[cfg(test)]
#[expect(clippy::expect_used)] // assertions fail loudly by design
mod tests {
    use super::{payload_failure_from_dict, payload_row_from_dict};
    use pyo3::prelude::*;
    use pyo3::types::{PyDict, PyList};

    const TARGET: &str = "0x2222222222222222222222222222222222222222";
    const POOL_ID: &str = "0x4f88f7c99022eace4740c6898f59ce6a2e798a1e64ce54589720b7153eb224a7";

    /// The full 8-field reverting-frame dict a renderer emits.
    fn frame_dict(py: Python<'_>) -> PyResult<Bound<'_, PyDict>> {
        let frame = PyDict::new(py);
        frame.set_item("depth", 2)?;
        frame.set_item("target", TARGET)?;
        frame.set_item("selector", "0xcafebabe")?;
        frame.set_item("pool_id", POOL_ID)?;
        frame.set_item("revert_data", "0x080379a0")?;
        frame.set_item("label", "unknown:0x080379a0")?;
        frame.set_item("outcome_kind", "revert")?;
        frame.set_item("gas_used", 42)?;
        Ok(frame)
    }

    /// A failure sub-dict whose only interesting field is the frame: the two
    /// REQUIRED facts (bucket + revert bytes) are stated, so a frame case tests
    /// the frame rather than tripping the required-field refusals.
    fn frame_failure<'py>(
        py: Python<'py>,
        frame: Bound<'py, PyDict>,
    ) -> PyResult<Bound<'py, PyDict>> {
        let failure = PyDict::new(py);
        failure.set_item("bucket", "unknown:0x080379a0")?;
        failure.set_item("revert_data", "0x080379a0")?;
        failure.set_item("reverting_frame", frame)?;
        Ok(failure)
    }

    /// The failure sub-dict, optionally carrying the frame.
    fn failure_dict(py: Python<'_>) -> PyResult<Bound<'_, PyDict>> {
        let failure = PyDict::new(py);
        failure.set_item("bucket", "unknown:0x080379a0")?;
        failure.set_item("fail_index", 1)?;
        failure.set_item("revert_data", "0x080379a0")?;
        failure.set_item("reverting_frame", frame_dict(py)?)?;
        Ok(failure)
    }

    /// A whole payload dict as the result-channel serializer emits it.
    fn payload_dict(py: Python<'_>) -> PyResult<Bound<'_, PyDict>> {
        let dict = PyDict::new(py);
        let candidate = PyDict::new(py);
        candidate.set_item("path_id", 42)?;
        candidate.set_item("deployment_id", 1)?;
        dict.set_item("candidate", candidate)?;
        dict.set_item("gross_profit", 1_000_000)?;
        dict.set_item("net_profit", 900_000)?;
        dict.set_item("gas_used", 21_000)?;
        dict.set_item("priority_fee", 1_000_000_000)?;
        dict.set_item("base_fee_next", 1_000_000_000)?;
        dict.set_item(
            "execute_calldata",
            pyo3::types::PyBytes::new(py, &[0x11, 0x22]),
        )?;
        dict.set_item("access_list", py.None())?;
        dict.set_item("failure", failure_dict(py)?)?;
        dict.set_item("captured_swaps", PyList::empty(py))?;
        Ok(dict)
    }

    /// The dict door's frame parser is lossless: every one of the 8 fields the
    /// renderer writes comes back on the core frame. A regression that accepts
    /// any `outcome_kind` spelling, defaults `pool_id`, or drops a field would
    /// pass every test that starts from an already-built `RevertingFrame`.
    #[test]
    fn the_dict_door_round_trips_all_eight_frame_fields() {
        Python::attach(|py| {
            let failure = failure_dict(py).expect("dict builds");
            let parsed = payload_failure_from_dict(&failure).expect("the frame parses");

            let frame = parsed.reverting_frame.expect("the frame survives the door");
            assert_eq!(frame.depth, 2);
            assert_eq!(
                frame.target,
                degenbot_core::address_utils::parse_address(TARGET).expect("valid target")
            );
            assert_eq!(frame.selector, [0xca, 0xfe, 0xba, 0xbe]);
            assert_eq!(
                frame.pool_id,
                Some(POOL_ID.parse().expect("a 32-byte pool id"))
            );
            assert_eq!(frame.revert_data.as_ref(), &[0x08, 0x03, 0x79, 0xa0]);
            assert_eq!(frame.label, "unknown:0x080379a0");
            assert_eq!(frame.outcome_kind, "revert");
            assert_eq!(frame.gas_used, 42);
            // The row-level fields ride beside it unchanged.
            assert_eq!(parsed.bucket, "unknown:0x080379a0");
            assert_eq!(parsed.fail_index, Some(1));
            assert_eq!(parsed.revert_data.as_ref(), &[0x08, 0x03, 0x79, 0xa0]);
        });
    }

    /// A frame spelling the record vocabulary does not define is a payload
    /// defect, not a fourth kind.
    #[test]
    fn the_dict_door_refuses_an_unknown_outcome_kind() {
        Python::attach(|py| {
            let frame = frame_dict(py).expect("dict builds");
            frame
                .set_item("outcome_kind", "success")
                .expect("overwrite");
            let failure = frame_failure(py, frame).expect("failure builds");
            let err = payload_failure_from_dict(&failure).expect_err("refused");
            assert!(
                err.to_string().contains("is not a frame outcome"),
                "the refusal names the defect: {err}"
            );
        });
    }

    /// A selector is 4 bytes: a 3-byte one is malformed input, never padded and
    /// never guessed.
    #[test]
    fn the_dict_door_refuses_a_three_byte_selector() {
        Python::attach(|py| {
            let frame = frame_dict(py).expect("dict builds");
            frame.set_item("selector", "0xcafeba").expect("overwrite");
            let failure = frame_failure(py, frame).expect("failure builds");
            let err = payload_failure_from_dict(&failure).expect_err("refused");
            assert!(
                err.to_string().contains("exactly 4 bytes"),
                "the refusal names the width: {err}"
            );
        });
    }

    /// A frame missing one of its fields is refused: a defaulted field would
    /// report an attribution the engine never made.
    #[test]
    fn the_dict_door_refuses_a_frame_missing_a_field() {
        Python::attach(|py| {
            let frame = frame_dict(py).expect("dict builds");
            frame.del_item("gas_used").expect("remove one field");
            let failure = frame_failure(py, frame).expect("failure builds");
            let err = payload_failure_from_dict(&failure).expect_err("refused");
            assert!(
                err.to_string().contains("missing 'gas_used'"),
                "the refusal names the absent field: {err}"
            );
        });
    }

    /// The capture is part of the record: a payload dict without it is refused
    /// rather than read as "the sim saw no swap". An explicit empty list is the
    /// real empty capture and parses.
    #[test]
    fn the_dict_door_refuses_a_payload_without_its_capture() {
        Python::attach(|py| {
            let entry = payload_dict(py).expect("dict builds");
            entry
                .del_item("captured_swaps")
                .expect("remove the capture");
            let err = payload_row_from_dict(&entry).expect_err("refused");
            assert!(
                err.to_string().contains("missing 'captured_swaps'"),
                "the refusal names the absent capture: {err}"
            );

            entry.set_item("captured_swaps", py.None()).expect("null");
            let err = payload_row_from_dict(&entry).expect_err("refused");
            assert!(err.to_string().contains("is null"), "{err}");

            entry
                .set_item("captured_swaps", PyList::empty(py))
                .expect("empty");
            let row = payload_row_from_dict(&entry).expect("an empty capture parses");
            assert!(
                row.captured_swaps.is_empty(),
                "an empty capture parses to no swaps: {:?}",
                row.captured_swaps
            );
        });
    }

    /// One prefix, exactly: `0x0xab` is malformed, and neither a prefixed nor a
    /// bare spelling is silently trimmed into validity.
    #[test]
    fn the_hex_door_accepts_exactly_one_prefix() {
        Python::attach(|py| {
            let failure = PyDict::new(py);
            failure.set_item("bucket", "empty").expect("set");
            failure.set_item("revert_data", "0x0xab").expect("set");
            let err = payload_failure_from_dict(&failure).expect_err("refused");
            assert!(err.to_string().contains("is not hex"), "{err}");

            for accepted in ["0xab", "ab"] {
                let failure = PyDict::new(py);
                failure.set_item("bucket", "empty").expect("set");
                failure.set_item("revert_data", accepted).expect("set");
                let parsed =
                    payload_failure_from_dict(&failure).expect("one prefix or none decodes");
                assert_eq!(parsed.revert_data.as_ref(), &[0xab], "{accepted}");
            }
        });
    }

    /// The payload's `failure` slot is PRESENCE, not a default: an explicit null
    /// is a successful sim, and an absent key is refused — a failed row that lost
    /// its record would be counted as ordinary unprofitable (or submitted, if it
    /// carried a passing net).
    #[test]
    fn the_dict_door_refuses_a_payload_without_its_failure_slot() {
        Python::attach(|py| {
            let entry = payload_dict(py).expect("dict builds");
            entry.del_item("failure").expect("remove the slot");
            let err = payload_row_from_dict(&entry).expect_err("refused");
            assert!(
                err.to_string().contains("missing 'failure'"),
                "the refusal names the absent slot: {err}"
            );

            entry.set_item("failure", py.None()).expect("explicit null");
            let row = payload_row_from_dict(&entry).expect("an explicit null is a success");
            assert!(row.failure.is_none());
        });
    }

    /// A failure record's bucket is the sim's OWN classification — required, and
    /// never the retired `inline-fail` default no engine producer emitted.
    #[test]
    fn the_dict_door_requires_the_failure_bucket() {
        Python::attach(|py| {
            let failure = PyDict::new(py);
            failure.set_item("revert_data", "0x").expect("set");
            let err = payload_failure_from_dict(&failure).expect_err("refused");
            assert!(
                err.to_string().contains("missing 'bucket'"),
                "the refusal names the absent bucket: {err}"
            );

            failure.set_item("bucket", py.None()).expect("null");
            let err = payload_failure_from_dict(&failure).expect_err("refused");
            assert!(err.to_string().contains("is null"), "{err}");

            failure.set_item("bucket", "").expect("blank");
            let err = payload_failure_from_dict(&failure).expect_err("refused");
            assert!(err.to_string().contains("is empty"), "{err}");

            failure
                .set_item("bucket", "unknown:0x080379a0")
                .expect("the sim's label");
            let parsed = payload_failure_from_dict(&failure).expect("a stated bucket parses");
            assert_eq!(parsed.bucket, "unknown:0x080379a0");
        });
    }

    /// A failure record's revert bytes are required too: `"0x"` (an
    /// orchestration bucket never reached the EVM) is the real empty answer, and
    /// a null or absent field is a record that never stated them.
    #[test]
    fn the_dict_door_requires_the_failure_revert_data() {
        Python::attach(|py| {
            let failure = PyDict::new(py);
            failure.set_item("bucket", "int128-overflow").expect("set");
            let err = payload_failure_from_dict(&failure).expect_err("refused");
            assert!(
                err.to_string().contains("missing 'revert_data'"),
                "the refusal names the absent bytes: {err}"
            );

            failure.set_item("revert_data", py.None()).expect("null");
            let err = payload_failure_from_dict(&failure).expect_err("refused");
            assert!(err.to_string().contains("is null"), "{err}");

            failure
                .set_item("revert_data", "0x")
                .expect("the empty revert");
            let parsed = payload_failure_from_dict(&failure).expect("an empty revert parses");
            assert_eq!(parsed.revert_data.len(), 0);

            failure
                .set_item("revert_data", pyo3::types::PyBytes::new(py, &[0xca, 0xfe]))
                .expect("raw bytes");
            let parsed = payload_failure_from_dict(&failure).expect("bytes parse");
            assert_eq!(parsed.revert_data.as_ref(), &[0xca, 0xfe]);
        });
    }

    /// 32 bytes of storage key as bare hex — the body every accepted spelling
    /// decodes to, and the key a second prefix must not be trimmed into.
    const KEY_BODY: &str = "00000000000000000000000000000000000000000000000000000000000000ab";

    /// The three non-list spellings every list slot refuses: a dict, a string
    /// and empty bytes all iterate to nothing, so a door that accepts any
    /// iterable reads malformed input as a measured-empty sequence.
    fn not_lists(py: Python<'_>) -> [Bound<'_, PyAny>; 3] {
        [
            PyDict::new(py).into_any(),
            pyo3::types::PyString::new(py, "").into_any(),
            pyo3::types::PyBytes::new(py, &[]).into_any(),
        ]
    }

    /// The word `KEY_BODY` decodes to.
    fn key_word() -> alloy::primitives::B256 {
        let body = alloy::primitives::hex::decode(KEY_BODY).expect("32 bytes of hex");
        alloy::primitives::B256::from(<[u8; 32]>::try_from(body.as_slice()).expect("32 bytes"))
    }

    /// One web3-shape access-list row naming `key`.
    fn access_row<'py>(py: Python<'py>, key: &str) -> PyResult<Bound<'py, PyDict>> {
        let row = PyDict::new(py);
        row.set_item("address", TARGET)?;
        row.set_item("storageKeys", PyList::new(py, [key])?)?;
        Ok(row)
    }

    /// Set `entry`'s `access_list` to the single row naming `key`.
    fn with_access_key(py: Python<'_>, entry: &Bound<'_, PyDict>, key: &str) -> PyResult<()> {
        entry.set_item("access_list", PyList::new(py, [access_row(py, key)?])?)
    }

    /// The payload's `access_list` slot is PRESENCE, like its `failure` slot: an
    /// explicit null is "this sim warmed nothing", a list is the rows it warmed,
    /// and an absent key is neither — a row that lost the slot would submit
    /// calldata stripped of the warm slots the simulation priced, silently, on
    /// the money path.
    #[test]
    fn the_dict_door_requires_the_payload_access_list_slot() {
        Python::attach(|py| {
            let entry = payload_dict(py).expect("dict builds");
            entry.del_item("access_list").expect("remove the slot");
            let err = payload_row_from_dict(&entry).expect_err("refused");
            assert!(
                err.to_string().contains("missing 'access_list'"),
                "the refusal names the absent slot: {err}"
            );

            entry
                .set_item("access_list", py.None())
                .expect("explicit null");
            let row = payload_row_from_dict(&entry).expect("an explicit null is no warm slots");
            assert!(row.access_list.is_none());

            entry
                .set_item("access_list", PyList::empty(py))
                .expect("the measured-empty rows");
            let row = payload_row_from_dict(&entry).expect("an empty list is the real answer");
            let list = row.access_list.expect("Some(empty) not None");
            assert!(
                list.0.is_empty(),
                "an empty access list stays empty: {:?}",
                list.0
            );
        });
    }

    /// An access list is a LIST: `{}`, `''` and `b''` iterate to nothing, so a
    /// door that accepts any iterable reads malformed input as a measured-empty
    /// access list instead of refusing it.
    #[test]
    fn the_dict_door_refuses_a_non_list_access_list() {
        Python::attach(|py| {
            let entry = payload_dict(py).expect("dict builds");
            for not_a_list in not_lists(py) {
                entry
                    .set_item("access_list", &not_a_list)
                    .expect("set the shape");
                let err = payload_row_from_dict(&entry).expect_err("refused");
                assert!(
                    err.to_string().contains("must be a list"),
                    "the refusal names the shape: {err}"
                );
            }
        });
    }

    /// An access-list row states its `storageKeys` (`[]` for an address-only
    /// item) and states them as a list: an absent field, a null, or a non-list
    /// is malformed input, never an item that warms no slot.
    #[test]
    fn the_dict_door_requires_the_access_list_row_storage_keys() {
        Python::attach(|py| {
            let entry = payload_dict(py).expect("dict builds");
            let row = PyDict::new(py);
            row.set_item("address", TARGET).expect("set");
            entry
                .set_item("access_list", PyList::new(py, [row]).expect("list"))
                .expect("set");
            let err = payload_row_from_dict(&entry).expect_err("refused");
            assert!(
                err.to_string().contains("missing 'storageKeys'"),
                "the refusal names the absent field: {err}"
            );

            for not_a_list in not_lists(py) {
                entry
                    .set_item("access_list", PyList::new(py, [&not_a_list]).expect("list"))
                    .expect("set the row");
                // The row is not a dict now: refused as a row before its keys.
                assert!(payload_row_from_dict(&entry).is_err());

                let row = PyDict::new(py);
                row.set_item("address", TARGET).expect("set");
                row.set_item("storageKeys", &not_a_list)
                    .expect("set the keys");
                entry
                    .set_item("access_list", PyList::new(py, [row]).expect("list"))
                    .expect("set");
                let err = payload_row_from_dict(&entry).expect_err("refused");
                assert!(
                    err.to_string().contains("storageKeys"),
                    "the refusal names the field: {err}"
                );
            }

            let row = PyDict::new(py);
            row.set_item("address", TARGET).expect("set");
            row.set_item("storageKeys", py.None()).expect("null");
            entry
                .set_item("access_list", PyList::new(py, [row]).expect("list"))
                .expect("set");
            let err = payload_row_from_dict(&entry).expect_err("refused");
            assert!(err.to_string().contains("is null"), "{err}");

            let row = PyDict::new(py);
            row.set_item("address", TARGET).expect("set");
            row.set_item("storageKeys", PyList::empty(py))
                .expect("empty");
            entry
                .set_item("access_list", PyList::new(py, [row]).expect("list"))
                .expect("set");
            let parsed = payload_row_from_dict(&entry).expect("an address-only item parses");
            let list = parsed.access_list.expect("Some");
            assert!(
                list.0[0].storage_keys.is_empty(),
                "an address-only item carries no storage keys: {:?}",
                list.0[0].storage_keys
            );
        });
    }

    /// ONE hex rule, both access-list doors: the payload's parser and the
    /// submission seam's `parse_access_list` accept and refuse the SAME
    /// spellings, because the rule is one shared function. Before this pin the
    /// payload door decoded with the tolerant alloy decoder while the
    /// submission door pre-validated `0x`, so the two disagreed about the
    /// `0X` case spelling the doc claimed they shared a rule for.
    #[test]
    fn both_access_list_doors_apply_one_hex_rule() {
        Python::attach(|py| {
            let entry = payload_dict(py).expect("dict builds");
            let cases = [
                (format!("0x{KEY_BODY}"), true),
                (KEY_BODY.to_string(), true),
                (format!("0X{KEY_BODY}"), true),
                (format!("0x{}", KEY_BODY.to_uppercase()), true),
                (format!("0x0x{KEY_BODY}"), false),
                (format!("0X0X{KEY_BODY}"), false),
                (format!("0x{}", &KEY_BODY[2..]), false),
                (format!("0x{}", &KEY_BODY[1..]), false),
                ("0xzz".to_string(), false),
            ];
            for (spelling, expected) in cases {
                with_access_key(py, &entry, &spelling).expect("set the key");
                let payload_arm = payload_row_from_dict(&entry);
                let submission_rows =
                    PyList::new(py, [access_row(py, &spelling).expect("row")]).expect("list");
                let submission_arm = crate::submission::params::parse_access_list(&submission_rows);

                assert_eq!(
                    payload_arm.is_ok(),
                    expected,
                    "payload door on `{spelling}`: {payload_arm:?}"
                );
                assert_eq!(
                    submission_arm.is_ok(),
                    expected,
                    "submission door on `{spelling}`: {submission_arm:?}"
                );
                if let (Ok(row), Ok(list)) = (&payload_arm, &submission_arm) {
                    let parsed = row.access_list.as_ref().expect("Some");
                    assert_eq!(
                        parsed.0[0].storage_keys, list.0[0].storage_keys,
                        "both doors decode `{spelling}` to the same slot"
                    );
                    assert_eq!(parsed.0[0].storage_keys, vec![key_word()], "{spelling}");
                }
            }
        });
    }

    /// The capture is a list for the same reason: `{}`, `''` and `b''` are
    /// malformed input, not an empty capture.
    #[test]
    fn the_dict_door_refuses_a_non_list_capture() {
        Python::attach(|py| {
            let entry = payload_dict(py).expect("dict builds");
            for not_a_list in not_lists(py) {
                entry
                    .set_item("captured_swaps", &not_a_list)
                    .expect("set the shape");
                let err = payload_row_from_dict(&entry).expect_err("refused");
                assert!(
                    err.to_string().contains("must be a list"),
                    "the refusal names the shape: {err}"
                );
            }

            entry
                .set_item("captured_swaps", PyList::empty(py))
                .expect("the measured-empty capture");
            let row = payload_row_from_dict(&entry).expect("an empty list is the real answer");
            assert!(
                row.captured_swaps.is_empty(),
                "an empty capture list parses to no swaps: {:?}",
                row.captured_swaps
            );
        });
    }

    /// The capture diagnostics are optional as VALUES (the seam capture
    /// classifies no frames, so absence is the answer) but never as SHAPES: a
    /// non-list is malformed input, not a capture that saw nothing.
    #[test]
    fn the_dict_door_refuses_non_list_capture_diagnostics() {
        Python::attach(|py| {
            for key in ["reverted_swaps", "call_trace"] {
                for not_a_list in not_lists(py) {
                    let failure = failure_dict(py).expect("dict builds");
                    failure.set_item(key, &not_a_list).expect("set the shape");
                    let err = payload_failure_from_dict(&failure).expect_err("refused");
                    assert!(
                        err.to_string().contains(key),
                        "the refusal names `{key}`: {err}"
                    );
                }
            }

            let failure = failure_dict(py).expect("dict builds");
            let parsed = payload_failure_from_dict(&failure).expect("absence parses");
            assert!(parsed.reverted_swaps.is_none());
            assert!(parsed.call_trace.is_none());
        });
    }

    /// The 8-key frame's `pool_id` is the same bytes32 the storage-key doors
    /// name: presence (an absent key would read as "names no pool" without the
    /// frame saying so), explicit null for "this call names no V4 pool", and the
    /// shared one-prefix/32-byte rule rather than `B256::from_str`'s own.
    #[test]
    fn the_dict_door_requires_the_frame_pool_id_through_the_shared_decode() {
        Python::attach(|py| {
            let frame = frame_dict(py).expect("dict builds");
            frame.del_item("pool_id").expect("remove the key");
            let failure = frame_failure(py, frame).expect("failure builds");
            let err = payload_failure_from_dict(&failure).expect_err("refused");
            assert!(
                err.to_string().contains("missing 'pool_id'"),
                "the refusal names the absent key: {err}"
            );

            let frame = frame_dict(py).expect("dict builds");
            frame.set_item("pool_id", py.None()).expect("null");
            let failure = frame_failure(py, frame).expect("failure builds");
            let parsed = payload_failure_from_dict(&failure).expect("null parses");
            assert!(parsed.reverting_frame.expect("frame").pool_id.is_none());

            for accepted in [format!("0x{KEY_BODY}"), format!("0X{KEY_BODY}")] {
                let frame = frame_dict(py).expect("dict builds");
                frame.set_item("pool_id", accepted.as_str()).expect("set");
                let failure = frame_failure(py, frame).expect("failure builds");
                let parsed = payload_failure_from_dict(&failure).expect("the word parses");
                assert_eq!(
                    parsed.reverting_frame.expect("frame").pool_id,
                    Some(key_word()),
                    "{accepted}"
                );
            }

            let refusals = [
                format!("0x0x{KEY_BODY}"),
                format!("0x{}", "11".repeat(20)),
                format!("0x{}", &KEY_BODY[2..]),
                "0xzz".to_string(),
            ];
            for refused in refusals {
                let frame = frame_dict(py).expect("dict builds");
                frame.set_item("pool_id", refused.as_str()).expect("set");
                let failure = frame_failure(py, frame).expect("failure builds");
                let err = payload_failure_from_dict(&failure).expect_err("refused");
                assert!(
                    err.to_string().contains("not a 32-byte hex word"),
                    "the refusal names the field: {refused}: {err}"
                );
            }
        });
    }
}
