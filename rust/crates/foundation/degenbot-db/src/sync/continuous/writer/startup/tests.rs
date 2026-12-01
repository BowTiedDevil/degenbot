//! Acceptance for startup classification, journal-free catch-up, and the atomic
//! baseline conversion.
//!
//! Every case seeds a real `SQLite` schema and drives the production doors: one
//! market row with an origin, the continuous evidence behind a branch, the
//! caller-acquired startup observation, and the registry record the run writes.
//! A refusal is judged by its terminal reason, disposition, and released fence; a
//! baseline is judged by the rows it commits, the rows a fault rolls back, and the
//! writer it hands back when it refuses.

#![expect(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use alloy::primitives::{B256, U256};
use degenbot_core::canonical_head::ChainAnchor;
use rusqlite::{params, Connection};
use tempfile::TempDir;

use crate::aave_updater::AaveUpdaterDb;
use crate::read_session::Observation;
use crate::sync::backfill::ChunkEvidence;
use crate::sync::continuous::checkpoint::MarketCheckpointSnapshot;
use crate::sync::continuous::{
    BaselineError, BranchCursor, CanonicalRound, CatchUpWriter, ContinuousChunkEvidence,
    ContinuousWriter, ObservationRound, ResumeVerdict, StartingWriter, StartupObservation,
    StartupOutcome,
};
use crate::sync::registry::{RunOutcome, RunRecord, RunRegistry, RunStart};
use crate::sync::{
    ContinuousEligibility, CursorOrigin, Lifecycle, Mode, ProjectionId, ProjectionWriterGuard,
    StopOutcome, StopReason, TerminalDisposition, WriterError,
};

const CHAIN: u64 = 1;
const MARKET: i64 = 1;
const NOW_MS: i64 = 1_000;
const OBSERVED_MS: i64 = 990;

fn hash_at(number: u64) -> B256 {
    B256::from(U256::from(number).to_be_bytes::<32>())
}

fn rendered(value: B256) -> String {
    alloy::hex::encode_prefixed(value)
}

fn chain_column() -> i64 {
    i64::try_from(CHAIN).unwrap()
}

fn height(number: u64) -> i64 {
    i64::try_from(number).unwrap()
}

fn market(db: &Path) -> ProjectionId {
    ProjectionId::aave_market(db, MARKET).unwrap()
}

fn updater(db: &Path) -> AaveUpdaterDb<'static> {
    AaveUpdaterDb::open(db).unwrap().0
}

fn request(now_ms: i64) -> RunStart {
    RunStart {
        mode: Mode::Continuous,
        target_spec: Some("finalized".to_string()),
        family: Some("aave".to_string()),
        pending_action_resolved: false,
        now_ms,
    }
}

fn row(db: &Path) -> Connection {
    let conn = Connection::open(db).unwrap();
    conn.execute_batch("PRAGMA foreign_keys=ON").unwrap();
    conn
}

/// The block at `number` on the fixture chain, linked to its predecessor.
fn anchor(number: u64) -> ChainAnchor {
    ChainAnchor::new(CHAIN, number, hash_at(number), hash_at(number - 1)).unwrap()
}

fn startup(finalized: u64, resume: ResumeVerdict) -> StartupObservation {
    let observed = height(finalized) + 5;
    StartupObservation::new(
        Observation::finalized_at(OBSERVED_MS, observed, finalized),
        anchor(finalized),
        resume,
    )
    .unwrap()
}

/// A fresh file whose market row states the origin and numeric claim a startup
/// classifies.
fn fixture(
    dir: &Path,
    origin: CursorOrigin,
    claimed: Option<u64>,
    hash: Option<B256>,
) -> (PathBuf, Connection) {
    let path = dir.join("degenbot.db");
    crate::create_new_database(&path).unwrap();
    let conn = row(&path);
    conn.execute(
        "INSERT INTO aave_v3_markets \
         (id, chain_id, name, active, last_update_block, last_update_block_hash, cursor_origin) \
         VALUES (?1, ?2, 'market', 1, ?3, ?4, ?5)",
        params![
            MARKET,
            chain_column(),
            claimed.map(height),
            hash.map(rendered),
            origin.as_str()
        ],
    )
    .unwrap();
    (path, conn)
}

fn forward(dir: &Path, claimed: u64) -> (PathBuf, Connection) {
    fixture(
        dir,
        CursorOrigin::Forward,
        Some(claimed),
        Some(hash_at(claimed)),
    )
}

fn cold_boot(dir: &Path) -> (PathBuf, Connection) {
    fixture(dir, CursorOrigin::ColdBoot, None, None)
}

fn continuous(dir: &Path, cursor: u64) -> (PathBuf, Connection) {
    let (path, conn) = fixture(
        dir,
        CursorOrigin::Continuous,
        Some(cursor),
        Some(hash_at(cursor)),
    );
    conn.execute(
        "INSERT INTO aave_v3_continuous_cursor (market_id, block_number, block_hash) \
         VALUES (?1, ?2, ?3)",
        params![MARKET, height(cursor), rendered(hash_at(cursor))],
    )
    .unwrap();
    (path, conn)
}

fn seed_checkpoint(conn: &Connection, at: u64) {
    conn.execute(
        "INSERT INTO aave_v3_continuous_checkpoints \
         (market_id, block_number, block_hash, encoding_version, checkpoint_payload) \
         VALUES (?1, ?2, ?3, 'v1', 'baseline payload')",
        params![MARKET, height(at), rendered(hash_at(at))],
    )
    .unwrap();
}

fn seed_frame(conn: &Connection, at: u64) {
    conn.execute(
        "INSERT INTO aave_v3_continuous_frames \
         (market_id, block_number, block_hash, parent_block_number, parent_block_hash) \
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            MARKET,
            height(at),
            rendered(hash_at(at)),
            height(at - 1),
            rendered(hash_at(at - 1))
        ],
    )
    .unwrap();
}

fn seed_frame_with_parent(conn: &Connection, at: u64, parent: B256) {
    conn.execute(
        "INSERT INTO aave_v3_continuous_frames \
         (market_id, block_number, block_hash, parent_block_number, parent_block_hash) \
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            MARKET,
            height(at),
            rendered(hash_at(at)),
            height(at - 1),
            rendered(parent)
        ],
    )
    .unwrap();
}

fn seed_delta(conn: &Connection, frame: u64, sequence: i64) {
    conn.execute(
        "INSERT INTO aave_v3_continuous_deltas \
         (market_id, frame_hash, delta_sequence, encoding_version, delta_encoding) \
         VALUES (?1, ?2, ?3, 'v1', 'delta payload')",
        params![MARKET, rendered(hash_at(frame)), sequence],
    )
    .unwrap();
}

/// The relational children a baseline must capture whole.
fn seed_children(conn: &Connection) {
    conn.execute_batch(
        "INSERT INTO erc20_tokens (id, chain, address, name, symbol, decimals) VALUES \
           (1, 1, '0x0000000000000000000000000000000000000001', 'Wrapped Ether', 'WETH', 18), \
           (2, 1, '0x0000000000000000000000000000000000000002', 'Aave WETH', 'aWETH', 18), \
           (3, 1, '0x0000000000000000000000000000000000000003', 'Debt WETH', 'variableDebtWETH', 18); \
         INSERT INTO aave_v3_assets (id, market_id, underlying_asset_id, a_token_id, a_token_revision, \
           v_token_id, v_token_revision, e_mode_category_id, price_source, last_update_block, \
           liquidity_index, liquidity_rate, borrow_index, borrow_rate) VALUES \
           (1, 1, 1, 2, 1, 3, 1, NULL, NULL, NULL, '1000', '1', '1000', '2'); \
         INSERT INTO aave_v3_users (id, market_id, address, e_mode, gho_discount, stk_aave_balance, \
           isolation_mode_collateral_asset_id, isolation_mode_debt) VALUES \
           (1, 1, '0x00000000000000000000000000000000000000a1', 0, 0, NULL, NULL, '0'); \
         INSERT INTO aave_v3_collateral_positions (id, user_id, asset_id, balance, last_index) \
           VALUES (1, 1, 1, '5', '7');",
    )
    .unwrap();
}

fn acquire<'db>(
    handle: &'db AaveUpdaterDb<'db>,
    registry: &RunRegistry,
    db: &Path,
    now_ms: i64,
) -> StartingWriter<'db> {
    let guard = ProjectionWriterGuard::acquire(db, &[market(db)]).unwrap();
    StartingWriter::acquire(handle, registry, guard, &request(now_ms)).unwrap()
}

fn record(db: &Path) -> RunRecord {
    let conn = row(db);
    RunRegistry::new(db)
        .unwrap()
        .load(&conn, &market(db))
        .unwrap()
        .expect("a registry record")
}

type MarketRow = (
    Option<i64>,
    Option<String>,
    String,
    String,
    Option<i64>,
    Option<i64>,
);

fn market_row(conn: &Connection) -> MarketRow {
    conn.query_row(
        "SELECT last_update_block, last_update_block_hash, cursor_origin, \
         continuous_eligibility, continuous_observed_finalized, continuous_observed_at_ms \
         FROM aave_v3_markets WHERE id = ?1",
        params![MARKET],
        |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
            ))
        },
    )
    .unwrap()
}

type EvidenceCounts = (i64, i64, i64, i64);

fn evidence(conn: &Connection) -> EvidenceCounts {
    let count = |table: &str| -> i64 {
        conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
            row.get(0)
        })
        .unwrap()
    };
    (
        count("aave_v3_continuous_checkpoints"),
        count("aave_v3_continuous_frames"),
        count("aave_v3_continuous_deltas"),
        count("aave_v3_continuous_cursor"),
    )
}

fn identity_creations(conn: &Connection) -> i64 {
    conn.query_row(
        "SELECT COUNT(*) FROM aave_v3_identity_creations",
        [],
        |row| row.get(0),
    )
    .unwrap()
}

fn branch(conn: &Connection) -> Option<(i64, String)> {
    conn.query_row(
        "SELECT block_number, block_hash FROM aave_v3_continuous_cursor WHERE market_id = ?1",
        params![MARKET],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .ok()
}

fn dump(conn: &Connection, query: &str) -> String {
    let mut statement = conn.prepare(query).unwrap();
    let columns = statement.column_count();
    let mut rows = statement.query([]).unwrap();
    let mut out = String::new();
    while let Some(row) = rows.next().unwrap() {
        for column in 0..columns {
            let value: rusqlite::types::Value = row.get(column).unwrap();
            write!(out, "{value:?},").unwrap();
        }
        out.push('\n');
    }
    out
}

/// Every projection row a startup classification may write, read as one
/// comparable snapshot.
fn market_state(conn: &Connection) -> String {
    [
        dump(conn, "SELECT * FROM aave_v3_markets ORDER BY id"),
        dump(
            conn,
            "SELECT * FROM aave_v3_continuous_cursor ORDER BY market_id",
        ),
        dump(
            conn,
            "SELECT * FROM aave_v3_continuous_frames ORDER BY market_id, block_number",
        ),
        dump(
            conn,
            "SELECT * FROM aave_v3_continuous_deltas ORDER BY market_id, frame_hash, delta_sequence",
        ),
        dump(
            conn,
            "SELECT * FROM aave_v3_continuous_checkpoints ORDER BY market_id, block_number",
        ),
    ]
    .join("\n")
}

/// The projection rows beside the run record's own.
fn state(conn: &Connection) -> String {
    format!(
        "{market_state}{registry}",
        market_state = market_state(conn),
        registry = dump(
            conn,
            "SELECT * FROM updater_run_registry ORDER BY projection_key"
        )
    )
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "consuming the outcome releases the run's fence before the assertions"
)]
fn stopped(outcome: StartupOutcome<'_>) -> StopOutcome {
    let Some(stop) = outcome.stop() else {
        panic!("expected a terminal startup outcome, got {outcome:?}");
    };
    stop
}

fn resumed(outcome: StartupOutcome<'_>) -> ContinuousWriter<'_> {
    match outcome {
        StartupOutcome::Continuous(writer) => writer,
        other => panic!("expected a continuous resume, got {other:?}"),
    }
}

fn catching_up(outcome: StartupOutcome<'_>) -> CatchUpWriter<'_> {
    match outcome {
        StartupOutcome::CatchUp(writer) => writer,
        other => panic!("expected a catch-up startup, got {other:?}"),
    }
}

/// The fence is free again when another acquisition takes it.
fn fence_released(db: &Path) {
    let guard = ProjectionWriterGuard::acquire(db, &[market(db)]).unwrap();
    drop(guard);
}

fn canonical_round(cursor: u64, finalized: u64) -> ObservationRound {
    ObservationRound::Canonical(
        CanonicalRound::new(
            Observation::finalized_at(4_000, height(cursor) + 5, finalized),
            height(cursor),
        )
        .unwrap(),
    )
}

fn chunk_evidence(observed: u64, terminal: u64) -> ContinuousChunkEvidence {
    ContinuousChunkEvidence::new(
        BranchCursor::new(MARKET, observed, hash_at(observed)).unwrap(),
        crate::sync::continuous::BlockFrame::new(MARKET, anchor(terminal)).unwrap(),
        vec![crate::sync::continuous::CanonicalDeltaEncoding::new("v1", "delta payload").unwrap()],
        None,
        Observation::finalized_at(4_000, height(terminal) + 5, terminal),
    )
    .unwrap()
}

#[test]
fn a_baseline_only_continuous_chain_resumes_and_records_its_eligible_observation() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = continuous(dir.path(), 1_000);
    seed_checkpoint(&conn, 1_000);
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let writer = acquire(&handle, &registry, &db, NOW_MS);
    let run_id = writer.run().run_id();
    let fence = writer.fence();

    let writer = resumed(
        writer
            .start(startup(1_010, ResumeVerdict::Canonical), NOW_MS)
            .unwrap(),
    );

    assert_eq!(
        writer.run().run_id(),
        run_id,
        "the run identity is preserved"
    );
    assert_eq!(writer.fence(), fence, "the fence is the acquired one");
    assert_eq!(
        writer.branch(),
        BranchCursor::new(MARKET, 1_000, hash_at(1_000)).unwrap()
    );
    assert_eq!(writer.cursor().origin(), CursorOrigin::Continuous);
    assert_eq!(
        writer.cursor().continuous().eligibility,
        ContinuousEligibility::Eligible
    );
    assert_eq!(writer.cursor().continuous().observed_finalized, Some(1_010));
    assert_eq!(
        writer.cursor().continuous().observed_at_ms,
        Some(OBSERVED_MS)
    );
    assert_eq!(writer.driver().lifecycle(), Lifecycle::Starting);

    assert_eq!(
        market_row(&conn),
        (
            Some(1_000),
            Some(rendered(hash_at(1_000))),
            "continuous".to_string(),
            "eligible".to_string(),
            Some(1_010),
            Some(OBSERVED_MS),
        ),
        "the eligibility observation lands beside the market cursor"
    );
    let persisted = record(&db);
    assert_eq!(persisted.run_id, Some(run_id));
    assert_eq!(
        persisted.continuous.eligibility,
        ContinuousEligibility::Eligible
    );
    assert_eq!(persisted.continuous.observed_finalized, Some(1_010));
    assert_eq!(persisted.continuous.observed_at_ms, Some(OBSERVED_MS));
    assert_eq!(persisted.heartbeat_at_ms, Some(NOW_MS));
    assert_eq!(persisted.lifecycle, Lifecycle::Starting);
}

/// A resume whose caller could not prove the stored branch canonical claims
/// nothing: the runtime's recovery pass states the first eligibility and the
/// first observation at the branch it restores, so a recovery the evidence
/// cannot base leaves every projection row byte-identical.
#[test]
fn a_noncanonical_continuous_resume_states_no_claim_until_a_recovery_commits() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = continuous(dir.path(), 1_000);
    seed_checkpoint(&conn, 1_000);
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let writer = acquire(&handle, &registry, &db, NOW_MS);
    let continuous = record(&db).continuous;
    let before = state(&conn);
    let eligibility = |conn: &Connection| -> Option<String> {
        conn.query_row(
            "SELECT continuous_eligibility FROM aave_v3_markets WHERE id = ?1",
            params![MARKET],
            |row| row.get(0),
        )
        .unwrap()
    };
    assert_eq!(
        eligibility(&conn).as_deref(),
        Some("not_evaluated"),
        "the stored row's default is the only eligibility a classification may inherit"
    );

    let writer = resumed(
        writer
            .start(startup(1_010, ResumeVerdict::Noncanonical), NOW_MS)
            .unwrap(),
    );

    assert_eq!(
        writer.branch(),
        BranchCursor::new(MARKET, 1_000, hash_at(1_000)).unwrap(),
        "the unproven branch is the one the run resumes and the recovery rewrites"
    );
    assert_eq!(
        writer.driver().lifecycle(),
        Lifecycle::Starting,
        "a resume claims no block before its recovery commits"
    );
    assert_eq!(
        eligibility(&conn).as_deref(),
        Some("not_evaluated"),
        "an unproven branch claims no eligibility"
    );
    assert_eq!(
        state(&conn),
        before,
        "no eligibility and no observation were written"
    );
    assert_eq!(
        record(&db).continuous,
        continuous,
        "the registry's observation is the predecessor's, not a new claim"
    );
}

#[test]
fn a_multi_frame_continuous_chain_below_the_watermark_resumes() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = continuous(dir.path(), 1_005);
    seed_checkpoint(&conn, 1_000);
    for at in 1_001..=1_005 {
        seed_frame(&conn, at);
        seed_delta(&conn, at, 0);
    }
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);

    let writer = acquire(&handle, &registry, &db, NOW_MS);
    let writer = resumed(
        writer
            .start(startup(1_010, ResumeVerdict::Canonical), NOW_MS)
            .unwrap(),
    );

    assert_eq!(writer.branch().height(), 1_005);
    assert_eq!(writer.cursor().height(), Some(1_005));
    assert_eq!(
        market_row(&conn).3,
        "eligible".to_string(),
        "a complete chain below the watermark is canonical progress"
    );
    assert_eq!(evidence(&conn), (1, 5, 5, 1), "resume writes no evidence");
}

#[test]
fn a_multi_frame_continuous_chain_above_the_watermark_resumes() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = continuous(dir.path(), 1_005);
    seed_checkpoint(&conn, 1_000);
    for at in 1_001..=1_005 {
        seed_frame(&conn, at);
    }
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);

    let writer = acquire(&handle, &registry, &db, NOW_MS);
    let writer = resumed(
        writer
            .start(startup(1_002, ResumeVerdict::Canonical), NOW_MS)
            .unwrap(),
    );

    assert_eq!(writer.branch().height(), 1_005);
    assert_eq!(
        writer.cursor().continuous().observed_finalized,
        Some(1_002),
        "bounded evidence above the watermark still resumes"
    );
}

#[test]
fn an_empty_frame_links_the_continuous_chain() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = continuous(dir.path(), 1_003);
    seed_checkpoint(&conn, 1_000);
    seed_frame(&conn, 1_001);
    seed_delta(&conn, 1_001, 0);
    seed_frame(&conn, 1_002);
    seed_frame(&conn, 1_003);
    seed_delta(&conn, 1_003, 0);
    seed_delta(&conn, 1_003, 1);
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);

    let writer = acquire(&handle, &registry, &db, NOW_MS);
    let writer = resumed(
        writer
            .start(startup(1_010, ResumeVerdict::Canonical), NOW_MS)
            .unwrap(),
    );

    assert_eq!(writer.branch().height(), 1_003);
    assert_eq!(evidence(&conn).1, 3, "the empty middle frame is retained");
}

#[test]
fn a_missing_continuous_frame_stops_reset_required() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = continuous(dir.path(), 1_003);
    seed_checkpoint(&conn, 1_000);
    seed_frame(&conn, 1_001);
    seed_frame(&conn, 1_003);
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let before = market_state(&conn);

    let stop = stopped(
        acquire(&handle, &registry, &db, NOW_MS)
            .start(startup(1_010, ResumeVerdict::Canonical), 2_000)
            .unwrap(),
    );

    assert_eq!(stop.reason(), StopReason::ResetRequired);
    assert_eq!(
        stop.disposition(),
        TerminalDisposition::InterventionRequired
    );
    assert_eq!(stop.lifecycle(), Lifecycle::Stopped);
    let persisted = record(&db);
    assert_eq!(persisted.lifecycle, Lifecycle::Stopped);
    assert_eq!(persisted.stop_reason, Some(StopReason::ResetRequired));
    assert_eq!(persisted.stopped_at_ms, Some(2_000));
    assert_eq!(
        persisted.continuous.eligibility,
        ContinuousEligibility::NotEvaluated
    );
    assert_eq!(
        market_state(&conn),
        before,
        "a malformed chain moves no projection state"
    );
    fence_released(&db);
}

#[test]
fn a_broken_parent_link_stops_reset_required() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = continuous(dir.path(), 1_002);
    seed_checkpoint(&conn, 1_000);
    seed_frame(&conn, 1_001);
    seed_frame_with_parent(&conn, 1_002, hash_at(999));
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);

    let stop = stopped(
        acquire(&handle, &registry, &db, NOW_MS)
            .start(startup(1_010, ResumeVerdict::Canonical), 2_000)
            .unwrap(),
    );

    assert_eq!(stop.reason(), StopReason::ResetRequired);
    assert_eq!(record(&db).stop_reason, Some(StopReason::ResetRequired));
    fence_released(&db);
}

#[test]
fn a_delta_gap_stops_reset_required() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = continuous(dir.path(), 1_001);
    seed_checkpoint(&conn, 1_000);
    seed_frame(&conn, 1_001);
    seed_delta(&conn, 1_001, 0);
    seed_delta(&conn, 1_001, 2);
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);

    let stop = stopped(
        acquire(&handle, &registry, &db, NOW_MS)
            .start(startup(1_010, ResumeVerdict::Canonical), 2_000)
            .unwrap(),
    );

    assert_eq!(stop.reason(), StopReason::ResetRequired);
    fence_released(&db);
}

#[test]
fn a_continuous_claim_without_a_branch_row_stops_reset_required() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = fixture(
        dir.path(),
        CursorOrigin::Continuous,
        Some(1_000),
        Some(hash_at(1_000)),
    );
    seed_checkpoint(&conn, 1_000);
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);

    let stop = stopped(
        acquire(&handle, &registry, &db, NOW_MS)
            .start(startup(1_010, ResumeVerdict::Canonical), 2_000)
            .unwrap(),
    );

    assert_eq!(stop.reason(), StopReason::ResetRequired);
    fence_released(&db);
}

#[test]
fn a_branch_row_that_disagrees_with_the_mirror_stops_reset_required() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = continuous(dir.path(), 1_001);
    seed_checkpoint(&conn, 1_000);
    conn.execute(
        "UPDATE aave_v3_continuous_cursor SET block_number = ?1, block_hash = ?2 \
         WHERE market_id = ?3",
        params![height(1_000), rendered(hash_at(1_000)), MARKET],
    )
    .unwrap();
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);

    let stop = stopped(
        acquire(&handle, &registry, &db, NOW_MS)
            .start(startup(1_010, ResumeVerdict::Canonical), 2_000)
            .unwrap(),
    );

    assert_eq!(stop.reason(), StopReason::ResetRequired);
    assert_eq!(market_row(&conn).2, "continuous".to_string());
    assert_eq!(branch(&conn), Some((1_000, rendered(hash_at(1_000)))));
    fence_released(&db);
}

#[test]
fn a_continuous_claim_without_a_recovery_base_stops_reset_required() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = continuous(dir.path(), 1_000);
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);

    let stop = stopped(
        acquire(&handle, &registry, &db, NOW_MS)
            .start(startup(1_010, ResumeVerdict::Canonical), 2_000)
            .unwrap(),
    );

    assert_eq!(stop.reason(), StopReason::ResetRequired);
    assert_eq!(market_row(&conn).3, "not_evaluated".to_string());
    fence_released(&db);
}

#[test]
fn a_forward_cursor_below_the_watermark_catches_up() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = forward(dir.path(), 1_000);
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let writer = acquire(&handle, &registry, &db, NOW_MS);
    let run_id = writer.run().run_id();

    let writer = catching_up(
        writer
            .start(startup(1_010, ResumeVerdict::Canonical), NOW_MS)
            .unwrap(),
    );

    assert_eq!(writer.run().run_id(), run_id);
    assert_eq!(writer.target(), anchor(1_010));
    assert_eq!(writer.cursor().origin(), CursorOrigin::Forward);
    assert_eq!(writer.cursor().height(), Some(1_000));
    assert_eq!(
        market_row(&conn),
        (
            Some(1_000),
            Some(rendered(hash_at(1_000))),
            "forward".to_string(),
            "not_evaluated".to_string(),
            None,
            None,
        ),
        "catch-up refuses nothing and moves nothing yet"
    );
    assert_eq!(evidence(&conn), (0, 0, 0, 0));
}

#[test]
fn a_forward_cursor_at_the_watermark_captures_a_direct_baseline() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = forward(dir.path(), 1_000);
    seed_children(&conn);
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let writer = acquire(&handle, &registry, &db, NOW_MS);
    let run_id = writer.run().run_id();

    let writer = catching_up(
        writer
            .start(startup(1_000, ResumeVerdict::Canonical), NOW_MS)
            .unwrap(),
    );
    let writer = writer.finish_baseline(2_000).unwrap();

    assert_eq!(writer.run().run_id(), run_id, "the run survives conversion");
    assert_eq!(writer.driver().lifecycle(), Lifecycle::Starting);
    assert_eq!(
        writer.branch(),
        BranchCursor::new(MARKET, 1_000, hash_at(1_000)).unwrap()
    );
    assert_eq!(writer.cursor().origin(), CursorOrigin::Continuous);
    assert_eq!(writer.cursor().height(), Some(1_000));
    assert_eq!(
        market_row(&conn),
        (
            Some(1_000),
            Some(rendered(hash_at(1_000))),
            "continuous".to_string(),
            "eligible".to_string(),
            Some(1_000),
            Some(OBSERVED_MS),
        )
    );
    assert_eq!(
        evidence(&conn),
        (1, 0, 0, 1),
        "no baseline frame is required"
    );
    assert_eq!(branch(&conn), Some((1_000, rendered(hash_at(1_000)))));
    let payload: String = conn
        .query_row(
            "SELECT checkpoint_payload FROM aave_v3_continuous_checkpoints WHERE market_id = ?1",
            params![MARKET],
            |row| row.get(0),
        )
        .unwrap();
    let snapshot = MarketCheckpointSnapshot::decode(&payload).unwrap();
    assert_eq!(snapshot.market_id(), MARKET);
    assert_eq!(snapshot.chain_id(), chain_column());
    assert_eq!(snapshot.anchor_height(), 1_000);
    assert_eq!(snapshot.anchor_hash(), hash_at(1_000));
    for table in [
        "aave_v3_assets",
        "aave_v3_users",
        "aave_v3_collateral_positions",
    ] {
        assert!(payload.contains(table), "the baseline carries {table}");
    }
    let persisted = record(&db);
    assert_eq!(persisted.cursor, Some(1_000));
    assert_eq!(persisted.cursor_origin, Some(CursorOrigin::Continuous));
    assert_eq!(
        persisted.continuous.eligibility,
        ContinuousEligibility::Eligible
    );
    assert_eq!(persisted.continuous.observed_finalized, Some(1_000));
    assert_eq!(persisted.heartbeat_at_ms, Some(2_000));
    assert_eq!(persisted.lifecycle, Lifecycle::Starting);
}

#[test]
fn a_forward_cursor_above_the_watermark_records_continuous_reset_required() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = forward(dir.path(), 1_000);
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);

    let stop = stopped(
        acquire(&handle, &registry, &db, NOW_MS)
            .start(startup(990, ResumeVerdict::Canonical), 2_000)
            .unwrap(),
    );

    assert_eq!(stop.reason(), StopReason::ContinuousResetRequired);
    assert_eq!(stop.disposition(), TerminalDisposition::Retryable);
    assert_eq!(stop.lifecycle(), Lifecycle::Stopped);
    assert_eq!(
        market_row(&conn),
        (
            Some(1_000),
            Some(rendered(hash_at(1_000))),
            "forward".to_string(),
            "continuous_reset_required".to_string(),
            Some(990),
            Some(OBSERVED_MS),
        ),
        "the eligibility refusal records its watermark and moves no cursor"
    );
    let persisted = record(&db);
    assert_eq!(
        persisted.stop_reason,
        Some(StopReason::ContinuousResetRequired)
    );
    assert_eq!(persisted.disposition, TerminalDisposition::Retryable);
    assert_eq!(
        persisted.continuous.eligibility,
        ContinuousEligibility::ContinuousResetRequired
    );
    assert_eq!(persisted.continuous.observed_finalized, Some(990));
    assert_eq!(persisted.cursor, Some(1_000));
    fence_released(&db);

    let successor = acquire(&handle, &registry, &db, 3_000);
    assert_eq!(successor.cursor().origin(), CursorOrigin::Forward);
}

#[test]
fn a_noncanonical_forward_anchor_stops_reset_required_without_moving_state() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = forward(dir.path(), 1_000);
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let before = market_state(&conn);

    let stop = stopped(
        acquire(&handle, &registry, &db, NOW_MS)
            .start(startup(1_010, ResumeVerdict::Noncanonical), 2_000)
            .unwrap(),
    );

    assert_eq!(stop.reason(), StopReason::ResetRequired);
    assert_eq!(
        stop.disposition(),
        TerminalDisposition::InterventionRequired
    );
    assert_eq!(
        market_state(&conn),
        before,
        "a noncanonical anchor moves no projection state"
    );
    assert_eq!(
        market_row(&conn),
        (
            Some(1_000),
            Some(rendered(hash_at(1_000))),
            "forward".to_string(),
            "not_evaluated".to_string(),
            None,
            None,
        )
    );
    fence_released(&db);
}

#[test]
fn an_incomplete_forward_claim_stops_reset_required() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = fixture(dir.path(), CursorOrigin::Forward, Some(1_000), None);
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);

    let stop = stopped(
        acquire(&handle, &registry, &db, NOW_MS)
            .start(startup(1_010, ResumeVerdict::Canonical), 2_000)
            .unwrap(),
    );

    assert_eq!(stop.reason(), StopReason::ResetRequired);
    assert_eq!(market_row(&conn).2, "forward".to_string());
    fence_released(&db);
}

#[test]
fn an_unknown_origin_stops_reset_required_before_catch_up() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = fixture(
        dir.path(),
        CursorOrigin::Unknown,
        Some(1_000),
        Some(hash_at(1_000)),
    );
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);

    let stop = stopped(
        acquire(&handle, &registry, &db, NOW_MS)
            .start(startup(1_010, ResumeVerdict::Canonical), 2_000)
            .unwrap(),
    );

    assert_eq!(stop.reason(), StopReason::ResetRequired);
    assert_eq!(
        stop.disposition(),
        TerminalDisposition::InterventionRequired
    );
    assert_eq!(record(&db).lifecycle, Lifecycle::Stopped);
    assert_eq!(evidence(&conn), (0, 0, 0, 0));
    fence_released(&db);
}

#[test]
fn a_cold_boot_market_catches_up_and_baselines_without_a_resume_anchor() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = cold_boot(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let writer = acquire(&handle, &registry, &db, NOW_MS);
    let run_id = writer.run().run_id();

    let mut writer = catching_up(
        writer
            .start(startup(1_000, ResumeVerdict::Canonical), NOW_MS)
            .unwrap(),
    );
    writer
        .chunk(ChunkEvidence::new(anchor(996), anchor(998)))
        .unwrap()
        .commit(|_apply| Ok(()), 1_100)
        .unwrap();
    writer
        .chunk(ChunkEvidence::new(anchor(999), anchor(1_000)))
        .unwrap()
        .commit(|_apply| Ok(()), 1_200)
        .unwrap();

    assert_eq!(
        evidence(&conn),
        (0, 0, 0, 0),
        "cold-boot catch-up writes no recovery evidence"
    );
    assert_eq!(
        identity_creations(&conn),
        0,
        "cold-boot catch-up creates no identity-creation journal row"
    );
    assert_eq!(
        market_row(&conn),
        (
            Some(1_000),
            Some(rendered(hash_at(1_000))),
            "forward".to_string(),
            "not_evaluated".to_string(),
            None,
            None,
        )
    );

    let writer = writer.finish_baseline(2_000).unwrap();
    assert_eq!(writer.run().run_id(), run_id);
    assert_eq!(writer.cursor().origin(), CursorOrigin::Continuous);
    assert_eq!(evidence(&conn), (1, 0, 0, 1));
    assert_eq!(identity_creations(&conn), 0);
    assert_eq!(market_row(&conn).2, "continuous".to_string());
    assert_eq!(market_row(&conn).3, "eligible".to_string());
}

#[test]
fn catch_up_chunks_commit_no_recovery_evidence_and_convert_after_the_last_one() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = forward(dir.path(), 1_000);
    seed_children(&conn);
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let writer = acquire(&handle, &registry, &db, NOW_MS);
    let run_id = writer.run().run_id();

    let mut writer = catching_up(
        writer
            .start(startup(1_010, ResumeVerdict::Canonical), NOW_MS)
            .unwrap(),
    );
    writer
        .chunk(ChunkEvidence::new(anchor(1_001), anchor(1_005)))
        .unwrap()
        .commit(
            |apply| {
                apply.get_or_create_debt_position(1, 1)?;
                Ok(())
            },
            1_100,
        )
        .unwrap();
    assert_eq!(evidence(&conn), (0, 0, 0, 0));
    assert_eq!(
        identity_creations(&conn),
        0,
        "a catch-up chunk creates no identity-creation journal row"
    );
    let debt_positions: i64 = conn
        .query_row("SELECT COUNT(*) FROM aave_v3_debt_positions", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(
        debt_positions, 1,
        "the catch-up chunk's identity row is written, just never journaled"
    );
    assert_eq!(market_row(&conn).0, Some(1_005));
    assert_eq!(market_row(&conn).2, "forward".to_string());
    assert_eq!(record(&db).cursor, Some(1_005));
    assert_eq!(record(&db).lifecycle, Lifecycle::CatchingUp);

    writer
        .chunk(ChunkEvidence::new(anchor(1_006), anchor(1_010)))
        .unwrap()
        .commit(|_apply| Ok(()), 1_200)
        .unwrap();
    assert_eq!(
        evidence(&conn),
        (0, 0, 0, 0),
        "catch-up is journal-free: no frame, delta, checkpoint, or branch row"
    );
    assert_eq!(
        identity_creations(&conn),
        0,
        "catch-up creates no identity-creation journal row"
    );

    let writer = writer.finish_baseline(2_000).unwrap();
    assert_eq!(
        writer.run().run_id(),
        run_id,
        "one RunId across the conversion"
    );
    assert_eq!(writer.branch().height(), 1_010);
    assert_eq!(evidence(&conn), (1, 0, 0, 1));
    assert_eq!(identity_creations(&conn), 0);
    let payload: String = conn
        .query_row(
            "SELECT checkpoint_payload FROM aave_v3_continuous_checkpoints WHERE market_id = ?1",
            params![MARKET],
            |row| row.get(0),
        )
        .unwrap();
    let snapshot = MarketCheckpointSnapshot::decode(&payload).unwrap();
    assert_eq!(snapshot.anchor_height(), 1_010);
    assert!(
        payload.contains("aave_v3_assets"),
        "the caught-up baseline captures the whole market"
    );
    assert_eq!(record(&db).cursor, Some(1_010));
    assert_eq!(record(&db).cursor_origin, Some(CursorOrigin::Continuous));
    assert_eq!(record(&db).run_id, Some(run_id));
}

#[test]
fn a_baseline_refusal_before_the_target_retains_the_writer() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = forward(dir.path(), 1_000);
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let writer = acquire(&handle, &registry, &db, NOW_MS);
    let run_id = writer.run().run_id();

    let mut writer = catching_up(
        writer
            .start(startup(1_010, ResumeVerdict::Canonical), NOW_MS)
            .unwrap(),
    );
    writer
        .chunk(ChunkEvidence::new(anchor(1_001), anchor(1_005)))
        .unwrap()
        .commit(|_apply| Ok(()), 1_100)
        .unwrap();

    let refusal = writer
        .finish_baseline(2_000)
        .expect_err("a catch-up short of the watermark cannot baseline");
    assert!(
        matches!(refusal.error(), BaselineError::NotAtTarget { .. }),
        "the refusal names the target it had to reach, got {:?}",
        refusal.error()
    );
    let writer = refusal.into_parts().0;
    assert!(writer.fence().is_some(), "the fence is still held");
    assert_eq!(writer.run().run_id(), run_id);
    assert_eq!(evidence(&conn), (0, 0, 0, 0), "the refusal wrote nothing");
    assert_eq!(market_row(&conn).0, Some(1_005));
    assert!(ProjectionWriterGuard::acquire(&db, &[market(&db)]).is_err());

    let mut writer = writer;
    writer
        .chunk(ChunkEvidence::new(anchor(1_006), anchor(1_010)))
        .unwrap()
        .commit(|_apply| Ok(()), 1_200)
        .unwrap();
    let writer = writer.finish_baseline(2_000).unwrap();
    assert_eq!(writer.run().run_id(), run_id);
    assert_eq!(evidence(&conn), (1, 0, 0, 1));
}

#[test]
fn a_capture_refusal_rolls_the_baseline_back() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = forward(dir.path(), 1_000);
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let writer = acquire(&handle, &registry, &db, NOW_MS);
    let writer = catching_up(
        writer
            .start(startup(1_000, ResumeVerdict::Canonical), NOW_MS)
            .unwrap(),
    );
    let before = market_state(&conn);
    conn.execute("ALTER TABLE aave_v3_assets ADD COLUMN injected TEXT", [])
        .unwrap();

    let refusal = writer
        .finish_baseline(2_000)
        .expect_err("a table outside the codec cannot be captured");
    assert!(refusal.writer().cursor().height().is_some());
    assert_eq!(evidence(&conn), (0, 0, 0, 0));
    assert_eq!(
        record(&db).lifecycle,
        Lifecycle::Starting,
        "the run record is unchanged"
    );
    assert_eq!(market_state(&conn), before, "the refusal wrote nothing");
    assert!(ProjectionWriterGuard::acquire(&db, &[market(&db)]).is_err());

    conn.execute("ALTER TABLE aave_v3_assets DROP COLUMN injected", [])
        .unwrap();
    let writer = refusal.into_parts().0.finish_baseline(2_000).unwrap();
    assert_eq!(writer.cursor().origin(), CursorOrigin::Continuous);
    assert_eq!(evidence(&conn), (1, 0, 0, 1));
}

#[test]
fn a_statement_failure_rolls_the_baseline_back_and_retains_the_writer() {
    let injections = [
        (
            "aave_v3_continuous_checkpoints",
            "INSERT",
            "the checkpoint insert",
        ),
        ("aave_v3_continuous_cursor", "INSERT", "the branch insert"),
        ("aave_v3_markets", "UPDATE", "the market update"),
        ("updater_run_registry", "INSERT", "the registry write"),
    ];
    for (table, event, label) in injections {
        let dir = TempDir::new().unwrap();
        let (db, conn) = forward(dir.path(), 1_000);
        let registry = RunRegistry::new(&db).unwrap();
        let handle = updater(&db);
        let writer = acquire(&handle, &registry, &db, NOW_MS);
        let writer = catching_up(
            writer
                .start(startup(1_000, ResumeVerdict::Canonical), NOW_MS)
                .unwrap(),
        );
        let before = state(&conn);
        let persisted = record(&db);
        conn.execute_batch(&format!(
            "CREATE TRIGGER injected BEFORE {event} ON {table} \
             BEGIN SELECT RAISE(ABORT, 'injected failure'); END;"
        ))
        .unwrap();

        let Err(refusal) = writer.finish_baseline(2_000) else {
            panic!("{label} did not refuse the baseline");
        };
        assert!(
            matches!(refusal.error(), BaselineError::Sync(_)),
            "{label} refuses as a coordination failure, got {:?}",
            refusal.error()
        );
        assert_eq!(evidence(&conn), (0, 0, 0, 0), "{label} writes no evidence");
        assert_eq!(
            market_row(&conn),
            (
                Some(1_000),
                Some(rendered(hash_at(1_000))),
                "forward".to_string(),
                "not_evaluated".to_string(),
                None,
                None,
            ),
            "{label} leaves the market row unchanged"
        );
        assert_eq!(
            record(&db),
            persisted,
            "{label} leaves the record unchanged"
        );
        assert_eq!(
            before,
            state(&conn),
            "{label} rolls the whole baseline back"
        );
        assert!(
            ProjectionWriterGuard::acquire(&db, &[market(&db)]).is_err(),
            "{label} keeps the run's fence"
        );

        conn.execute("DROP TRIGGER injected", []).unwrap();
        let writer = refusal.into_parts().0.finish_baseline(2_000).unwrap();
        assert_eq!(
            writer.cursor().origin(),
            CursorOrigin::Continuous,
            "{label} leaves the writer usable"
        );
        assert_eq!(
            evidence(&conn),
            (1, 0, 0, 1),
            "{label} retries to a baseline"
        );
    }
}

#[test]
fn a_catch_up_that_will_not_baseline_ends_coherently() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = forward(dir.path(), 1_000);
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let writer = acquire(&handle, &registry, &db, NOW_MS);
    let writer = catching_up(
        writer
            .start(startup(1_010, ResumeVerdict::Canonical), NOW_MS)
            .unwrap(),
    );

    let records = writer
        .stop(
            RunOutcome {
                reason: StopReason::ResetRequired,
                last_error: None,
            },
            2_000,
        )
        .unwrap();

    assert_eq!(records.len(), 1);
    let persisted = record(&db);
    assert_eq!(persisted.lifecycle, Lifecycle::Stopped);
    assert_eq!(persisted.stop_reason, Some(StopReason::ResetRequired));
    assert_eq!(
        persisted.disposition,
        TerminalDisposition::InterventionRequired
    );
    assert_eq!(market_row(&conn).2, "forward".to_string());
    assert_eq!(evidence(&conn), (0, 0, 0, 0));
    fence_released(&db);
}

#[test]
fn an_eligibility_write_failure_returns_the_still_fenced_writer() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = continuous(dir.path(), 1_000);
    seed_checkpoint(&conn, 1_000);
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let writer = acquire(&handle, &registry, &db, NOW_MS);
    let run_id = writer.run().run_id();
    let before = market_state(&conn);
    let persisted = record(&db);
    conn.execute_batch(
        "CREATE TRIGGER injected BEFORE UPDATE ON aave_v3_markets \
         BEGIN SELECT RAISE(ABORT, 'injected eligibility failure'); END;",
    )
    .unwrap();

    let refusal = writer
        .start(startup(1_010, ResumeVerdict::Canonical), 2_000)
        .unwrap_err();

    assert!(
        matches!(refusal.error(), WriterError::Sync(_)),
        "a refused eligibility write is a coordination failure, got {:?}",
        refusal.error()
    );
    assert_eq!(refusal.writer().run().run_id(), run_id);
    assert!(
        refusal.writer().fence().is_some(),
        "the fence is still held"
    );
    assert_eq!(market_state(&conn), before, "the failed write rolled back");
    assert_eq!(record(&db), persisted, "the record did not move");
    assert!(
        ProjectionWriterGuard::acquire(&db, &[market(&db)]).is_err(),
        "a live Starting run keeps its fence"
    );

    conn.execute("DROP TRIGGER injected", []).unwrap();
    let writer = refusal.into_parts().0;
    let resumed = resumed(
        writer
            .start(startup(1_010, ResumeVerdict::Canonical), 3_000)
            .unwrap(),
    );
    assert_eq!(resumed.run().run_id(), run_id);
    assert_eq!(resumed.branch().height(), 1_000);
    assert_eq!(market_row(&conn).3, "eligible".to_string());
}

#[test]
fn a_registry_write_failure_returns_the_still_fenced_writer() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = continuous(dir.path(), 1_000);
    seed_checkpoint(&conn, 1_000);
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let writer = acquire(&handle, &registry, &db, NOW_MS);
    let run_id = writer.run().run_id();
    let before = market_state(&conn);
    let persisted = record(&db);
    conn.execute_batch(
        "CREATE TRIGGER injected BEFORE INSERT ON updater_run_registry \
         BEGIN SELECT RAISE(ABORT, 'injected registry failure'); END;",
    )
    .unwrap();

    let refusal = writer
        .start(startup(1_010, ResumeVerdict::Canonical), 2_000)
        .unwrap_err();

    assert!(matches!(refusal.error(), WriterError::Sync(_)));
    assert_eq!(refusal.writer().run().run_id(), run_id);
    assert_eq!(
        market_state(&conn),
        before,
        "the market eligibility write rolled back with the registry write"
    );
    assert_eq!(record(&db), persisted);
    assert!(
        ProjectionWriterGuard::acquire(&db, &[market(&db)]).is_err(),
        "a live Starting run keeps its fence"
    );

    conn.execute("DROP TRIGGER injected", []).unwrap();
    let resumed = resumed(
        refusal
            .into_parts()
            .0
            .start(startup(1_010, ResumeVerdict::Canonical), 3_000)
            .unwrap(),
    );
    assert_eq!(resumed.run().run_id(), run_id);
    assert_eq!(market_row(&conn).3, "eligible".to_string());
    assert_eq!(record(&db).continuous.observed_finalized, Some(1_010));
}

#[test]
fn a_terminal_write_failure_returns_the_stopping_writer() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = fixture(
        dir.path(),
        CursorOrigin::Unknown,
        Some(1_000),
        Some(hash_at(1_000)),
    );
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let writer = acquire(&handle, &registry, &db, NOW_MS);
    let run_id = writer.run().run_id();
    conn.execute_batch(
        "CREATE TRIGGER injected BEFORE INSERT ON updater_run_registry \
         WHEN NEW.lifecycle = 'stopped' \
         BEGIN SELECT RAISE(ABORT, 'injected terminal failure'); END;",
    )
    .unwrap();

    let refusal = writer
        .start(startup(1_010, ResumeVerdict::Canonical), 2_000)
        .unwrap_err();

    assert!(matches!(refusal.error(), WriterError::Sync(_)));
    assert_eq!(refusal.writer().run().run_id(), run_id);
    assert_eq!(
        refusal.writer().driver().lifecycle(),
        Lifecycle::Stopping,
        "the failed terminal write restores the driver to the stopping state"
    );
    let stopping = record(&db);
    assert_eq!(stopping.lifecycle, Lifecycle::Stopping);
    assert_eq!(stopping.stop_reason, None);
    assert_eq!(stopping.stopped_at_ms, None);
    assert!(
        ProjectionWriterGuard::acquire(&db, &[market(&db)]).is_err(),
        "the fence is released only after the terminal record commits"
    );

    conn.execute("DROP TRIGGER injected", []).unwrap();
    let stop = refusal.into_parts().0.try_finish(3_000).unwrap();
    assert_eq!(stop.reason(), StopReason::ResetRequired);
    assert_eq!(
        stop.disposition(),
        TerminalDisposition::InterventionRequired
    );
    let finished = record(&db);
    assert_eq!(finished.lifecycle, Lifecycle::Stopped);
    assert_eq!(finished.stop_reason, Some(StopReason::ResetRequired));
    assert_eq!(finished.stopped_at_ms, Some(3_000));
    assert_eq!(finished.run_id, Some(run_id));
    fence_released(&db);
}

#[test]
fn a_market_that_already_stores_a_branch_cannot_baseline() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = forward(dir.path(), 1_000);
    conn.execute(
        "INSERT INTO aave_v3_continuous_cursor (market_id, block_number, block_hash) \
         VALUES (?1, ?2, ?3)",
        params![MARKET, height(1_000), rendered(hash_at(1_000))],
    )
    .unwrap();
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let writer = acquire(&handle, &registry, &db, NOW_MS);
    let before = market_state(&conn);
    let writer = catching_up(
        writer
            .start(startup(1_000, ResumeVerdict::Canonical), NOW_MS)
            .unwrap(),
    );

    let refusal = writer.finish_baseline(2_000).unwrap_err();

    assert!(
        matches!(refusal.error(), BaselineError::BranchPresent),
        "an existing branch is not overwritten, got {:?}",
        refusal.error()
    );
    assert_eq!(market_state(&conn), before, "the refusal wrote nothing");
    assert_eq!(record(&db).lifecycle, Lifecycle::Starting);
    assert!(ProjectionWriterGuard::acquire(&db, &[market(&db)]).is_err());

    conn.execute("DELETE FROM aave_v3_continuous_cursor", [])
        .unwrap();
    let writer = refusal.into_parts().0.finish_baseline(2_000).unwrap();
    assert_eq!(writer.cursor().origin(), CursorOrigin::Continuous);
    assert_eq!(evidence(&conn), (1, 0, 0, 1));
}

#[test]
fn a_continuous_chunk_extends_the_new_baseline() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = forward(dir.path(), 1_000);
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let writer = acquire(&handle, &registry, &db, NOW_MS);
    let writer = catching_up(
        writer
            .start(startup(1_000, ResumeVerdict::Canonical), NOW_MS)
            .unwrap(),
    );
    let mut writer = writer.finish_baseline(2_000).unwrap();
    assert_eq!(
        writer
            .advance(canonical_round(1_000, 1_000), 2_100)
            .unwrap()
            .lifecycle(),
        Lifecycle::CatchingUp
    );

    let (committed, ()) = writer
        .chunk(chunk_evidence(1_000, 1_001))
        .unwrap()
        .commit(|_apply| Ok(()), 2_200)
        .unwrap()
        .committed()
        .unwrap();

    assert_eq!(committed.branch().height(), 1_001);
    assert_eq!(writer.branch().height(), 1_001);
    assert_eq!(evidence(&conn), (1, 1, 1, 1));
    assert_eq!(
        market_row(&conn),
        (
            Some(1_001),
            Some(rendered(hash_at(1_001))),
            "continuous".to_string(),
            "eligible".to_string(),
            Some(1_000),
            Some(OBSERVED_MS),
        ),
        "a chunk advances the branch and leaves the startup's eligibility observation"
    );
    assert_eq!(record(&db).continuous.observed_finalized, Some(1_001));
    assert_eq!(record(&db).cursor, Some(1_001));
    assert_eq!(record(&db).cursor_origin, Some(CursorOrigin::Continuous));
    assert_eq!(record(&db).lifecycle, Lifecycle::CatchingUp);
}

#[test]
fn a_startup_observation_must_name_the_finalized_watermark() {
    let unfinalized = Observation::at(OBSERVED_MS, 1_010);
    assert!(
        StartupObservation::new(unfinalized, anchor(1_010), ResumeVerdict::Canonical).is_err(),
        "an observation without a watermark cannot name a baseline"
    );

    let finalized = Observation::finalized_at(OBSERVED_MS, 1_010, 1_000);
    assert!(
        StartupObservation::new(finalized, anchor(999), ResumeVerdict::Canonical).is_err(),
        "the anchor must be the block the watermark names"
    );
    StartupObservation::new(finalized, anchor(1_000), ResumeVerdict::Canonical).unwrap();
}

#[test]
fn a_finalized_anchor_on_another_chain_fails_the_run() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = forward(dir.path(), 1_000);
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let other = ChainAnchor::new(CHAIN + 1, 1_010, hash_at(1_010), hash_at(1_009)).unwrap();
    let observation = StartupObservation::new(
        Observation::finalized_at(OBSERVED_MS, 1_015, 1_010),
        other,
        ResumeVerdict::Canonical,
    )
    .unwrap();

    let stop = stopped(
        acquire(&handle, &registry, &db, NOW_MS)
            .start(observation, 2_000)
            .unwrap(),
    );

    assert_eq!(stop.reason(), StopReason::InternalFailure);
    assert_eq!(stop.lifecycle(), Lifecycle::Failed);
    assert_eq!(market_row(&conn).2, "forward".to_string());
    fence_released(&db);
}
