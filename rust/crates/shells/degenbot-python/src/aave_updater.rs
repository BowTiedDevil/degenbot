//! `PyO3` seam for the `degenbot-aave` forward backfill driver.
//!
//! Wraps [`degenbot_aave::run_aave_sync`]: opens the write handle, selects the
//! checkpoint cadence, constructs the evidence limits, builds the live
//! provider, and translates the engine's typed errors into the Python exception
//! vocabulary (three-layer architecture, ADR-005). The "Rust is the engine;
//! Python is the cockpit" framing: Python threads the args
//! + a cancel handle; Rust owns the loop, the RPC fetches, the decode, the DB
//! writes, + the per-chunk transaction, and emits its own throttled operator
//! progress lines.
//!
//! # GIL discipline
//!
//! `py.detach(|| run_aave_sync(...))` releases the GIL across the
//! WHOLE run (long RPC polls hold NO GIL); the core
//! never re-acquires it. A Python-side `KeyboardInterrupt` won't
//! pre-empt mid-chunk (the GIL is released); the CLI signal handler calls
//! [`crate::cancel::CancelHandle::cancel`] (the cooperative flag the loop
//! polls between chunks).
//!
//! # Owned-runtime constraint
//!
//! [`degenbot_aave::run_aave_sync`] runs the driver on the
//! process-wide shared runtime (`get_runtime().block_on`). Calling it from
//! within an existing tokio runtime panics ("Cannot start a runtime from within
//! a runtime"). The CLI driver runs the update from a worker thread with NO
//! ambient tokio runtime. See [`crate::pool`] for the same constraint.

use std::num::NonZeroU64;
use std::path::PathBuf;
use std::sync::Arc;

use pyo3::prelude::*;
use pyo3::types::PyDict;

use degenbot_aave::{
    activate_aave_market as core_activate_aave_market,
    deactivate_aave_market as core_deactivate_aave_market, run_aave_sync,
    verify::{
        acquire_position_truth_at, acquire_verification_truth_at, compare_position_truth,
        compare_verification_truth, load_verification_positions, load_verification_truth_rows,
    },
    AaveSyncSpec, CheckpointCadence, ContinuousSyncError, ContinuousSyncReport, NoProgress,
    PollPolicy, ProgressSink, RunError, VerifyPolicy,
};
use degenbot_db::sync::{
    EvidenceLimits, RunStop, StoppingPolicy, DEFAULT_MAX_EVIDENCE_BYTES,
    DEFAULT_MAX_UNFINALIZED_BLOCKS,
};
use degenbot_db::AaveUpdaterDb;
use degenbot_rpc::observation::AlloyObservationProvider;

use crate::cancel::CancelHandle;

/// Build the backfill run's return `dict` (matches the pool seam's
/// `update_report_to_dict` idiom).
///
/// Shape: `{"chain_id": int, "market_id": int, "from_block": int | None,
/// "to_block": int | None, "chunks_committed": int, "total_events_applied":
/// int, "checkpoints": list}`.
fn aave_report_to_dict(py: Python<'_>, r: &ContinuousSyncReport) -> PyResult<Py<PyDict>> {
    let dict = PyDict::new(py);
    dict.set_item("chain_id", r.chain_id)?;
    dict.set_item("market_id", r.market_id)?;
    dict.set_item("from_block", r.from_block)?;
    dict.set_item("to_block", r.to_block)?;
    dict.set_item("chunks_committed", r.chunks_committed)?;
    dict.set_item("total_events_applied", r.total_events_applied)?;
    dict.set_item("checkpoints", r.checkpoints.clone())?;
    Ok(dict.unbind())
}

/// `degenbot._ffi.aave.run_aave_update(database_path, chain_id, market_id, to_block,
/// chunk_size, rpc_url, cancel_handle, verify_chunk,
/// max_chunks) -> dict`
///
/// Drive the Rust-owned Aave V3 updater for `market_id`, advancing
/// `aave_v3_markets.last_update_block` to `to_block` (or to the observed
/// finalized watermark if `to_block is None`). See
/// [`degenbot_aave::run_aave_sync`] for the chunk-atomicity
/// invariant (`docs/architecture/chunk-atomicity.md`; one `Transaction` per
/// chunk; failure mid-chunk → rollback → `last_update_block` unchanged →
/// restart re-processes clean).
///
/// The GIL is released across the WHOLE run (`py.detach`) and the core
/// emits its own throttled operator progress lines — no per-chunk
/// GIL re-acquisition. A Python-side `KeyboardInterrupt` won't pre-empt
/// mid-chunk; the SIGINT handler calls `cancel_handle.cancel()` (the
/// cooperative flag the loop polls between chunks — the interrupt contract
/// (`docs/architecture/chunk-atomicity.md`):
/// SIGINT between chunks → honored immediately; SIGINT mid-chunk → the chunk
/// completes atomically first).
///
/// # Args
///
/// - `database_path` — the writeable `DegenbotDb` path.
/// - `chain_id` — the chain.
/// - `market_id` — the `aave_v3_markets.id` to advance.
/// - `to_block` — `int` to advance to a specific block; `None` for the
///   observed finalized watermark.
/// - `chunk_size` — blocks per chunk.
/// - `max_block_range` — the widest block range a single `eth_getLogs`
///   request may span (independent of `chunk_size`); the Python updater's
///   per-request clamp.
/// - `rpc_url` — the HTTP RPC endpoint.
/// - `cancel_handle` — a [`CancelHandle`] (shared updater seam);
///   a `signal.SIGINT` handler calls `.cancel()`.
/// - `verify_chunk` — if `True`, run pre-commit verification on each chunk:
///   the chunk's chain truth is acquired during resolution, outside the
///   database write transaction, and the transaction only compares that truth
///   against the rows it is about to commit, BEFORE `tx.commit()`. A divergence
///   drops the tx (rollback) so `last_update_block` does NOT advance + the next
///   run re-processes the same chunk. If `False`, verification is skipped
///   (chunks commit without checking).
/// - `max_chunks` — `None` to advance to `to_block`/the default target;
///   `Some(n)` to stop after committing `n` chunks (one-chunk mode).
///   `last_update_block` is advanced to the last committed chunk's end, so the
///   next run resumes from there.
///
/// # Returns
///
/// A `dict` `{chain_id, market_id, from_block, to_block, chunks_committed,
/// total_events_applied, checkpoints}`; `from_block`/`to_block` may be
/// `None`.
///
/// # Raises
///
/// `ValueError` on a DB / RPC / config-dispatch / parse failure (the in-flight
/// chunk is rolled back before returning; committed chunks stay durable), and on
/// a market another writer holds the projection fence for — the CLI, another
/// Python writer, or a Rust consumer mid-run on the same (database, market). The
/// refusal names the fence path.
/// `RuntimeError` if cancelled.
/// `AssertionError` if `verify_chunk=True` and pre-commit verification found
/// divergences (the in-flight chunk is rolled back — the chunk's data is NOT
/// committed; `last_update_block` did NOT advance).
///
/// # Runtime nesting
///
/// Must NOT be called from within an existing `tokio` runtime (the core owns
/// its runtime; nesting panics). See the module docs.
#[pyfunction]
#[pyo3(signature = (
    database_path,
    chain_id,
    market_id,
    to_block,
    chunk_size,
    rpc_url,
    cancel_handle,
    verify_chunk=false,
    max_chunks=None,
    *,
    verify_all_interval=None,
    verify_all_at_completion=false,
    max_block_range=10000,
))]
#[expect(clippy::too_many_arguments)]
#[expect(clippy::result_large_err)]
fn run_aave_update(
    py: Python<'_>,
    database_path: &str,
    chain_id: i64,
    market_id: i64,
    to_block: Option<u64>,
    chunk_size: u64,
    rpc_url: &str,
    cancel_handle: &CancelHandle,
    verify_chunk: bool,
    max_chunks: Option<usize>,
    verify_all_interval: Option<u64>,
    verify_all_at_completion: bool,
    max_block_range: u64,
) -> PyResult<Py<PyDict>> {
    let verify_all_interval = verify_all_interval.map(nonzero_interval).transpose()?;
    let path = PathBuf::from(database_path);
    let cancel = cancel_handle.flag.clone();
    // The core emits its own throttled operator progress lines; the
    // seam keeps a silent sink for the core's programmatic `ProgressSink`
    // parameter.
    let progress: Arc<dyn ProgressSink> = Arc::new(NoProgress);

    // GIL released across the WHOLE run — including the live transport's
    // build, which runs on the runtime the seam edge owns. The core only
    // injects the built provider, and the seam never re-enters Python.
    let report = py
        .detach(move || {
            // The thin live-provider wrapper (ADR-068 D5): the shell builds
            // the live transport from `rpc_url` and the core only injects the
            // erased provider. The driver takes the market's projection fence
            // itself, so no market writer is acquired here — that advisory path
            // IS the fence, and a nested acquisition would refuse itself.
            let provider = crate::provider_seam::drive(crate::provider_seam::live_provider(
                rpc_url,
                crate::provider_seam::UPDATER_MAX_RETRIES,
            ))
            .map_err(RunError::from)?;
            let (db, _state) = AaveUpdaterDb::open(&path)?;
            let cadence = CheckpointCadence::every(DEFAULT_CHECKPOINT_CADENCE)?;
            let limits =
                EvidenceLimits::new(DEFAULT_MAX_UNFINALIZED_BLOCKS, DEFAULT_MAX_EVIDENCE_BYTES)
                    .map_err(|refusal| {
                        RunError::Db(degenbot_db::DbError::Decode(refusal.to_string()))
                    })?;
            let report = run_aave_sync(
                &db,
                AaveSyncSpec {
                    chain_id,
                    market_id,
                    stopping: to_block
                        .map_or_else(StoppingPolicy::update_now, StoppingPolicy::update_at),
                    observe: Arc::new(AlloyObservationProvider::new(provider.clone())),
                    provider,
                    cancel: Arc::clone(&cancel),
                    poll: PollPolicy::production(),
                    chunk_size,
                    max_block_range,
                    max_chunks,
                    cadence,
                    limits,
                    verify: VerifyPolicy {
                        verify_chunk,
                        verify_all_interval,
                        verify_all_at_completion,
                    },
                    progress,
                    now_ms: acquisition_ms()?,
                },
            )
            .map_err(sync_err_to_run)?;
            if RunStop::of(report.outcome).is_cancelled() {
                return Err(RunError::Cancelled);
            }
            Ok(report)
        })
        .map_err(run_err_to_py)?;

    aave_report_to_dict(py, &report)
}

/// The block cadence this seam passes when the caller configures none
/// (`degenbot-cli-core`'s console default is a separate constant).
const DEFAULT_CHECKPOINT_CADENCE: u64 = 32;

/// The run refusal as the seam's own error vocabulary: a run-unit refusal keeps
/// the engine's typed `RunError` (so the seam's exception taxonomy is unchanged),
/// and every startup/observation/structural refusal becomes a diagnosed
/// database decode failure carrying the refusal's own text.
fn sync_err_to_run(error: ContinuousSyncError) -> RunError {
    match error {
        ContinuousSyncError::Run { error, .. } => error,
        other => RunError::Db(degenbot_db::DbError::Decode(other.to_string())),
    }
}

/// The `verify_all_interval` kwarg as the non-zero block count the run's policy
/// states.
///
/// # Errors
///
/// A `PyValueError` naming the kwarg: zero would disable the market-wide gate
/// for a whole run while reading like a cadence.
fn nonzero_interval(blocks: u64) -> PyResult<NonZeroU64> {
    NonZeroU64::new(blocks).ok_or_else(|| {
        pyo3::exceptions::PyValueError::new_err("verify_all_interval must be at least one block")
    })
}

/// The run's acquisition time, in Unix milliseconds — the wall clock every
/// later registry write is stated against. A clock failure or an epoch past
/// `i64` refuses the run instead of stamping a fabricated far-future instant.
#[expect(clippy::result_large_err)]
fn acquisition_ms() -> Result<i64, RunError> {
    let unix_ms = degenbot_core::time::try_unix_ms()
        .map_err(|err| RunError::Runtime(std::io::Error::other(err)))?;
    unix_ms_to_i64(unix_ms)
}

/// Convert epoch milliseconds into the run record's signed column domain.
#[expect(clippy::result_large_err)]
fn unix_ms_to_i64(unix_ms: u64) -> Result<i64, RunError> {
    i64::try_from(unix_ms).map_err(|_| {
        RunError::Runtime(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("the wall clock {unix_ms} ms does not fit a signed 64-bit millisecond"),
        ))
    })
}

/// Parse the `touched_users` kwarg into addresses, refusing a malformed entry
/// instead of dropping it (a dropped entry silently verifies nobody, or widens
/// an empty filter to the whole market).
fn parse_touched_users(
    touched_users: Option<Vec<String>>,
) -> PyResult<Option<Vec<alloy::primitives::Address>>> {
    match touched_users {
        None => Ok(None),
        Some(addrs) => addrs
            .iter()
            .map(|s| {
                s.parse::<alloy::primitives::Address>().map_err(|error| {
                    pyo3::exceptions::PyValueError::new_err(format!(
                        "touched_users entry {s:?} is not an address: {error}"
                    ))
                })
            })
            .collect::<Result<Vec<_>, _>>()
            .map(Some),
    }
}

/// Map a [`RunError`] to a Python exception. Mirrors the pool seam's
/// `run_err_to_py`: `RunError::Cancelled` → `RuntimeError` (so the driver
/// distinguishes a cooperative cancel from a failure);
/// `RunError::Verification` → `AssertionError` (the `RunError` `Display`
/// names every divergence — the in-flight chunk was rolled back,
/// `last_update_block` did NOT advance); everything else → `ValueError`.
fn run_err_to_py(err: RunError) -> PyErr {
    use pyo3::exceptions::{PyAssertionError, PyRuntimeError, PyValueError};
    match err {
        RunError::Cancelled => PyRuntimeError::new_err("run_aave_update cancelled by cancel flag"),
        error @ RunError::Verification { .. } => PyAssertionError::new_err(error.to_string()),
        other => PyValueError::new_err(other.to_string()),
    }
}

/// `degenbot._ffi.aave.verify_touched_positions_on_chain(database_path, rpc_url,
/// market_id, chain_id, block_number, touched_users=None) -> list[dict]`
///
/// Rust port of Python's
/// `verification.py::verify_scaled_token_positions` (collateral + debt
/// dimensions only).
///
/// Loads `aave_v3_collateral_positions` + `aave_v3_debt_positions` from
/// `database_path` (filtered by `touched_users` when given) joined to the
/// user address + the aToken/vToken erc20 token address, then for each
/// position (skipping `DEAD_ADDRESS` / `ZERO_ADDRESS` users, mirroring the
/// Python) RPC `scaledBalanceOf(user)` + `getPreviousIndex(user)` on the
/// aToken / vToken at `block_number` + asserts equality with the DB `balance`
/// + `last_index`.
///
/// Returns a list of divergence dicts (empty when every position verifies).
/// Each dict has:
/// `kind`, `position_id`, `user_address`, `token_address`, `block_number`,
/// `field`, `expected`, `actual` — the same shape the drive harness's
/// compare divergences emit, so it's bisect-able.
///
/// Per-position `eth_call`s — acceptable for the touched-users-per-chunk case
/// (small set).
///
/// The GIL is released across the whole call (`py.detach`); the orchestrator
/// drives its RPC fetches/verifies on the process-wide shared runtime
/// (`degenbot_core::runtime::get_runtime()`) + owns the
/// `AlloyProvider` internally. Zero SQL writes.
///
/// # Args
///
/// - `database_path` — the `DegenbotDb` path (opened read-only).
/// - `rpc_url` — the HTTP RPC endpoint.
/// - `market_id` — the `aave_v3_markets.id` to verify.
/// - `chain_id` — the chain the block header must agree with.
/// - `block_number` — the block to verify against (`chunk_end` in the
///   per-chunk gate).
/// - `touched_users` — `None` (default) verifies ALL positions;
///   `["0x...", ...]` verifies only those users (per-chunk verification is
///   Rust-owned and passes `resolution.touched_user_addresses`).
#[pyfunction]
#[pyo3(signature = (database_path, rpc_url, market_id, chain_id, block_number, touched_users=None))]
#[expect(clippy::result_large_err)]
fn verify_touched_positions_on_chain(
    py: Python<'_>,
    database_path: &str,
    rpc_url: &str,
    market_id: i64,
    chain_id: i64,
    block_number: u64,
    touched_users: Option<Vec<String>>,
) -> PyResult<Vec<Py<PyDict>>> {
    let path = PathBuf::from(database_path);
    let touched = parse_touched_users(touched_users)?;

    let divergences = py
        .detach(move || {
            // The verify seams' runtime policy, spelled once in the seam
            // module: resolve the ambient runtime BEFORE any DB work, and
            // refuse a missing one with a typed error instead of building +
            // dropping a per-call multi-thread runtime (its default worker
            // count is the raw core count — the dead tokio-rt-worker churn
            // source in the live process).
            crate::provider_seam::require_ambient_runtime()?;

            // The relational load is one read transaction on the diagnostic
            // handle: it takes no chain read, and the door releases that
            // transaction before the provider is built, so no snapshot is
            // pinned across the header, batch, or code reads.
            let chain = u64::try_from(chain_id).map_err(|_| {
                RunError::Db(degenbot_db::DbError::Decode(format!(
                    "chain id {chain_id} is not a chain identifier"
                )))
            })?;
            let (db, _state) = AaveUpdaterDb::open_read_only(&path)?;
            let positions = db.verification(|tx| {
                load_verification_positions(tx, market_id, touched.as_deref())
            })?;
            let provider = crate::provider_seam::drive(crate::provider_seam::live_provider(
                rpc_url,
                crate::provider_seam::UPDATER_MAX_RETRIES,
            ))
            .map_err(RunError::from)?;
            let truth = crate::provider_seam::drive(acquire_position_truth_at(
                &provider,
                chain,
                block_number,
                &positions,
            ))?;
            Ok(compare_position_truth(&positions, &truth, block_number))
        })
        .map_err(run_err_to_py)?;

    let mut out: Vec<Py<PyDict>> = Vec::with_capacity(divergences.len());
    for d in divergences {
        let dict = PyDict::new(py);
        dict.set_item(
            "kind",
            match d.kind {
                degenbot_aave::verify::PositionKind::Collateral => "collateral",
                degenbot_aave::verify::PositionKind::Debt => "debt",
            },
        )?;
        dict.set_item("position_id", d.position_id)?;
        dict.set_item("user_address", format!("{:?}", d.user_address))?;
        dict.set_item("token_address", format!("{:?}", d.token_address))?;
        dict.set_item("block_number", d.block_number)?;
        dict.set_item(
            "field",
            match d.field {
                degenbot_aave::verify::DivergenceField::Balance => "balance",
                degenbot_aave::verify::DivergenceField::LastIndex => "last_index",
            },
        )?;
        dict.set_item("expected", format!("{}", d.expected))?;
        dict.set_item("actual", format!("{}", d.actual))?;
        out.push(dict.unbind());
    }
    Ok(out)
}

/// `degenbot._ffi.aave.verify_all_positions_on_chain(database_path, rpc_url,
/// market_id, chain_id, block_number, touched_users=None) -> list[dict]`
///
/// Full on-chain-truth verification — the Rust port of Python's
/// `verify_all_positions` (verification.py) + `verify_stk_aave_balances` +
/// `verify_gho_discount_amounts` (`db_verification.py`). Runs all 4 checks:
/// 1. Collateral scaled-token balance + `last_index`.
/// 2. Debt scaled-token balance + `last_index`.
/// 3. stkAAVE balance (`balanceOf` on the discount token).
/// 4. GHO discount percent (`getDiscountPercent` on the GHO vToken,
///    with the revision-based skip guard).
///
/// Returns a list of divergence dicts (empty when every check passes). Each
/// dict has a
/// `check` field (`"scaled_token"`, `"stk_aave_balance"`, or
/// `"gho_discount"`) plus the relevant fields for that check type.
///
/// The GIL is released across the whole call. Zero SQL writes —
/// [`cleanup_zero_balance_positions`] is the separate write companion.
///
/// # Args
///
/// - `database_path` — the `DegenbotDb` path (opened read-only).
/// - `rpc_url` — the HTTP RPC endpoint.
/// - `market_id` — the `aave_v3_markets.id` to verify.
/// - `chain_id` — the chain ID (needed to resolve the GHO asset row).
/// - `block_number` — the block to verify against.
/// - `touched_users` — `None` (default) verifies ALL positions/users;
///   `Some(["0x...", ...])` verifies only those users.
#[pyfunction]
#[pyo3(signature = (database_path, rpc_url, market_id, chain_id, block_number, touched_users=None))]
#[expect(clippy::result_large_err, clippy::too_many_lines)]
fn verify_all_positions_on_chain(
    py: Python<'_>,
    database_path: &str,
    rpc_url: &str,
    market_id: i64,
    chain_id: i64,
    block_number: u64,
    touched_users: Option<Vec<String>>,
) -> PyResult<Vec<Py<PyDict>>> {
    let path = PathBuf::from(database_path);
    let touched = parse_touched_users(touched_users)?;

    let divergences = py
        .detach(move || {
            // same ambient-runtime policy as the touched-positions
            // sibling — typed error when no ambient runtime exists; never a
            // per-call multi-thread build.
            crate::provider_seam::require_ambient_runtime()?;

            // One read transaction for the full verification's read side
            // (positions, stkAAVE balance rows, GHO discount rows), released
            // before the acquisition, so the chain reads run with no connection
            // and no snapshot held.
            let chain = u64::try_from(chain_id).map_err(|_| {
                RunError::Db(degenbot_db::DbError::Decode(format!(
                    "chain id {chain_id} is not a chain identifier"
                )))
            })?;
            let (db, _state) = AaveUpdaterDb::open_read_only(&path)?;
            let rows = db.verification(|tx| {
                load_verification_truth_rows(tx, market_id, chain_id, touched.as_deref())
            })?;
            let provider = crate::provider_seam::drive(crate::provider_seam::live_provider(
                rpc_url,
                crate::provider_seam::UPDATER_MAX_RETRIES,
            ))
            .map_err(RunError::from)?;
            let truth = crate::provider_seam::drive(acquire_verification_truth_at(
                &provider,
                chain,
                block_number,
                &rows,
            ))?;
            Ok(compare_verification_truth(&rows, &truth, block_number))
        })
        .map_err(run_err_to_py)?;

    let mut out: Vec<Py<PyDict>> = Vec::with_capacity(divergences.len());
    for d in divergences {
        let dict = PyDict::new(py);
        match d {
            degenbot_aave::verify::VerificationDivergence::ScaledToken(p) => {
                dict.set_item("check", "scaled_token")?;
                dict.set_item(
                    "kind",
                    match p.kind {
                        degenbot_aave::verify::PositionKind::Collateral => "collateral",
                        degenbot_aave::verify::PositionKind::Debt => "debt",
                    },
                )?;
                dict.set_item("position_id", p.position_id)?;
                dict.set_item("user_address", format!("{:?}", p.user_address))?;
                dict.set_item("token_address", format!("{:?}", p.token_address))?;
                dict.set_item("block_number", p.block_number)?;
                dict.set_item(
                    "field",
                    match p.field {
                        degenbot_aave::verify::DivergenceField::Balance => "balance",
                        degenbot_aave::verify::DivergenceField::LastIndex => "last_index",
                    },
                )?;
                dict.set_item("expected", format!("{}", p.expected))?;
                dict.set_item("actual", format!("{}", p.actual))?;
            }
            degenbot_aave::verify::VerificationDivergence::StkAaveBalance {
                user_id,
                user_address,
                token_address,
                block_number,
                expected,
                actual,
            } => {
                dict.set_item("check", "stk_aave_balance")?;
                dict.set_item("user_id", user_id)?;
                dict.set_item("user_address", format!("{user_address:?}"))?;
                dict.set_item("token_address", format!("{token_address:?}"))?;
                dict.set_item("block_number", block_number)?;
                dict.set_item("expected", format!("{expected}"))?;
                dict.set_item("actual", format!("{actual}"))?;
            }
            degenbot_aave::verify::VerificationDivergence::GhoDiscount {
                user_id,
                user_address,
                token_address,
                block_number,
                expected,
                actual,
            } => {
                dict.set_item("check", "gho_discount")?;
                dict.set_item("user_id", user_id)?;
                dict.set_item("user_address", format!("{user_address:?}"))?;
                dict.set_item("token_address", format!("{token_address:?}"))?;
                dict.set_item("block_number", block_number)?;
                dict.set_item("expected", expected)?;
                dict.set_item("actual", actual)?;
            }
            degenbot_aave::verify::VerificationDivergence::StkAaveTruthMissing {
                user_id,
                user_address,
                token_address,
                block_number,
                expected,
            } => {
                dict.set_item("check", "stk_aave_truth_missing")?;
                dict.set_item("user_id", user_id)?;
                dict.set_item("user_address", format!("{user_address:?}"))?;
                dict.set_item("token_address", format!("{token_address:?}"))?;
                dict.set_item("block_number", block_number)?;
                dict.set_item("expected", format!("{expected}"))?;
            }
            degenbot_aave::verify::VerificationDivergence::GhoDiscountTruthMissing {
                user_id,
                user_address,
                token_address,
                block_number,
                expected,
            } => {
                dict.set_item("check", "gho_discount_truth_missing")?;
                dict.set_item("user_id", user_id)?;
                dict.set_item("user_address", format!("{user_address:?}"))?;
                dict.set_item("token_address", format!("{token_address:?}"))?;
                dict.set_item("block_number", block_number)?;
                dict.set_item("expected", expected)?;
            }
        }
        out.push(dict.unbind());
    }
    Ok(out)
}

/// `degenbot._ffi.aave.cleanup_zero_balance_positions(database_path, market_id)`
///
/// Delete every zero-balance collateral + debt row for `market_id`.
/// Opens the DB for writes, deletes, + commits. The GIL is released across
/// the call.
#[pyfunction]
#[expect(clippy::result_large_err)]
fn cleanup_zero_balance_positions(
    py: Python<'_>,
    database_path: &str,
    market_id: i64,
) -> PyResult<()> {
    let path = PathBuf::from(database_path);
    py.detach(move || -> Result<(), RunError> {
        let (db, _state) = AaveUpdaterDb::open(&path)?;
        db.cleanup_zero_balance_positions(market_id)?;
        Ok(())
    })
    .map_err(run_err_to_py)
}

/// `degenbot._ffi.aave.activate_aave_market(database_path, chain_id,
/// pool_address_provider, gho_token_address, rpc_url) -> dict`
///
/// Seed (or re-activate) an Aave V3 market — the ONE-TIME setup the chunk
/// loop's `run_aave_update` bootstraps from. Activates the market,
/// inserts the `POOL_ADDRESS_PROVIDER` contract row, + seeds the GHO
/// `erc20_tokens` + `aave_gho_tokens` rows, all in ONE transaction.
///
/// The GIL is released across the WHOLE call (`py.detach`) — the shell
/// builds the live provider from `rpc_url` on the shared runtime, then the
/// core does the RPC fetches (`getMarketId()` + GHO metadata) + the DB writes
/// internally.
///
/// # Returns
///
/// A `dict` `{market_id, market_name, created}` — `market_id` is the
/// `aave_v3_markets.id` to pass to `run_aave_update`; `created` is `True` if
/// the market was newly created, `False` if it pre-existed (re-activation).
///
/// # Raises
///
/// `ValueError` on a DB / RPC / address-parse failure.
#[pyfunction]
#[expect(clippy::result_large_err)]
fn activate_aave_market(
    py: Python<'_>,
    database_path: &str,
    chain_id: i64,
    pool_address_provider: &str,
    gho_token_address: &str,
    rpc_url: &str,
) -> PyResult<Py<PyDict>> {
    let path = PathBuf::from(database_path);
    let result = py
        .detach(move || {
            // The thin live-provider wrapper (ADR-068 D5): the shell builds
            // the live transport from `rpc_url` and the core only injects it.
            let provider = crate::provider_seam::drive(crate::provider_seam::live_provider(
                rpc_url,
                crate::provider_seam::UPDATER_MAX_RETRIES,
            ))
            .map_err(RunError::from)?;
            core_activate_aave_market(
                &path,
                chain_id,
                pool_address_provider,
                gho_token_address,
                &provider,
            )
        })
        .map_err(run_err_to_py)?;

    let dict = PyDict::new(py);
    dict.set_item("market_id", result.market_id)?;
    dict.set_item("market_name", result.market_name)?;
    dict.set_item("created", result.created)?;
    Ok(dict.unbind())
}

/// `degenbot._ffi.aave.deactivate_aave_market(database_path, market_id) -> None`
///
/// Set `active = False` for `market_id`. The GIL is released across the
/// call.
///
/// # Raises
///
/// `ValueError` if `market_id` doesn't exist or on a DB failure.
#[pyfunction]
#[expect(clippy::result_large_err)]
fn deactivate_aave_market(py: Python<'_>, database_path: &str, market_id: i64) -> PyResult<()> {
    let path = PathBuf::from(database_path);
    py.detach(move || core_deactivate_aave_market(&path, market_id))
        .map_err(run_err_to_py)?;
    Ok(())
}

/// The `degenbot._ffi.aave` Python submodule (declarative `#[pymodule]`;
/// the Python-facing name is `aave`, not `aave_updater`), carrying the Aave
/// chunk-loop + verify/maintenance pyfunctions. The parent module registers
/// the submodule itself and its `sys.modules` entry. `CancelHandle` is
/// registered separately by `crate::cancel::cancel` (shared).
#[pymodule(submodule)]
#[pyo3(module = "degenbot._ffi")]
pub mod aave {
    #[pymodule_export]
    use super::{
        activate_aave_market, cleanup_zero_balance_positions, deactivate_aave_market,
        run_aave_update, verify_all_positions_on_chain, verify_touched_positions_on_chain,
    };
}

#[cfg(test)]
#[expect(
    clippy::expect_used,
    reason = "a fixture that misses its expected refusal must fail loudly"
)]
mod interval_tests {
    use super::{nonzero_interval, parse_touched_users, unix_ms_to_i64, NonZeroU64};

    /// A malformed user address refuses the verification call instead of
    /// being dropped (which would verify nobody, or widen to the whole market).
    #[test]
    fn a_malformed_touched_user_refuses_the_seam() {
        let error = parse_touched_users(Some(vec!["not-an-address".to_string()]))
            .expect_err("a malformed address refuses");
        assert!(error.to_string().contains("touched_users"), "{error}");
        assert_eq!(
            parse_touched_users(None).expect("absent filter is valid"),
            None
        );
    }

    /// A wall-clock epoch past i64 refuses instead of pinning `i64::MAX`.
    #[test]
    fn an_out_of_range_epoch_refuses_instead_of_saturating() {
        let error = unix_ms_to_i64(u64::MAX).expect_err("u64::MAX does not fit i64");
        assert!(error.to_string().contains("wall clock"), "{error}");
    }

    /// Zero is not a cadence: it would silently disable the market-wide gate for
    /// the whole run, so the seam refuses it instead of passing it through.
    #[test]
    fn a_zero_verify_all_interval_is_refused_at_the_seam() {
        let error = nonzero_interval(0).expect_err("zero is not a block count");
        assert!(
            error.to_string().contains("verify_all_interval"),
            "the refusal names the kwarg: {error}"
        );
        assert_eq!(
            nonzero_interval(5).expect("five blocks is a block count"),
            NonZeroU64::new(5).expect("five is nonzero")
        );
    }
}

#[cfg(all(test, feature = "auto-initialize"))]
#[expect(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// With NO ambient tokio runtime, the aave verify seams must refuse with
    /// the typed runtime-policy refusal instead of building + dropping a
    /// per-call multi-thread runtime. The assertion is on the typed seam error
    /// (the `RunError::Runtime` -> `ValueError` class and the policy prefix),
    /// not on downstream wording.
    #[test]
    fn verify_touched_no_ambient_runtime_errors_instead_of_spawning() {
        assert!(
            tokio::runtime::Handle::try_current().is_err(),
            "test thread must have no ambient tokio runtime"
        );
        Python::attach(|py| {
            let err = verify_touched_positions_on_chain(
                py,
                ":memory:",
                "http://127.0.0.1:1",
                1,
                1,
                1,
                None,
            )
            .unwrap_err();
            assert!(err.is_instance_of::<pyo3::exceptions::PyValueError>(py));
            let msg = err.to_string();
            assert!(
                msg.starts_with("ValueError: runtime error: no ambient tokio runtime"),
                "expected the typed runtime refusal, got: {msg}"
            );
        });
    }

    /// Full-verify sibling of the touched-positions no-ambient pin.
    #[test]
    fn verify_all_no_ambient_runtime_errors_instead_of_spawning() {
        assert!(
            tokio::runtime::Handle::try_current().is_err(),
            "test thread must have no ambient tokio runtime"
        );
        Python::attach(|py| {
            let err =
                verify_all_positions_on_chain(py, ":memory:", "http://127.0.0.1:1", 1, 1, 1, None)
                    .unwrap_err();
            assert!(err.is_instance_of::<pyo3::exceptions::PyValueError>(py));
            let msg = err.to_string();
            assert!(
                msg.starts_with("ValueError: runtime error: no ambient tokio runtime"),
                "expected the typed runtime refusal, got: {msg}"
            );
        });
    }

    /// `aave_report_to_dict` produces the report dict the `.pyi` contract
    /// promises, including the `checkpoints` list and nullable block bounds.
    #[test]
    fn aave_report_dict_shape() {
        Python::attach(|py| {
            let r = ContinuousSyncReport {
                chain_id: 1,
                market_id: 42,
                from_block: Some(10),
                to_block: Some(99),
                chunks_committed: 3,
                total_events_applied: 17,
                checkpoints: Vec::new(),
                outcome: degenbot_db::sync::StopReason::TargetComplete,
            };
            let d = aave_report_to_dict(py, &r).unwrap();
            let bound = d.bind(py);
            for k in [
                "chain_id",
                "market_id",
                "from_block",
                "to_block",
                "chunks_committed",
                "total_events_applied",
                "checkpoints",
            ] {
                assert!(bound.contains(k).unwrap(), "missing key {k}");
            }
            assert_eq!(bound.len(), 7, "exactly the seven documented keys");
            assert_eq!(
                bound
                    .get_item("market_id")
                    .unwrap()
                    .unwrap()
                    .extract::<i64>()
                    .unwrap(),
                42
            );
            assert_eq!(
                bound
                    .get_item("total_events_applied")
                    .unwrap()
                    .unwrap()
                    .extract::<usize>()
                    .unwrap(),
                17
            );
            assert_eq!(
                bound
                    .get_item("from_block")
                    .unwrap()
                    .unwrap()
                    .extract::<Option<u64>>()
                    .unwrap(),
                Some(10)
            );
            assert_eq!(
                bound
                    .get_item("to_block")
                    .unwrap()
                    .unwrap()
                    .extract::<Option<u64>>()
                    .unwrap(),
                Some(99)
            );
            let checkpoints: Vec<u64> = bound
                .get_item("checkpoints")
                .unwrap()
                .unwrap()
                .extract()
                .unwrap();
            assert_eq!(checkpoints, [] as [u64; 0]);

            let open = ContinuousSyncReport {
                from_block: None,
                to_block: None,
                ..r
            };
            let open_dict = aave_report_to_dict(py, &open).unwrap();
            let open_bound = open_dict.bind(py);
            assert!(open_bound
                .get_item("from_block")
                .unwrap()
                .unwrap()
                .is_none());
            assert!(open_bound.get_item("to_block").unwrap().unwrap().is_none());
        });
    }
}
