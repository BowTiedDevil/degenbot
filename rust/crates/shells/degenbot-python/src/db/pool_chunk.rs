//! `PyO3` seam for the Python pool-creation and cursor chunk doors.
//!
//! Each door is ONE forward backfill chunk: it builds the pool-exchange scope,
//! the chunk evidence, and the run request, then hands the whole thing to
//! [`degenbot_db::sync::run_pool_chunk`], which acquires the exchange's fence and
//! run and commits the caller's rows with the exchange cursor in ONE transaction.
//! The rows a `PoolCreated` batch decoded and the range end its request named
//! therefore cannot land separately, and an empty batch still advances through an
//! empty chunk instead of leaving the exchange at an older height.
//!
//! The apply closures use only the core's `upsert_*_on_conn` writers, so no handle
//! is re-locked and no standalone stamp exists to write a cursor outside a chunk.
//! `py.detach()` wraps the whole run (no `GIL` held during the database work).

use std::path::PathBuf;

use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;

use crate::db::db_err_to_py;
use crate::db::discovery::{PyV2PoolRowInput, PyV3PoolRowInput, PyV4PoolRowInput};
use degenbot_db::sync::{
    run_pool_chunk, Mode, PoolChunkError, PoolChunkEvidence, ProjectionId, RunStart,
};
use degenbot_db::{DbError, DegenbotDb};

/// The command family every pool chunk records: one request per chunk, so the
/// registry compares a repeated refusal by its block range alone.
const POOL_CHUNK_FAMILY: &str = "pool-discovery";

/// `degenbot._ffi.db.db_apply_v2_pool_chunk(database_path, chain_id, kind,
/// exchange_id, fee_denominator, first_block, terminal_block, rows) -> None`
///
/// Decode a batch of V2 pool rows into the exchange's next forward chunk: the
/// core get-or-creates the two `erc20_tokens` per row, inserts the polymorphic
/// `pools` row (kind) plus the subclass detail row, and advances
/// `exchanges.last_update_block` to `terminal_block` in the SAME transaction.
///
/// Raises `ValueError` when `kind` is not a known V2 family discriminator, when
/// the address uniqueness constraint refuses a row, when either block height is
/// negative, or when the chunk's run refuses the claim (an unknown cursor origin
/// needs an administrative reset; a range at or below the stored marker is
/// already advanced). A refused chunk rolls back every row and leaves the
/// exchange's cursor where it was.
#[pyfunction]
#[expect(
    clippy::too_many_arguments,
    reason = "the Python surface fixes one argument per request field"
)]
pub(crate) fn db_apply_v2_pool_chunk(
    py: Python<'_>,
    database_path: &str,
    chain_id: i64,
    kind: &str,
    exchange_id: i64,
    fee_denominator: i64,
    first_block: i64,
    terminal_block: i64,
    rows: Vec<Py<PyV2PoolRowInput>>,
) -> PyResult<()> {
    let kind = kind.to_string();
    let rust_rows: Vec<degenbot_db::V2PoolRowInput> =
        rows.into_iter().map(|r| r.borrow(py).to_core()).collect();
    let chunk = Chunk::new(
        database_path,
        chain_id,
        exchange_id,
        first_block,
        terminal_block,
    )?;
    py.detach(move || {
        let db = chunk.open()?;
        done(run_pool_chunk(
            &db,
            &chunk.projection,
            chunk.evidence,
            &chunk.request,
            |transaction| {
                DegenbotDb::upsert_v2_pools_on_conn(
                    transaction,
                    chain_id,
                    &kind,
                    exchange_id,
                    fee_denominator,
                    &rust_rows,
                )
            },
        ))
    })
}

/// `degenbot._ffi.db.db_apply_v3_pool_chunk(database_path, chain_id, kind,
/// exchange_id, fee_denominator, first_block, terminal_block, rows) -> None`
///
/// The V3 sibling of [`db_apply_v2_pool_chunk`]: the subclass detail row carries
/// `tick_spacing` plus the fee columns (`liquidity_update_block` /
/// `liquidity_update_log_index` stay `NULL` until the liquidity updater stamps
/// them), and the exchange cursor advances to `terminal_block` in the same
/// transaction.
#[pyfunction]
#[expect(
    clippy::too_many_arguments,
    reason = "the Python surface fixes one argument per request field"
)]
pub(crate) fn db_apply_v3_pool_chunk(
    py: Python<'_>,
    database_path: &str,
    chain_id: i64,
    kind: &str,
    exchange_id: i64,
    fee_denominator: i64,
    first_block: i64,
    terminal_block: i64,
    rows: Vec<Py<PyV3PoolRowInput>>,
) -> PyResult<()> {
    let kind = kind.to_string();
    let rust_rows: Vec<degenbot_db::V3PoolRowInput> =
        rows.into_iter().map(|r| r.borrow(py).to_core()).collect();
    let chunk = Chunk::new(
        database_path,
        chain_id,
        exchange_id,
        first_block,
        terminal_block,
    )?;
    py.detach(move || {
        let db = chunk.open()?;
        done(run_pool_chunk(
            &db,
            &chunk.projection,
            chunk.evidence,
            &chunk.request,
            |transaction| {
                DegenbotDb::upsert_v3_pools_on_conn(
                    transaction,
                    chain_id,
                    &kind,
                    exchange_id,
                    fee_denominator,
                    &rust_rows,
                )
            },
        ))
    })
}

/// `degenbot._ffi.db.db_apply_v4_pool_chunk(database_path, chain_id, exchange_id,
/// pool_manager_address, fee_denominator, first_block, terminal_block, rows) ->
/// None`
///
/// The V4 sibling: the core resolves the `pool_managers` row from
/// `(chain_id, pool_manager_address)` and inserts the `managed_pools` base plus
/// the `uniswap_v4_pools` detail row per `(pool_hash, hooks, currency0,
/// currency1, fee, tick_spacing)`. The scope is `exchange_id`, stated by the
/// caller — never inferred from the manager address — and the exchange cursor
/// advances to `terminal_block` in the same transaction.
#[pyfunction]
#[expect(
    clippy::too_many_arguments,
    reason = "the Python surface fixes one argument per request field"
)]
pub(crate) fn db_apply_v4_pool_chunk(
    py: Python<'_>,
    database_path: &str,
    chain_id: i64,
    exchange_id: i64,
    pool_manager_address: &str,
    fee_denominator: i64,
    first_block: i64,
    terminal_block: i64,
    rows: Vec<Py<PyV4PoolRowInput>>,
) -> PyResult<()> {
    let manager = pool_manager_address.to_string();
    let rust_rows: Vec<degenbot_db::V4PoolRowInput> =
        rows.into_iter().map(|r| r.borrow(py).to_core()).collect();
    let chunk = Chunk::new(
        database_path,
        chain_id,
        exchange_id,
        first_block,
        terminal_block,
    )?;
    py.detach(move || {
        let db = chunk.open()?;
        done(run_pool_chunk(
            &db,
            &chunk.projection,
            chunk.evidence,
            &chunk.request,
            |transaction| {
                DegenbotDb::upsert_v4_pools_on_conn(
                    transaction,
                    chain_id,
                    &manager,
                    fee_denominator,
                    &rust_rows,
                )
            },
        ))
    })
}

/// `degenbot._ffi.db.db_advance_pool_cursor(database_path, chain_id, exchange_id,
/// first_block, terminal_block) -> None`
///
/// Advance one exchange's cursor to `terminal_block` through an EMPTY chunk: the
/// range the request covered produced no rows, and the exchange still moves to
/// the range end in the transaction an apply would have used. This is the one
/// door a run without pool-creation events has, replacing the standalone stamp
/// that could land without a chunk.
#[pyfunction]
pub(crate) fn db_advance_pool_cursor(
    py: Python<'_>,
    database_path: &str,
    chain_id: i64,
    exchange_id: i64,
    first_block: i64,
    terminal_block: i64,
) -> PyResult<()> {
    let chunk = Chunk::new(
        database_path,
        chain_id,
        exchange_id,
        first_block,
        terminal_block,
    )?;
    py.detach(move || {
        let db = chunk.open()?;
        done(run_pool_chunk(
            &db,
            &chunk.projection,
            chunk.evidence,
            &chunk.request,
            |_transaction| Ok::<(), DbError>(()),
        ))
    })
}

/// One door's prepared inputs: the database file, the pool-exchange scope, the
/// forward evidence, and the run request its terminal outcome is recorded
/// against.
struct Chunk {
    path: PathBuf,
    projection: ProjectionId,
    evidence: PoolChunkEvidence,
    request: RunStart,
}

impl Chunk {
    fn new(
        database_path: &str,
        chain_id: i64,
        exchange_id: i64,
        first_block: i64,
        terminal_block: i64,
    ) -> PyResult<Self> {
        let path = PathBuf::from(database_path);
        let first = height(first_block, "first_block")?;
        let terminal = height(terminal_block, "terminal_block")?;
        let projection = ProjectionId::pool_exchange(&path, chain_id, exchange_id)
            .map_err(|error| PyValueError::new_err(error.to_string()))?;
        Ok(Self {
            evidence: PoolChunkEvidence::new(terminal).starting(projection.clone(), first),
            projection,
            request: RunStart {
                mode: Mode::Backfill,
                target_spec: Some(format!("{first}..{terminal}")),
                family: Some(POOL_CHUNK_FAMILY.to_string()),
                pending_action_resolved: false,
                now_ms: now_ms(),
            },
            path,
        })
    }

    /// The write-capable handle this chunk commits through.
    fn open(&self) -> PyResult<DegenbotDb> {
        let (db, _state) = DegenbotDb::open_for_writes(&self.path).map_err(|e| db_err_to_py(&e))?;
        Ok(db)
    }
}

/// One door's Python result: the committed terminal is the chunk's own business,
/// so the caller only learns that the rows and the cursor landed.
fn done(outcome: Result<impl Sized, PoolChunkError<DbError>>) -> PyResult<()> {
    outcome
        .map(|_completion| ())
        .map_err(|error| PyValueError::new_err(error.to_string()))
}

/// One Python block height as the `u64` a chunk's evidence carries.
fn height(value: i64, field: &str) -> PyResult<u64> {
    u64::try_from(value).map_err(|_| {
        PyValueError::new_err(format!(
            "{field} must be a nonnegative block height, got {value}"
        ))
    })
}

/// The wall clock the run's registry writes are stated against.
fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
        })
}
