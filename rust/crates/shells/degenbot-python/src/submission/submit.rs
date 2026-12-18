//! `dispatch_and_submit_py` / `fetch_fee_history_py` — the `PyO3` seams over the
//! core submit-orchestration leaves ([`dispatch_and_submit`] + [
//! `fetch_fee_history`]) + the `PySubmitCandidate` builder + the local
//! [`ReceiptProbe`] impl.
//!
//! `dispatch_and_submit_py` owns the submit tail (the mutual-exclusion guard →
//! nonce claim → access-list re-compute → sign → `eth_sendRawTransaction` →
//! `reserve_pools` → monitor-spawn); `fetch_fee_history_py` owns the
//! `eth_feeHistory` read + hex decode + dispatcher recording.
//!
//! # GIL discipline (ADR-005)
//!
//! Both `#[pyfunction]`s are `async` + release the GIL across the RPC `.await`s
//! (`future_into_py` runs the future on the tokio runtime the Python event loop
//! drives — the GIL is NOT held while `eth_sendRawTransaction` /
//! `eth_createAccessList` / `eth_feeHistory` block on the network). The arg
//! extraction (candidate build, address parse, percentiles) is done under the
//! GIL before the `await`; the result wrap (Python dicts from `SubmitRecord`)
//! is done under the GIL after.
//!
//! # The receipt probe (orphan-rule solution)
//!
//! [`ReceiptProbe`] is a foreign trait (from `degenbot_submission`) + the
//! `AlloyProvider` it polls is a foreign type — but the impl is
//! on [`PyReceiptProbe`], a LOCAL struct defined in this crate, so the orphan
//! rule is satisfied. The probe reads the typed receipt fields
//! (`block_number`, `block_hash`) and rechecks the receipt's block hash
//! against the canonical chain before reporting confirmation.

use crate::ambient_runtime::future_into_py;
use crate::prelude::*;
use crate::rpc::async_provider::PyAsyncAlloyProvider;
use crate::submission::dispatcher::PyDispatcher;
use crate::submission::params::parse_access_list;
use crate::submission::signer::PyTxSigner;
use degenbot_submission::{
    dispatch_and_submit, fetch_fee_history, PoolKey, ReceiptProbe, SkipReason, SubmissionTarget,
    SubmitCandidate, SubmitOutcome, SubmitRecord,
};
use pyo3::exceptions::PyValueError;
use pyo3::types::{PyBool, PyBytes, PyDict, PyList, PySet, PyTuple};
use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use crate::provider::AlloyProvider;
use alloy::primitives::{B256, U256};
use alloy::rpc::types::AccessList as AlloyAccessList;

/// `PySubmitCandidate` — the builder the Python submit-tail constructs from
/// each `gas_profitable` entry before handing the batch to
/// [`dispatch_and_submit_py`].
///
/// Fields mirror [`SubmitCandidate`] 1:1. Python passes:
///  * `candidate_id`: the [`PyCandidateId`] the sim record carries (path +
///    deployment — the composite identity, never a bare path id)
///  * `gas_used`: `int`
///  * `gross_profit`, `net_profit`: `int` (wei)
///  * `priority_fee`, `base_fee_next`: `int` (wei)
///  * `execute_calldata`: `bytes`
///  * `execution_target`: hex string — the `to` of the encoded transaction
///    (the deployment's target, not a session-global executor)
///  * `access_list`: web3-shape list (optional; `None` to skip)
///  * `path_pools`: `set[str] | list[str] | tuple[str, ...] | None` — the
///    path's pool keys as any of those containers (V4 `pool_id_hex` / V2-V3
///    `pool_address`); `None` declares no keys
///  * `value`: `int` wei (optional; the encoded transaction's native value,
///    `0` — the built-in settlement call — when omitted)
#[pyclass(name = "SubmitCandidate", module = "degenbot._ffi.submission")]
pub struct PySubmitCandidate {
    pub(crate) inner: SubmitCandidate,
}

#[pymethods]
impl PySubmitCandidate {
    /// Build a submit candidate from the dispatch fan-out's per-path fields.
    ///
    /// All money fields are wei (`int`). The priority fee is the caller's: the
    /// fee its deployment resolved — its own `FeePolicy` fee, the fixed floor by
    /// default, or the strategy-computed market fee when the deployment selected
    /// `FeeSizing::MarketAware` — passed in, never recomputed here.
    #[new]
    #[pyo3(signature = (
        candidate_id, gross_profit, net_profit, gas_used, priority_fee,
        base_fee_next, execute_calldata, execution_target,
        access_list=None, path_pools=None, value=None,
    ))]
    #[expect(clippy::too_many_arguments)]
    fn new(
        py: Python<'_>,
        candidate_id: &crate::simulation::identity::PyCandidateId,
        gross_profit: &Bound<'_, PyAny>,
        net_profit: &Bound<'_, PyAny>,
        gas_used: u64,
        priority_fee: u128,
        base_fee_next: u128,
        execute_calldata: &Bound<'_, PyBytes>,
        execution_target: &str,
        access_list: Option<Bound<'_, PyList>>,
        path_pools: Option<Bound<'_, PyAny>>,
        value: Option<Bound<'_, PyAny>>,
    ) -> PyResult<Self> {
        let gross = int_to_u256(py, gross_profit)?;
        let net = int_to_u256(py, net_profit)?;
        let value = match value {
            Some(raw) => int_to_u256(py, &raw)?,
            None => U256::ZERO,
        };
        let target = crate::address_utils::parse_address(execution_target)
            .map_err(|e| PyValueError::new_err(format!("Invalid execution target: {e}")))?;
        let calldata = execute_calldata.as_bytes().to_vec();

        let access_list: Option<AlloyAccessList> =
            access_list.map(|lst| parse_access_list(&lst)).transpose()?;

        let path_pools: HashSet<PoolKey> = match path_pools {
            Some(p) => path_pool_keys(&p)?,
            None => HashSet::new(),
        };

        let inner = SubmitCandidate {
            candidate_id: candidate_id.inner(),
            gross_profit: gross,
            net_profit: net,
            gas_used,
            priority_fee,
            base_fee_next,
            execute_calldata: calldata.into(),
            value,
            execution_target: target,
            access_list,
            path_pools,
        };
        Ok(Self { inner })
    }

    #[getter]
    fn candidate_id(&self) -> crate::simulation::identity::PyCandidateId {
        crate::simulation::identity::PyCandidateId::wrap(self.inner.candidate_id)
    }

    #[getter]
    fn gross_profit<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        alloy_py::u256_to_py(py, &self.inner.gross_profit)
    }

    #[getter]
    fn net_profit<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        alloy_py::u256_to_py(py, &self.inner.net_profit)
    }

    /// The composed `execute(bytes, uint256)` calldata (the exact bytes the
    /// submit leaf signs + broadcasts). Forensic/fork-replay seam: a
    /// candidate judged submittable must be replayable at its solve block.
    #[getter]
    fn execute_calldata<'py>(&self, py: Python<'py>) -> Bound<'py, PyBytes> {
        PyBytes::new(py, &self.inner.execute_calldata)
    }

    #[getter]
    fn gas_used(&self) -> u64 {
        self.inner.gas_used
    }

    #[getter]
    fn priority_fee(&self) -> u128 {
        self.inner.priority_fee
    }

    /// The mutual-exclusion pool-key set the join stamped; the
    /// parity-test read surface — the payload arm's rows must carry the
    /// byte-identical set the FFI batch join derives for the same path. The
    /// strings are the `PoolKey` display forms (V4 `pool_id_hex`; V2/V3
    /// EIP-55 checksummed addresses).
    #[getter]
    fn path_pools(&self) -> HashSet<String> {
        self.inner
            .path_pools
            .iter()
            .map(|k| k.as_str().to_string())
            .collect()
    }
}

/// The mutual-exclusion pool keys one candidate's path blocks.
///
/// The dispatch join derives a SET, and a list or tuple states the same string
/// set. A dict, a string, and bytes are none of those: they iterate to nothing,
/// so accepting an arbitrary iterable would read malformed input as a path that
/// blocked no pool — the empty set a parity read then compares as agreement.
///
/// # Errors
///
/// `ValueError` when the collection or one of its entries is not a pool-key
/// string.
fn path_pool_keys(path_pools: &Bound<'_, PyAny>) -> PyResult<HashSet<PoolKey>> {
    let items: Vec<Bound<'_, PyAny>> = if let Ok(set) = path_pools.cast::<PySet>() {
        set.iter().collect()
    } else if let Ok(list) = path_pools.cast::<PyList>() {
        list.iter().collect()
    } else if let Ok(tuple) = path_pools.cast::<PyTuple>() {
        tuple.iter().collect()
    } else {
        return Err(PyValueError::new_err(
            "path_pools must be a set or a list/tuple of pool-key strings (a dict, a string, \
             and bytes iterate to nothing)",
        ));
    };
    items
        .into_iter()
        .map(|item| {
            let spelling: String = item.extract().map_err(|_| {
                PyValueError::new_err("path_pools entries must be pool-key strings")
            })?;
            Ok(PoolKey::from(spelling))
        })
        .collect()
}

/// The local `ReceiptProbe` impl — reads the typed receipt fields and
/// rechecks canonical inclusion through `AlloyProvider`.
///
/// Holds a clone of the `AlloyProvider` the caller passes (its inner transport
/// is `Arc`-shared) so the spawned monitor tasks can poll receipts and the
/// canonical block hash without crossing back into Python per-poll (ADR-005 —
/// the monitor is pure Rust-side coordination state release).
pub(crate) struct PyReceiptProbe {
    provider: AlloyProvider,
}

impl PyReceiptProbe {
    /// Clone the typed provider handle the probe reads through.
    pub(crate) fn new(provider: &AlloyProvider) -> Self {
        Self {
            provider: provider.clone(),
        }
    }
}

/// Map a refused settlement-lane resolution onto the seam's error family: the
/// host that owns this submission has no lane it can stamp through, or its
/// lane signs for a different operator account.
pub(crate) fn settlement_lane_error(refusal: &degenbot_submission::LaneRefusal) -> PyErr {
    pyo3::exceptions::PyRuntimeError::new_err(format!(
        "settlement submission requires the engine's own nonce lane: {refusal}"
    ))
}

impl ReceiptProbe for PyReceiptProbe {
    fn receipt_inclusion(
        &self,
        tx_hash: B256,
    ) -> Pin<
        Box<
            dyn Future<
                    Output = degenbot_submission::SubmissionResult<
                        Option<degenbot_submission::monitor::ReceiptInclusion>,
                    >,
                > + Send
                + '_,
        >,
    > {
        let provider = self.provider.clone();
        Box::pin(async move {
            // An absent receipt is chain state (pending), not an error; a
            // transport failure propagates like the Python oracle's
            // non-TransactionNotFound path.
            let receipt = provider
                .get_transaction_receipt(&tx_hash.to_string())
                .await
                .map_err(|e| degenbot_submission::SubmissionError::MonitorProbe(e.to_string()))?;
            let Some(receipt) = receipt else {
                return Ok(None);
            };
            let (Some(block_number), Some(block_hash)) = (receipt.block_number, receipt.block_hash)
            else {
                return Ok(None);
            };
            Ok(Some(degenbot_submission::monitor::ReceiptInclusion::new(
                block_number,
                block_hash,
            )))
        })
    }

    fn canonical_block_hash(
        &self,
        block_number: u64,
    ) -> Pin<
        Box<dyn Future<Output = degenbot_submission::SubmissionResult<Option<B256>>> + Send + '_>,
    > {
        let provider = self.provider.clone();
        Box::pin(async move {
            provider
                .get_block_hash_at(block_number)
                .await
                .map_err(|e| degenbot_submission::SubmissionError::MonitorProbe(e.to_string()))
        })
    }
}

/// Route a batch of profitable candidates through the Rust submit leaf.
///
/// Python builds the `PySubmitCandidate` list from `gas_profitable`
/// (encode/sim/gas stays Python), then hands the batch + the coordination
/// args.
///
/// Args:
///     `candidates`: list of `PySubmitCandidate` (profit-descending is
///         re-asserted by the leaf).
///     `dispatcher`: the `PyDispatcher` holding the coordination state
///         (the Rust leaves lock the SAME `Arc`).
///     `engine`: the `PyArbEngine` whose boot filed this host's settlement
///         lane; the submission stamps through that lane and through no other.
///     `provider`: the `AsyncAlloyProvider` (the typed RPC handle).
///     `signer`: the `PyTxSigner` (per-tx key never crosses to Python).
///     `operator_nonce`: the account's next chain nonce — the seed of the
///         hosted authority's confirmed clock, never a reservation.
///     `current_block`: the by-ref block clock read.
///     `dry_run`: skip live submission (commit pools anyway).
///     `inject_code`: skip live submission (the injected contract doesn't
///         exist on-chain).
///
/// Returns:
///     A list of record dicts — `{"kind": "submitted", "candidate": {...},
///     "tx_hash": "0x...", "nonce": ...}` or `{"kind": "skipped",
///     "candidate": {...}, "reason": "pools_claimed"|"dry_run"|"inject_code"|
///     "broadcast_failed"|"nonce_contended", "detail": "..."?}`.
///
/// A `nonce_contended` record marks a candidate the batch could not get a
/// nonce for (the candidate in hand and the unprocessed tail behind it); it
/// is blocked, not decided.
///
/// # Errors
/// `RuntimeError`: If the engine's host filed no settlement lane this submission
///         may stamp through, or its lane signs for another operator account.
/// `ValueError`: If the dispatch+submit leaf returns a `SubmissionError`
///         (a non-"not-found" RPC error during broadcast/access-list/sign).
#[pyfunction]
#[pyo3(signature = (candidates, dispatcher, engine, provider, signer, operator_nonce, current_block, dry_run, inject_code, broadcast_providers=None))]
#[expect(clippy::too_many_arguments)]
pub fn dispatch_and_submit_py<'py>(
    py: Python<'py>,
    candidates: &Bound<'_, PyList>,
    dispatcher: &PyDispatcher,
    engine: &crate::bot::engine::PyArbEngine,
    provider: &PyAsyncAlloyProvider,
    signer: &PyTxSigner,
    operator_nonce: u64,
    current_block: u64,
    dry_run: bool,
    inject_code: bool,
    broadcast_providers: Option<Vec<PyRef<'py, PyAsyncAlloyProvider>>>,
) -> PyResult<Bound<'py, PyAny>> {
    // ── GIL-held arg extraction ──
    let mut built: Vec<SubmitCandidate> = Vec::with_capacity(candidates.len());
    for item in candidates.iter() {
        let c = item
            .extract::<PyRef<'_, PySubmitCandidate>>()
            .map_err(|_| {
                PyValueError::new_err("candidates must be a list of PySubmitCandidate instances")
            })?;
        built.push(c.inner.clone());
    }
    let dispatcher_arc = dispatcher.inner_arc();
    let provider_arc = provider.provider_arc();
    let signer = signer.signer().clone();
    let probe = Arc::new(PyReceiptProbe::new(&provider_arc));
    // Optional relay fan-out: the SAME signed bytes go to every listed
    // provider; the read provider is broadcast to only when the list is empty.
    let extra_broadcast: Vec<std::sync::Arc<degenbot_rpc::provider::AlloyProvider>> =
        broadcast_providers.map_or_default(|providers| {
            providers
                .into_iter()
                .map(|p| p.provider_arc())
                .collect::<Vec<_>>()
        });

    // The settlement lane is the one this engine's boot filed under its own
    // lane namespace, resolved for the account the signing key proves: a seam
    // with no such lane refuses instead of minting a second reservation table.
    let nonce_lane = engine
        .settlement_lane(signer.address(), operator_nonce, !dry_run)
        .map_err(|refusal| settlement_lane_error(&refusal))?;
    // ── GIL release across the RPC submits ──
    future_into_py(py, async move {
        let outcome: SubmitOutcome = dispatch_and_submit(
            built,
            &dispatcher_arc,
            &provider_arc,
            &signer,
            probe as Arc<dyn ReceiptProbe + Send + Sync>,
            &nonce_lane,
            current_block,
            dry_run,
            inject_code,
            &extra_broadcast,
            // The Python seam submits over the public mempool path until a
            // Py-side bid target is exposed.
            SubmissionTarget::Public,
        )
        .await
        .map_err(|e| pyo3::exceptions::PyValueError::new_err(format!("{e:?}")))?;

        // ── GIL re-acquired result wrap ──
        Python::attach(|py| {
            let list = PyList::empty(py);
            for record in &outcome.records {
                let dict = PyDict::new(py);
                match record {
                    SubmitRecord::Submitted {
                        candidate_id,
                        tx_hash,
                        nonce,
                    } => {
                        dict.set_item("kind", "submitted")?;
                        dict.set_item(
                            "candidate",
                            crate::simulation::identity::candidate_id_to_dict(py, candidate_id)?,
                        )?;
                        dict.set_item("tx_hash", format!("{tx_hash:#x}"))?;
                        dict.set_item("nonce", *nonce)?;
                    }
                    SubmitRecord::Skipped {
                        candidate_id,
                        reason,
                    } => {
                        dict.set_item("kind", "skipped")?;
                        dict.set_item(
                            "candidate",
                            crate::simulation::identity::candidate_id_to_dict(py, candidate_id)?,
                        )?;
                        let (reason_str, detail) = skip_reason_to_py(reason);
                        dict.set_item("reason", reason_str)?;
                        if let Some(d) = detail {
                            dict.set_item("detail", d)?;
                        }
                    }
                }
                list.append(dict)?;
            }
            Ok::<_, PyErr>(list.unbind())
        })
    })
}

/// Route a single-block `eth_feeHistory` RPC + record into the dispatcher.
///
/// Returns `True` if the fee history was fetched + recorded
/// (the dispatcher's `record_priority_fees` ran), `False` on RPC failure
/// (matches the Python `except Web3Exception: pass` no-op).
///
/// Args:
///     `provider`: the `AsyncAlloyProvider`.
///     `dispatcher`: the `PyDispatcher`.
///     `block_count`: blocks to fetch (the Python passed `1`).
///     `last_block`: the highest block in the range (hex-tag in Python).
///     `reward_percentiles`: list of float percentiles (e.g. `[10., 50., 90.]`).
///
/// # Errors
/// `ValueError`: If the `eth_feeHistory` fetch fails or returns no reward rows.
#[pyfunction]
pub fn fetch_fee_history_py<'py>(
    py: Python<'py>,
    provider: &PyAsyncAlloyProvider,
    dispatcher: &PyDispatcher,
    block_count: u64,
    last_block: u64,
    reward_percentiles: Vec<f64>,
) -> PyResult<Bound<'py, PyAny>> {
    let provider_arc = provider.provider_arc();
    let dispatcher_arc = dispatcher.inner_arc();
    let percentiles: Vec<f64> = reward_percentiles;
    future_into_py(py, async move {
        let recorded = fetch_fee_history(
            &provider_arc,
            &dispatcher_arc,
            block_count,
            last_block,
            &percentiles,
        )
        .await;
        require_fee_history_recorded(recorded)?;
        Python::attach(|py| Ok(PyBool::new(py, true).to_owned().unbind()))
    })
}

/// A failed `eth_feeHistory` fetch (or an answer with no reward rows) is a
/// refusal at the seam, never a benign `False` indistinguishable from a
/// healthy no-op.
fn require_fee_history_recorded(recorded: bool) -> PyResult<()> {
    if recorded {
        Ok(())
    } else {
        Err(PyValueError::new_err(
            "eth_feeHistory fetch failed or returned no reward rows; fee history was not recorded",
        ))
    }
}

/// A U256 text at the submission boundary under the boundary's own dispatch: a
/// LOWERCASE `0x` prefix selects hex, otherwise the text is decimal (an
/// uppercase `0X` prefix is refused). Both arms read the text VERBATIM through
/// the family's no-trim body readers, so a padded spelling refuses, and a
/// digit-free body refuses rather than fabricating zero.
fn u256_text(text: &str) -> PyResult<U256> {
    if text.starts_with("0x") {
        degenbot_core::hex_utils::parse_hex_body::<U256>(text)
            .map_err(|e| PyValueError::new_err(format!("Invalid hex U256: {e}")))
    } else {
        degenbot_core::hex_utils::parse_decimal_body::<U256>(text)
            .map_err(|e| PyValueError::new_err(format!("Invalid decimal U256: {e}")))
    }
}

/// Map `U256` from a Python int (decimal or `hex` string).
fn int_to_u256(_py: Python<'_>, obj: &Bound<'_, PyAny>) -> PyResult<U256> {
    // Direct int extraction (the common path — Python passes a plain int).
    if let Ok(n) = obj.extract::<u128>() {
        return Ok(U256::from(n));
    }
    // Large wei values exceed u128 — parse via the int's decimal string repr.
    u256_text(obj.str()?.to_str()?)
}

/// Map `SkipReason` to a Python-friendly `(reason_str, Option<detail>)`.
pub(crate) fn skip_reason_to_py(reason: &SkipReason) -> (&'static str, Option<String>) {
    match reason {
        SkipReason::PoolsClaimed => ("pools_claimed", None),
        SkipReason::DryRun => ("dry_run", None),
        SkipReason::InjectCode => ("inject_code", None),
        SkipReason::BroadcastFailed(detail) => ("broadcast_failed", Some(detail.clone())),
        SkipReason::NonceContended => ("nonce_contended", None),
    }
}

#[cfg(test)]
#[expect(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::simulation::identity::PyCandidateId;

    const TARGET: &str = "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    /// An RPC fee-history failure raises instead of returning the benign
    /// `False` that read as a healthy no-op at the seam.
    #[test]
    fn a_failed_fee_history_fetch_refuses_at_the_seam() {
        assert!(require_fee_history_recorded(true).is_ok());
        let error =
            require_fee_history_recorded(false).expect_err("an unrecorded fee history refuses");
        assert!(
            error.to_string().contains("eth_feeHistory"),
            "the refusal names the fetch: {error}"
        );
    }

    /// The three non-collection spellings a pool-key collection must refuse: a
    /// dict, a string and empty bytes all iterate to nothing, so an arbitrary
    /// iterable read malformed input as a path that blocked no pool — the
    /// mutual-exclusion set a parity read would then compare as empty.
    #[test]
    fn the_path_pool_collection_refuses_non_collection_shapes() {
        Python::attach(|py| {
            let candidate = |path_pools: Option<&Bound<'_, PyAny>>| -> PyResult<PySubmitCandidate> {
                let candidate_id = PyCandidateId::wrap(degenbot_execution::CandidateId::new(
                    1,
                    degenbot_execution::DeploymentId::new(1),
                ));
                let one = 1u64.into_pyobject(py).unwrap().into_any();
                PySubmitCandidate::new(
                    py,
                    &candidate_id,
                    &one,
                    &one,
                    0,
                    0,
                    0,
                    &PyBytes::new(py, &[]),
                    TARGET,
                    None,
                    path_pools.cloned(),
                    None,
                )
            };

            for not_a_collection in [
                PyDict::new(py).into_any(),
                pyo3::types::PyString::new(py, "").into_any(),
                PyBytes::new(py, &[]).into_any(),
            ] {
                let err = candidate(Some(&not_a_collection)).err().expect("refused");
                assert!(
                    err.to_string().contains("set or a list"),
                    "the refusal names the shapes: {err}"
                );
            }

            // The derived shape (a set), a list, and a tuple all state the
            // same pool keys; an explicit empty one states there are none.
            let expected_key = degenbot_batch_executor::assembly::derive_path_pools(&[
                degenbot_execution::HopInfo::V2(degenbot_execution::V2HopInfo {
                    pool_address: "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                        .parse::<alloy::primitives::Address>()
                        .unwrap(),
                    token0_address: alloy::primitives::Address::ZERO,
                    token1_address: alloy::primitives::Address::repeat_byte(1),
                    fee: 30,
                    zfo: true,
                }),
            ]);
            let key = expected_key
                .iter()
                .next()
                .expect("one V2 hop derives one pool key")
                .as_str();
            for spelled in [
                pyo3::types::PySet::new(py, [key]).unwrap().into_any(),
                PyList::new(py, [key]).unwrap().into_any(),
                pyo3::types::PyTuple::new(py, [key]).unwrap().into_any(),
            ] {
                let built = candidate(Some(&spelled)).expect("the pool keys parse");
                assert_eq!(
                    built.inner.path_pools, expected_key,
                    "the container spelling must preserve derive_path_pools's key identity"
                );
            }

            let built = candidate(None).expect("an omitted collection means none");
            assert!(built.inner.path_pools.is_empty());
            let empty = pyo3::types::PySet::empty(py).unwrap().into_any();
            let built = candidate(Some(&empty)).expect("an empty set states none");
            assert!(built.inner.path_pools.is_empty());
        });
    }

    /// The empty-body family at the submission u256 door: "" (the empty string), `"  "`,
    /// `"0x"` and `"0X"` refuse instead of fabricating zero — ruint reads ""
    /// as zero in every radix and `FromStr` delegates.
    #[test]
    fn the_u256_text_door_refuses_empty_bodies_in_every_spelling() {
        for text in ["", "  ", "0x", "0X", "0x  ", " 0X "] {
            assert!(
                u256_text(text).is_err(),
                "{text:?} must refuse an empty body"
            );
        }
        assert_eq!(u256_text("0xff").unwrap(), U256::from(255u64));

        // A LOWERCASE `0x` prefix selects hex, else decimal, over the text
        // VERBATIM: a padded spelling refuses and an uppercase `0X` prefix
        // takes the decimal arm.
        for text in [" 1 ", "1 ", " 0x1 ", "0x1 "] {
            assert!(
                u256_text(text).is_err(),
                "{text:?} must refuse a padded body"
            );
        }
        assert!(
            u256_text("0X1").is_err(),
            "an uppercase prefix was never the hex arm"
        );
        assert_eq!(u256_text("0x10").unwrap(), U256::from(16u64));
        assert_eq!(u256_text("10").unwrap(), U256::from(10u64));
        assert_eq!(u256_text("255").unwrap(), U256::from(255u64));
    }
}
