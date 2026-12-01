#![expect(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

//! Acceptance for the fenced atomic recovery writer.
//!
//! Every case seeds a real file-backed schema, drives the production startup and
//! round doors to a `Recovering` writer, and calls the one recovery transaction.
//! The evidence is real: a captured checkpoint payload, linked frames, and
//! ordered delta rows. Faults are injected at the atomic boundary they name, and
//! each one is judged by the rows that must not move and the writer that must
//! still hold its old branch.

use std::path::{Path, PathBuf};

use alloy::primitives::{B256, U256};
use degenbot_core::canonical_head::ChainAnchor;
use rusqlite::{params, Connection};
use tempfile::TempDir;

use crate::aave_updater::AaveUpdaterDb;
use crate::read_session::Observation;
use crate::sync::continuous::checkpoint::{capture_market_checkpoint, MarketCheckpointSnapshot};
use crate::sync::continuous::coverage::validate_recovery_chain;
use crate::sync::continuous::{
    BranchCursor, CanonicalRound, CanonicalSegment, CheckpointError, CheckpointMetadata,
    ContinuousRecoveryApply, ContinuousWriter, CoverageError, ObservationRound, RecoveryError,
    RecoveryInput, RecoveryInputError, RecoveryPlanError, ResetRequired, ResumeVerdict,
    RetainedAnchor, SegmentError, StartingWriter, StartupObservation, StartupOutcome,
    AAVE_MARKET_CHECKPOINT_VERSION,
};
use crate::sync::registry::{RunRecord, RunRegistry, RunStart};
use crate::sync::{CursorOrigin, Lifecycle, Mode, ProjectionId, ProjectionWriterGuard};

const CHAIN: u64 = 1;
const MARKET: i64 = 1;
const OTHER: i64 = 2;
const NOW_MS: i64 = 1_000;
const OBSERVED_MS: i64 = 900;

fn hash_at(number: u64) -> B256 {
    B256::from(U256::from(number).to_be_bytes::<32>())
}

fn segment_hash(number: u64) -> B256 {
    B256::from(U256::from(10_000 + number).to_be_bytes::<32>())
}

fn rendered(value: B256) -> String {
    alloy::hex::encode_prefixed(value)
}

fn height(number: u64) -> i64 {
    i64::try_from(number).unwrap()
}

fn anchor(number: u64) -> ChainAnchor {
    ChainAnchor::new(CHAIN, number, hash_at(number), hash_at(number - 1)).unwrap()
}

fn segment_from(start: u64, end: u64) -> CanonicalSegment {
    let mut anchors = Vec::new();
    for number in start..=end {
        let parent = if number == start {
            hash_at(number - 1)
        } else {
            segment_hash(number - 1)
        };
        anchors.push(ChainAnchor::new(CHAIN, number, segment_hash(number), parent).unwrap());
    }
    CanonicalSegment::new(anchors).unwrap()
}

fn market(db: &Path) -> ProjectionId {
    ProjectionId::aave_market(db, MARKET).unwrap()
}

fn updater(db: &Path) -> AaveUpdaterDb<'static> {
    AaveUpdaterDb::open(db).unwrap().0
}

fn request() -> RunStart {
    RunStart {
        mode: Mode::Continuous,
        target_spec: Some("finalized".to_string()),
        family: Some("aave".to_string()),
        pending_action_resolved: false,
        now_ms: NOW_MS,
    }
}

fn row(db: &Path) -> Connection {
    let conn = Connection::open(db).unwrap();
    conn.execute_batch("PRAGMA foreign_keys=ON").unwrap();
    conn
}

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

fn seed_other_market(conn: &Connection) {
    conn.execute(
        "INSERT INTO aave_v3_markets (id, chain_id, name, active, last_update_block, \
         last_update_block_hash, cursor_origin) VALUES (?1, 1, 'other', 1, 50, ?2, 'continuous')",
        params![OTHER, rendered(hash_at(50))],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO aave_v3_users (id, market_id, address, e_mode, gho_discount, \
         stk_aave_balance, isolation_mode_collateral_asset_id, isolation_mode_debt) \
         VALUES (2, 2, '0x00000000000000000000000000000000000000b2', 3, 0, NULL, NULL, '0')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO aave_v3_continuous_cursor (market_id, block_number, block_hash) \
         VALUES (?1, 50, ?2)",
        params![OTHER, rendered(hash_at(50))],
    )
    .unwrap();
}

struct Fixture {
    path: PathBuf,
    conn: Connection,
    _dir: TempDir,
}

impl Fixture {
    /// A continuous market whose retained evidence is one checkpoint at
    /// `checkpoint` and linked frames through `branch`, with `deltas_per_frame`
    /// deltas each.
    fn new(checkpoint: u64, branch: u64, finalized: u64, deltas_per_frame: usize) -> Self {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("recovery.db");
        crate::create_new_database(&path).unwrap();
        let conn = row(&path);
        conn.execute(
            "INSERT INTO aave_v3_markets (id, chain_id, name, active, last_update_block, \
             last_update_block_hash, cursor_origin, continuous_eligibility, \
             continuous_observed_finalized, continuous_observed_at_ms) \
             VALUES (?1, 1, 'market', 1, ?2, ?3, 'continuous', 'eligible', ?4, ?5)",
            params![
                MARKET,
                height(checkpoint),
                rendered(hash_at(checkpoint)),
                height(finalized),
                OBSERVED_MS
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO aave_v3_continuous_cursor (market_id, block_number, block_hash) \
             VALUES (?1, ?2, ?3)",
            params![MARKET, height(checkpoint), rendered(hash_at(checkpoint))],
        )
        .unwrap();
        seed_children(&conn);
        seed_other_market(&conn);
        let metadata = CheckpointMetadata::new(
            MARKET,
            checkpoint,
            hash_at(checkpoint),
            AAVE_MARKET_CHECKPOINT_VERSION,
        )
        .unwrap();
        let record = capture_market_checkpoint(&conn, &metadata).unwrap();
        let (market, number, hash, version, payload) = record.to_columns();
        conn.execute(
            "INSERT INTO aave_v3_continuous_checkpoints \
             (market_id, block_number, block_hash, encoding_version, checkpoint_payload) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![market, number, hash, version, payload],
        )
        .unwrap();
        for at in (checkpoint + 1)..=branch {
            Self::seed_frame(&conn, at, deltas_per_frame);
        }
        conn.execute(
            "UPDATE aave_v3_continuous_cursor SET block_number = ?2, block_hash = ?3 \
             WHERE market_id = ?1",
            params![MARKET, height(branch), rendered(hash_at(branch))],
        )
        .unwrap();
        conn.execute(
            "UPDATE aave_v3_markets SET last_update_block = ?2, last_update_block_hash = ?3 \
             WHERE id = ?1",
            params![MARKET, height(branch), rendered(hash_at(branch))],
        )
        .unwrap();
        conn.execute("UPDATE aave_v3_users SET e_mode = 7 WHERE id = 1", [])
            .unwrap();
        Self {
            path,
            conn,
            _dir: dir,
        }
    }

    fn seed_frame(conn: &Connection, at: u64, deltas_per_frame: usize) {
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
        for sequence in 0..deltas_per_frame {
            conn.execute(
                "INSERT INTO aave_v3_continuous_deltas \
                 (market_id, frame_hash, delta_sequence, encoding_version, delta_encoding) \
                 VALUES (?1, ?2, ?3, 'recovery/v1', ?4)",
                params![
                    MARKET,
                    rendered(hash_at(at)),
                    i64::try_from(sequence).unwrap(),
                    format!("delta/{at}/{sequence}")
                ],
            )
            .unwrap();
        }
    }

    /// A newer retained checkpoint above the recovery ancestor, copied from the
    /// base payload: the reaper retains one such row and a recovery abandons it.
    fn seed_newer_checkpoint(&self, at: u64) {
        let payload: String = self
            .conn
            .query_row(
                "SELECT checkpoint_payload FROM aave_v3_continuous_checkpoints WHERE market_id = ?1",
                params![MARKET],
                |row| row.get(0),
            )
            .unwrap();
        self.conn
            .execute(
                "INSERT INTO aave_v3_continuous_checkpoints \
                 (market_id, block_number, block_hash, encoding_version, checkpoint_payload) \
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    MARKET,
                    height(at),
                    rendered(hash_at(at)),
                    AAVE_MARKET_CHECKPOINT_VERSION,
                    payload
                ],
            )
            .unwrap();
    }

    fn branch(&self) -> BranchCursor {
        let (branch, hash): (i64, String) = self
            .conn
            .query_row(
                "SELECT block_number, block_hash FROM aave_v3_continuous_cursor \
                 WHERE market_id = ?1",
                params![MARKET],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        BranchCursor::from_columns(MARKET, branch, &hash).unwrap()
    }

    fn observation(&self, finalized: u64) -> Observation {
        Observation::finalized_at(OBSERVED_MS, height(self.branch().height()), finalized)
    }

    fn input(&self, segment: CanonicalSegment, finalized: u64) -> RecoveryInput {
        RecoveryInput::new(self.observation(finalized), segment, self.branch()).unwrap()
    }
}

/// The production startup classification over the fixture's own evidence.
fn started<'db>(
    handle: &'db AaveUpdaterDb<'db>,
    fixture: &Fixture,
    finalized: u64,
) -> ContinuousWriter<'db> {
    let registry = RunRegistry::new(&fixture.path).unwrap();
    let guard = ProjectionWriterGuard::acquire(&fixture.path, &[market(&fixture.path)]).unwrap();
    let starting = StartingWriter::acquire(handle, &registry, guard, &request()).unwrap();
    let startup = StartupObservation::new(
        fixture.observation(finalized),
        anchor(finalized),
        ResumeVerdict::Canonical,
    )
    .unwrap();
    let StartupOutcome::Continuous(writer) = starting.start(startup, NOW_MS).unwrap() else {
        panic!("the fixture's continuous evidence proves its branch");
    };
    writer
}

/// A writer that has observed the noncanonical branch and sits in `Recovering`.
fn recovering<'db>(
    handle: &'db AaveUpdaterDb<'db>,
    fixture: &Fixture,
    finalized: u64,
) -> ContinuousWriter<'db> {
    let mut writer = started(handle, fixture, finalized);
    let head = height(fixture.branch().height());
    let canonical = ObservationRound::Canonical(
        CanonicalRound::new(Observation::finalized_at(NOW_MS, head, finalized), head).unwrap(),
    );
    writer.advance(canonical, NOW_MS).unwrap();
    writer
        .advance(ObservationRound::Noncanonical, NOW_MS)
        .unwrap();
    assert_eq!(writer.driver().lifecycle(), Lifecycle::Recovering);
    writer
}

fn restore_only(recovery: &ContinuousRecoveryApply<'_, '_>) -> Result<Vec<usize>, CheckpointError> {
    recovery.restore()?;
    Ok(recovery
        .frames()
        .iter()
        .map(|frame| frame.deltas().len())
        .collect())
}

const TABLES: [&str; 11] = [
    "aave_v3_markets",
    "aave_v3_continuous_cursor",
    "aave_v3_continuous_frames",
    "aave_v3_continuous_deltas",
    "aave_v3_continuous_checkpoints",
    "updater_run_registry",
    "aave_v3_assets",
    "aave_v3_users",
    "aave_v3_collateral_positions",
    "erc20_tokens",
    "aave_v3_asset_configs",
];

fn dump(conn: &Connection, table: &str) -> Vec<String> {
    let mut statement = conn.prepare(&format!("SELECT * FROM {table}")).unwrap();
    let columns = statement.column_count();
    let mut rows = statement.query([]).unwrap();
    let mut out = Vec::new();
    while let Some(row) = rows.next().unwrap() {
        let mut cells = Vec::with_capacity(columns);
        for index in 0..columns {
            let value = row.get_ref(index).unwrap();
            cells.push(format!("{value:?}"));
        }
        out.push(cells.join("|"));
    }
    out.sort();
    out
}

fn state(conn: &Connection) -> Vec<(String, Vec<String>)> {
    TABLES
        .iter()
        .map(|table| ((*table).to_string(), dump(conn, table)))
        .collect()
}

fn record(db: &Path) -> RunRecord {
    let conn = row(db);
    RunRegistry::new(db)
        .unwrap()
        .load(&conn, &market(db))
        .unwrap()
        .expect("a registry record")
}

fn coverage(fixture: &Fixture) -> bool {
    validate_recovery_chain(&fixture.conn, MARKET, fixture.branch()).is_ok()
}

fn evidence_counts(conn: &Connection) -> (i64, i64, i64) {
    let frames = conn
        .query_row(
            "SELECT COUNT(*) FROM aave_v3_continuous_frames WHERE market_id = ?1",
            params![MARKET],
            |row| row.get(0),
        )
        .unwrap();
    let deltas = conn
        .query_row(
            "SELECT COUNT(*) FROM aave_v3_continuous_deltas WHERE market_id = ?1",
            params![MARKET],
            |row| row.get(0),
        )
        .unwrap();
    let checkpoints = conn
        .query_row(
            "SELECT COUNT(*) FROM aave_v3_continuous_checkpoints WHERE market_id = ?1",
            params![MARKET],
            |row| row.get(0),
        )
        .unwrap();
    (frames, deltas, checkpoints)
}

#[test]
fn recovery_restores_the_base_replays_to_the_deepest_ancestor_and_installs_the_branch() {
    let fixture = Fixture::new(10, 20, 15, 1);
    let handle = updater(&fixture.path);
    let mut writer = recovering(&handle, &fixture, 15);
    let branch = fixture.branch();

    let outcome = writer
        .recover(
            &fixture.input(segment_from(16, 22), 15),
            restore_only,
            NOW_MS + 10,
        )
        .unwrap();

    assert_eq!(outcome.branch().height(), 15);
    assert_eq!(outcome.branch().hash(), hash_at(15));
    assert_eq!(outcome.replayed_frames(), 5, "frames 11 through 15 replay");
    assert_eq!(outcome.replayed_deltas(), 5);
    assert_eq!(
        outcome.removed().frames(),
        5,
        "frames 16 through 20 are abandoned"
    );
    assert_eq!(outcome.removed().deltas(), 5);
    assert_eq!(writer.branch().height(), 15);
    assert_eq!(writer.driver().lifecycle(), Lifecycle::CatchingUp);
    assert_ne!(writer.branch(), branch);

    let conn = row(&fixture.path);
    let (frame_rows, delta_rows, checkpoint_rows) = evidence_counts(&conn);
    assert_eq!((frame_rows, delta_rows, checkpoint_rows), (5, 5, 1));
    assert_eq!(
        conn.query_row(
            "SELECT last_update_block, last_update_block_hash, cursor_origin \
             FROM aave_v3_markets WHERE id = ?1",
            params![MARKET],
            |row| Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?
            )),
        )
        .unwrap(),
        (15, rendered(hash_at(15)), "continuous".to_string())
    );
    let restored: i64 = conn
        .query_row("SELECT e_mode FROM aave_v3_users WHERE id = 1", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(restored, 0, "the checkpoint restored the user's row");
    let unrelated: (i64, i64) = conn
        .query_row(
            "SELECT u.e_mode, m.last_update_block FROM aave_v3_users u \
             JOIN aave_v3_markets m ON m.id = u.market_id WHERE u.id = 2",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(unrelated, (3, 50), "another market's rows are untouched");
    assert!(coverage(&fixture));

    let persisted = record(&fixture.path);
    assert_eq!(persisted.lifecycle, Lifecycle::CatchingUp);
    assert_eq!(persisted.cursor, Some(15));
    assert_eq!(persisted.cursor_hash, Some(rendered(hash_at(15))));
    assert_eq!(persisted.cursor_origin, Some(CursorOrigin::Continuous));
    assert_eq!(persisted.observed_finalized, Some(15));
    assert_eq!(persisted.observed_head, Some(20));
    assert_eq!(persisted.heartbeat_at_ms, Some(NOW_MS + 10));
    assert!(persisted.evidence.rows.is_some());
}

#[test]
fn a_deeper_frame_that_matches_the_segment_moves_the_ancestor_forward() {
    let fixture = Fixture::new(10, 20, 15, 1);
    let handle = updater(&fixture.path);
    let mut writer = recovering(&handle, &fixture, 15);

    let mut anchors: Vec<ChainAnchor> = Vec::new();
    for number in 16..=22 {
        let hash = if number <= 18 {
            hash_at(number)
        } else {
            segment_hash(number)
        };
        let parent = anchors
            .last()
            .map_or_else(|| hash_at(15), ChainAnchor::hash);
        anchors.push(ChainAnchor::new(CHAIN, number, hash, parent).unwrap());
    }
    let segment = CanonicalSegment::new(anchors).unwrap();

    let outcome = writer
        .recover(&fixture.input(segment, 15), restore_only, NOW_MS)
        .unwrap();
    assert_eq!(outcome.branch().height(), 18);
    assert_eq!(outcome.replayed_frames(), 8, "frames 11 through 18 replay");
    assert_eq!(
        outcome.removed().frames(),
        2,
        "frames 19 and 20 are abandoned"
    );
    assert_eq!(writer.branch().height(), 18);
    assert!(coverage(&fixture));
}

#[test]
fn an_empty_block_ancestor_and_multiple_deltas_per_frame_replay_in_exact_order() {
    let fixture = Fixture::new(10, 20, 15, 2);
    fixture
        .conn
        .execute(
            "DELETE FROM aave_v3_continuous_deltas WHERE market_id = ?1 AND frame_hash = ?2",
            params![MARKET, rendered(hash_at(15))],
        )
        .unwrap();
    let handle = updater(&fixture.path);
    let mut writer = recovering(&handle, &fixture, 15);
    let outcome = writer
        .recover(
            &fixture.input(segment_from(16, 22), 15),
            restore_only,
            NOW_MS,
        )
        .unwrap();
    assert_eq!(outcome.replayed_frames(), 5);
    assert_eq!(
        outcome.replayed_deltas(),
        8,
        "the empty frame contributes no delta; the other four frames carry two each"
    );
    assert_eq!(outcome.removed().frames(), 5);
    assert_eq!(writer.branch().height(), 15);
}

#[test]
fn a_checkpoint_at_the_ancestor_recovers_without_frames() {
    let fixture = Fixture::new(15, 20, 15, 1);
    let handle = updater(&fixture.path);
    let mut writer = recovering(&handle, &fixture, 15);

    let outcome = writer
        .recover(
            &fixture.input(segment_from(16, 18), 15),
            restore_only,
            NOW_MS,
        )
        .unwrap();
    assert_eq!(outcome.branch().height(), 15);
    assert_eq!(outcome.replayed_frames(), 0, "the base is the ancestor");
    assert_eq!(outcome.replayed_deltas(), 0);
    assert_eq!(outcome.removed().frames(), 5);
    assert_eq!(writer.branch().height(), 15);
    assert!(coverage(&fixture));
}

#[test]
fn a_replacement_reaching_finality_is_reset_required_and_writes_nothing() {
    let fixture = Fixture::new(10, 20, 15, 1);
    let handle = updater(&fixture.path);
    let mut writer = recovering(&handle, &fixture, 15);
    let before = state(&fixture.conn);
    let branch = writer.branch();

    let error = writer
        .recover(
            &fixture.input(segment_from(15, 20), 15),
            restore_only,
            NOW_MS,
        )
        .unwrap_err();
    assert!(
        matches!(
            error,
            RecoveryError::ResetRequired(ResetRequired::FinalizedBoundary {
                finalized: 15,
                replaced: 15
            })
        ),
        "{error:?}"
    );
    assert_eq!(state(&fixture.conn), before);
    assert_eq!(writer.branch(), branch);
    assert_eq!(writer.driver().lifecycle(), Lifecycle::Recovering);
}

#[test]
fn a_segment_with_no_canonical_retained_position_is_reset_required() {
    let fixture = Fixture::new(10, 20, 9, 1);
    let handle = updater(&fixture.path);
    let mut writer = recovering(&handle, &fixture, 9);
    let before = state(&fixture.conn);

    let error = writer
        .recover(
            &fixture.input(segment_from(10, 20), 9),
            restore_only,
            NOW_MS,
        )
        .unwrap_err();
    assert!(
        matches!(
            error,
            RecoveryError::ResetRequired(ResetRequired::NoCommonAncestor { .. })
        ),
        "{error:?}"
    );
    assert_eq!(state(&fixture.conn), before);
    assert_eq!(writer.driver().lifecycle(), Lifecycle::Recovering);
}

#[test]
fn a_malformed_segment_is_refused_before_planning() {
    let bad = ChainAnchor::new(CHAIN, 17, segment_hash(17), segment_hash(15)).unwrap();
    let error = CanonicalSegment::new(vec![anchor(16), bad]).unwrap_err();
    assert!(matches!(error, SegmentError::Unlinked { .. }), "{error:?}");
    assert!(matches!(
        CanonicalSegment::new(Vec::new()).unwrap_err(),
        SegmentError::Empty
    ));
}

#[test]
fn a_delta_gap_is_a_plan_refusal_and_writes_nothing() {
    let fixture = Fixture::new(10, 20, 15, 1);
    let handle = updater(&fixture.path);
    let mut writer = recovering(&handle, &fixture, 15);
    fixture
        .conn
        .execute(
            "UPDATE aave_v3_continuous_deltas SET delta_sequence = 3 \
             WHERE market_id = ?1 AND frame_hash = ?2",
            params![MARKET, rendered(hash_at(12))],
        )
        .unwrap();
    let before = state(&fixture.conn);

    let error = writer
        .recover(
            &fixture.input(segment_from(16, 20), 15),
            restore_only,
            NOW_MS,
        )
        .unwrap_err();
    assert!(
        matches!(
            error,
            RecoveryError::Plan(RecoveryPlanError::DeltaGap { height: 12, .. })
        ),
        "{error:?}"
    );
    assert_eq!(state(&fixture.conn), before);
}

#[test]
fn a_checkpoint_decode_fault_rolls_the_entire_recovery_back() {
    let fixture = Fixture::new(10, 20, 15, 1);
    fixture
        .conn
        .execute(
            "UPDATE aave_v3_continuous_checkpoints SET checkpoint_payload = '{}' \
             WHERE market_id = ?1",
            params![MARKET],
        )
        .unwrap();
    let handle = updater(&fixture.path);
    let mut writer = recovering(&handle, &fixture, 15);
    let before = state(&fixture.conn);
    let branch = writer.branch();

    let error = writer
        .recover(
            &fixture.input(segment_from(16, 20), 15),
            restore_only,
            NOW_MS,
        )
        .unwrap_err();
    assert!(matches!(error, RecoveryError::Apply(_)), "{error:?}");
    assert_eq!(state(&fixture.conn), before);
    assert_eq!(writer.branch(), branch);
    assert_eq!(writer.driver().lifecycle(), Lifecycle::Recovering);
    assert!(coverage(&fixture));
}

#[test]
fn an_apply_fault_rolls_the_restore_back() {
    let fixture = Fixture::new(10, 20, 15, 1);
    let handle = updater(&fixture.path);
    let mut writer = recovering(&handle, &fixture, 15);
    let before = state(&fixture.conn);

    let error = writer
        .recover(
            &fixture.input(segment_from(16, 20), 15),
            |recovery: &ContinuousRecoveryApply<'_, '_>| {
                recovery.restore().unwrap();
                Err::<(), &'static str>("apply refused")
            },
            NOW_MS,
        )
        .unwrap_err();
    assert!(
        matches!(error, RecoveryError::Apply("apply refused")),
        "{error:?}"
    );
    assert_eq!(
        state(&fixture.conn),
        before,
        "the restore rolled back with the apply"
    );
}

#[test]
fn each_abandoned_delete_and_cursor_or_status_fault_rolls_back_and_permits_a_retry() {
    let faults = [
        (
            "CREATE TRIGGER boom BEFORE DELETE ON aave_v3_continuous_deltas \
             BEGIN SELECT RAISE(ABORT, 'boom'); END;",
            false,
        ),
        (
            "CREATE TRIGGER boom BEFORE DELETE ON aave_v3_continuous_frames \
             BEGIN SELECT RAISE(ABORT, 'boom'); END;",
            false,
        ),
        (
            "CREATE TRIGGER boom BEFORE DELETE ON aave_v3_continuous_checkpoints \
             BEGIN SELECT RAISE(ABORT, 'boom'); END;",
            true,
        ),
        (
            "CREATE TRIGGER boom BEFORE UPDATE ON aave_v3_continuous_cursor \
             BEGIN SELECT RAISE(ABORT, 'boom'); END;",
            false,
        ),
        (
            "CREATE TRIGGER boom BEFORE INSERT ON updater_run_registry \
             BEGIN SELECT RAISE(ABORT, 'boom'); END;",
            false,
        ),
    ];
    for (trigger, newer_checkpoint) in faults {
        let fixture = Fixture::new(10, 20, 15, 1);
        if newer_checkpoint {
            fixture.seed_newer_checkpoint(18);
            let stored: i64 = fixture
                .conn
                .query_row(
                    "SELECT COUNT(*) FROM aave_v3_continuous_checkpoints WHERE market_id = ?1",
                    params![MARKET],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(
                stored, 2,
                "the newer checkpoint is retained beside the base"
            );
        }
        let handle = updater(&fixture.path);
        let mut writer = recovering(&handle, &fixture, 15);
        fixture.conn.execute_batch(trigger).unwrap();
        let before = state(&fixture.conn);
        let branch = writer.branch();

        let error = match writer.recover(
            &fixture.input(segment_from(16, 20), 15),
            restore_only,
            NOW_MS,
        ) {
            Ok(committed) => {
                panic!("{trigger}: recovery unexpectedly committed {committed:?}")
            }
            Err(error) => error,
        };
        assert!(
            matches!(error, RecoveryError::Abandoned(_) | RecoveryError::Sync(_)),
            "{trigger}: {error:?}"
        );
        assert_eq!(state(&fixture.conn), before, "{trigger}: nothing moved");
        assert_eq!(
            writer.branch(),
            branch,
            "{trigger}: the writer keeps its branch"
        );
        assert_eq!(writer.driver().lifecycle(), Lifecycle::Recovering);
        assert!(coverage(&fixture), "{trigger}: coverage survives");

        fixture.conn.execute_batch("DROP TRIGGER boom;").unwrap();
        let retried = writer
            .recover(
                &fixture.input(segment_from(16, 20), 15),
                restore_only,
                NOW_MS,
            )
            .unwrap();
        assert_eq!(
            retried.branch().height(),
            15,
            "{trigger}: the retry commits"
        );
        assert!(coverage(&fixture), "{trigger}: fresh coverage");
    }
}

#[test]
fn a_failed_writer_never_adopts_the_recovered_position() {
    let fixture = Fixture::new(10, 20, 15, 1);
    let handle = updater(&fixture.path);
    let mut writer = recovering(&handle, &fixture, 15);
    let before_market = (
        writer.cursor().height(),
        writer.cursor().hash(),
        writer.cursor().origin(),
    );
    let before_record = record(&fixture.path);

    let error = writer
        .recover(
            &fixture.input(segment_from(16, 20), 15),
            |_: &ContinuousRecoveryApply<'_, '_>| Err::<(), &'static str>("boom"),
            NOW_MS,
        )
        .unwrap_err();
    assert!(matches!(error, RecoveryError::Apply("boom")), "{error:?}");
    assert_eq!(
        (
            writer.cursor().height(),
            writer.cursor().hash(),
            writer.cursor().origin()
        ),
        before_market
    );
    assert_eq!(record(&fixture.path), before_record);
}

#[test]
fn an_unrecovering_writer_refuses_the_recovery() {
    let fixture = Fixture::new(10, 20, 15, 1);
    let handle = updater(&fixture.path);
    let mut writer = started(&handle, &fixture, 15);
    assert_eq!(writer.driver().lifecycle(), Lifecycle::Starting);
    let error = writer
        .recover(
            &fixture.input(segment_from(16, 20), 15),
            restore_only,
            NOW_MS,
        )
        .unwrap_err();
    assert!(
        matches!(error, RecoveryError::NotRecovering { .. }),
        "{error:?}"
    );
}

#[test]
fn the_checkpoint_snapshot_still_decodes_after_capture() {
    let fixture = Fixture::new(10, 20, 15, 1);
    let payload: String = fixture
        .conn
        .query_row(
            "SELECT checkpoint_payload FROM aave_v3_continuous_checkpoints WHERE market_id = ?1",
            params![MARKET],
            |row| row.get(0),
        )
        .unwrap();
    let snapshot = MarketCheckpointSnapshot::decode(&payload).unwrap();
    assert_eq!(snapshot.market_id(), MARKET);
    assert_eq!(snapshot.anchor_height(), 10);
}

#[test]
fn an_orphan_delta_is_a_typed_refusal_and_is_never_repaired() {
    let fixture = Fixture::new(10, 20, 15, 1);
    let handle = updater(&fixture.path);
    let mut writer = recovering(&handle, &fixture, 15);
    {
        // A frame removed behind the journal leaves its delta rows unowned: the
        // evidence is malformed, and no recovery may delete or replay it. The
        // raw connection carries no enforced foreign keys, exactly the shape a
        // legacy or hand-repaired database holds.
        let raw = Connection::open(&fixture.path).unwrap();
        raw.execute_batch("PRAGMA foreign_keys=OFF").unwrap();
        raw.execute(
            "DELETE FROM aave_v3_continuous_frames WHERE market_id = ?1 AND block_number = 12",
            params![MARKET],
        )
        .unwrap();
        let orphans: i64 = raw
            .query_row(
                "SELECT COUNT(*) FROM aave_v3_continuous_deltas WHERE market_id = ?1 AND frame_hash \
                 NOT IN (SELECT block_hash FROM aave_v3_continuous_frames WHERE market_id = ?1)",
                params![MARKET],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(orphans, 1, "the fixture holds one orphaned delta");
    }
    let before = state(&fixture.conn);
    let branch = writer.branch();

    let error = writer
        .recover(
            &fixture.input(segment_from(16, 20), 15),
            restore_only,
            NOW_MS,
        )
        .unwrap_err();
    assert!(
        matches!(
            error,
            RecoveryError::Plan(RecoveryPlanError::Coverage(
                CoverageError::DeltaOrphan { .. }
            ))
        ),
        "{error:?}"
    );
    assert_eq!(state(&fixture.conn), before, "the orphan was not repaired");
    assert_eq!(writer.branch(), branch);
    assert_eq!(writer.driver().lifecycle(), Lifecycle::Recovering);
}

/// The recovery input a caller states when the acquired segment's first anchor IS
/// the first replaced block.
fn mined(fixture: &Fixture, segment: CanonicalSegment, finalized: u64) -> RecoveryInput {
    fixture.input(segment, finalized)
}

/// The recovery input a canonical-header walk states: a linked segment from the
/// common ancestor through the observed head, and the first height the run
/// re-processes on the replacement branch.
fn walked(
    fixture: &Fixture,
    segment: CanonicalSegment,
    first_replaced: u64,
    finalized: u64,
) -> RecoveryInput {
    RecoveryInput::replacing(
        fixture.observation(finalized),
        segment,
        first_replaced,
        fixture.branch(),
    )
    .unwrap()
}

/// A one-anchor segment states the common ancestor alone: the observed head is
/// the ancestor itself, so the replay span ends there and every retained frame
/// above it is abandoned.
#[test]
fn a_one_anchor_segment_recovers_at_the_observed_head_below_the_old_branch() {
    let fixture = Fixture::new(10, 20, 10, 1);
    let handle = updater(&fixture.path);
    let mut writer = recovering(&handle, &fixture, 10);

    let segment = CanonicalSegment::new(vec![anchor(15)]).unwrap();
    let outcome = writer
        .recover(&walked(&fixture, segment, 16, 10), restore_only, NOW_MS)
        .unwrap();

    assert_eq!(outcome.branch().height(), 15);
    assert_eq!(outcome.replayed_frames(), 5, "frames 11 through 15 replay");
    assert_eq!(outcome.replayed_deltas(), 5);
    assert_eq!(
        outcome.removed().frames(),
        5,
        "the frames above the observed head are abandoned"
    );
    assert_eq!(writer.branch().height(), 15);
    assert!(coverage(&fixture));
}

/// The observed finalized watermark is a valid recovery base: a segment that
/// starts at the ancestor states its first anchor at the watermark, and the
/// first replaced height is the one above it.
#[test]
fn a_common_ancestor_at_the_finalized_watermark_is_a_valid_recovery_base() {
    let fixture = Fixture::new(15, 20, 15, 1);
    let handle = updater(&fixture.path);
    let mut writer = recovering(&handle, &fixture, 15);
    let before = state(&fixture.conn);

    let error = writer
        .recover(
            &mined(&fixture, segment_from(15, 18), 15),
            restore_only,
            NOW_MS,
        )
        .unwrap_err();
    assert!(
        matches!(
            error,
            RecoveryError::ResetRequired(ResetRequired::FinalizedBoundary {
                finalized: 15,
                replaced: 15
            })
        ),
        "a segment whose first replaced height IS the watermark still refuses: {error:?}"
    );
    assert_eq!(state(&fixture.conn), before);

    let segment = CanonicalSegment::new(vec![anchor(15)]).unwrap();
    let outcome = writer
        .recover(&walked(&fixture, segment, 16, 15), restore_only, NOW_MS)
        .unwrap();

    assert_eq!(
        outcome.branch().height(),
        15,
        "the watermark's own checkpoint is the recovered position"
    );
    assert_eq!(outcome.replayed_frames(), 0, "the base is the ancestor");
    assert_eq!(outcome.removed().frames(), 5);
    assert!(coverage(&fixture));
}

/// A segment that starts above the first replaced height proves nothing about the
/// position immediately below it, so the input refuses before any planning read.
#[test]
fn a_segment_starting_above_the_first_replaced_height_is_refused() {
    let fixture = Fixture::new(10, 20, 10, 1);
    let error = RecoveryInput::replacing(
        fixture.observation(10),
        segment_from(18, 20),
        16,
        fixture.branch(),
    )
    .unwrap_err();
    assert_eq!(
        error,
        RecoveryInputError::SegmentStart {
            first_replaced: 16,
            segment_first: 18
        }
    );
    assert!(RecoveryInput::replacing(
        fixture.observation(10),
        segment_from(16, 20),
        16,
        fixture.branch()
    )
    .is_ok());
}

/// A first replaced height above the block after the segment's head is refused:
/// no acquired anchor supports re-processing it, so the walk never selects an
/// ancestor the caller did not prove.
#[test]
fn a_first_replaced_height_above_the_segment_head_is_refused() {
    let fixture = Fixture::new(10, 20, 10, 1);
    let segment = CanonicalSegment::new(vec![anchor(15)]).unwrap();
    let error = RecoveryInput::replacing(
        fixture.observation(10),
        segment.clone(),
        17,
        fixture.branch(),
    )
    .unwrap_err();
    assert_eq!(
        error,
        RecoveryInputError::SegmentEnd {
            first_replaced: 17,
            segment_head: 15
        },
        "the walk may name only the block after the head it proved"
    );
    assert!(
        RecoveryInput::replacing(fixture.observation(10), segment, 16, fixture.branch()).is_ok(),
        "the block after the segment's head is the widest supported replacement"
    );
}

/// The read-only retained-anchor lookup states the market's own frames and
/// checkpoints inside the caller's window, deepest first, and never surfaces a
/// position below the floor the finality bound states.
#[test]
fn the_retained_anchor_lookup_states_one_descending_window() {
    let fixture = Fixture::new(10, 20, 10, 1);

    let window: Vec<u64> = crate::sync::retained_anchors_between(&fixture.conn, MARKET, 18, 12)
        .unwrap()
        .into_iter()
        .map(RetainedAnchor::height)
        .collect();
    assert_eq!(window, vec![18, 17, 16, 15, 14, 13, 12]);

    let floored = crate::sync::retained_anchors_between(&fixture.conn, MARKET, 12, 10).unwrap();
    assert_eq!(
        floored
            .iter()
            .copied()
            .map(RetainedAnchor::height)
            .collect::<Vec<_>>(),
        vec![12, 11, 10],
        "the checkpoint at the floor is a candidate, not a bound"
    );
    assert_eq!(
        floored[2].hash(),
        hash_at(10),
        "the deepest candidate is the checkpoint's identity"
    );

    assert!(
        crate::sync::retained_anchors_between(&fixture.conn, MARKET, 9, 9)
            .unwrap()
            .is_empty(),
        "a window below the retained evidence states nothing"
    );
    assert!(
        crate::sync::retained_anchors_between(&fixture.conn, MARKET, 9, 12)
            .unwrap()
            .is_empty(),
        "an inverted window states nothing"
    );
}
