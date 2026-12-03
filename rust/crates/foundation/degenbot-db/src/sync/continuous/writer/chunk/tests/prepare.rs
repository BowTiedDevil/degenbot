//! Acceptance for the continuous run's preparation window: the typed seed and
//! verification work a chunk's read side needs, committed in its own short
//! transaction, with neither cursor and no recovery evidence moved.

#![expect(clippy::unwrap_used, clippy::expect_used)]

use std::cell::Cell;

use rusqlite::Connection;
use tempfile::TempDir;

use super::{
    at, continuous, delta, digest, evidence, fixture, follow, frame, record, row, updater, users,
    CURSOR, MARKET, NOW_MS,
};
use crate::schema::ScaledTokenPosition;
use crate::sync::backfill::{AavePreparation, AavePreparationTx, BackfillPreparationError};
use crate::sync::error::SyncError;
use crate::sync::registry::RunRegistry;
use crate::sync::ReserveIdentity;
use crate::DbError;

const CHAIN: i64 = 1;

/// Everything a preparation may never move: the market row, the run registry,
/// both cursors, and every recovery-evidence row.
fn progress(conn: &Connection) -> String {
    [
        digest(conn, "SELECT * FROM aave_v3_markets ORDER BY id"),
        digest(
            conn,
            "SELECT * FROM updater_run_registry ORDER BY projection_key",
        ),
        digest(
            conn,
            "SELECT * FROM aave_v3_continuous_cursor ORDER BY market_id",
        ),
        digest(
            conn,
            "SELECT * FROM aave_v3_continuous_frames ORDER BY market_id, block_number",
        ),
        digest(
            conn,
            "SELECT * FROM aave_v3_continuous_deltas ORDER BY market_id, frame_hash, delta_sequence",
        ),
        digest(
            conn,
            "SELECT * FROM aave_v3_continuous_checkpoints ORDER BY market_id, block_number",
        ),
    ]
    .join("\n")
}

fn count(conn: &Connection, table: &str) -> i64 {
    conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
        row.get(0)
    })
    .unwrap()
}

/// What the seed's own window read back after interning: the typed rows a chunk
/// resolution consumes, answered from the preparation's transaction.
#[derive(Debug, PartialEq, Eq)]
struct SeedRead {
    assets: usize,
    users: usize,
    collateral_positions: usize,
    contracts: usize,
}

/// One seed-shaped preparation: a reserve's three token rows and asset row, the
/// demanded user and its collateral position, and the bootstrap's resolved role —
/// then the reads that prove those rows are visible inside the same window.
fn seed_preparation(prepare: &AavePreparationTx<'_>) -> Result<SeedRead, DbError> {
    let underlying = prepare.intern_erc20_token(CHAIN, "0xunderlying", None, None, None)?;
    let a_token = prepare.intern_erc20_token(CHAIN, "0xatoken", None, None, None)?;
    let v_token = prepare.intern_erc20_token(CHAIN, "0xvtoken", None, None, None)?;
    let asset = prepare.intern_reserve(ReserveIdentity {
        market_id: MARKET,
        underlying_id: underlying,
        a_token_id: a_token,
        a_token_revision: 1,
        v_token_id: v_token,
        v_token_revision: 1,
        gho_link_token_id: None,
    })?;
    let user = prepare.intern_user(MARKET, "0xuser")?;
    prepare.intern_position(ScaledTokenPosition::Collateral, user, asset)?;
    prepare.intern_contract_role(MARKET, "POOL", "0xpool", Some(11))?;
    let demanded = ["0xuser".to_string()];
    Ok(SeedRead {
        assets: prepare.asset_rows(MARKET)?.len(),
        users: prepare.user_rows(MARKET, &demanded)?.len(),
        collateral_positions: prepare
            .position_rows(MARKET, ScaledTokenPosition::Collateral, &demanded)?
            .len(),
        contracts: prepare.contract_roles(MARKET)?.len(),
    })
}

#[test]
fn a_continuous_preparation_interns_typed_rows_and_moves_no_cursor_or_evidence() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = continuous(&handle, &registry, &db, NOW_MS);
    follow(&mut writer);
    let before = progress(&conn);
    let before_record = record(&db);

    let read = writer
        .prepare(seed_preparation)
        .expect("the seed preparation commits");

    assert_eq!(
        read,
        SeedRead {
            assets: 1,
            users: 1,
            collateral_positions: 1,
            contracts: 1,
        },
        "the window's own reads see every row the same window interned"
    );

    let observer = row(&db);
    assert_eq!(
        count(&observer, "erc20_tokens"),
        3,
        "the reserve's token identities committed before the phase returned"
    );
    assert_eq!(count(&observer, "aave_v3_assets"), 1);
    assert_eq!(count(&observer, "aave_v3_collateral_positions"), 1);
    assert_eq!(count(&observer, "aave_v3_contracts"), 1);
    assert_eq!(users(&observer).len(), 1);

    assert_eq!(
        progress(&conn),
        before,
        "a preparation advances neither the branch cursor nor the numeric mirror, and writes no evidence"
    );
    let after_record = record(&db);
    assert_eq!(
        after_record.record_version, before_record.record_version,
        "a preparation writes no registry record"
    );
    assert_eq!(after_record.evidence.rows, before_record.evidence.rows);
    assert_eq!(
        writer.branch(),
        at(CURSOR),
        "the writer still holds the branch its next chunk extends"
    );
}

#[test]
fn a_refused_continuous_preparation_rolls_back_every_identity_it_interned() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = continuous(&handle, &registry, &db, NOW_MS);
    follow(&mut writer);
    let before = progress(&conn);

    let error = writer
        .prepare(|prepare| {
            seed_preparation(prepare)?;
            Err::<SeedRead, DbError>(DbError::Decode(
                "the seed refused after its interning".to_string(),
            ))
        })
        .unwrap_err();

    assert!(
        matches!(error, BackfillPreparationError::Prepare(DbError::Decode(_))),
        "the seed's own failure is the body's, got {error:?}"
    );
    assert_eq!(
        count(&conn, "erc20_tokens"),
        0,
        "the interned tokens roll back"
    );
    assert_eq!(count(&conn, "aave_v3_assets"), 0);
    assert_eq!(count(&conn, "aave_v3_collateral_positions"), 0);
    assert_eq!(
        count(&conn, "aave_v3_contracts"),
        0,
        "the resolved role rolls back too"
    );
    assert_eq!(users(&conn).len(), 0);
    assert_eq!(progress(&conn), before);
}

#[test]
fn a_fence_replaced_during_a_continuous_preparation_rolls_back_its_interning() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = continuous(&handle, &registry, &db, NOW_MS);
    follow(&mut writer);
    let before = progress(&conn);

    let error = writer
        .prepare(|prepare| {
            seed_preparation(prepare)?;
            let path = super::market(&db).lock_path();
            std::fs::remove_file(&path).unwrap();
            std::fs::OpenOptions::new()
                .create(true)
                .truncate(true)
                .write(true)
                .open(&path)
                .unwrap();
            Ok::<SeedRead, DbError>(SeedRead {
                assets: 1,
                users: 1,
                collateral_positions: 1,
                contracts: 1,
            })
        })
        .unwrap_err();

    assert!(
        matches!(
            error,
            BackfillPreparationError::Sync(SyncError::FenceCompromised { .. })
        ),
        "a recreated fence is compromised, got {error:?}"
    );
    assert_eq!(
        count(&conn, "erc20_tokens"),
        0,
        "the fence refusal rolls the interning back"
    );
    assert_eq!(users(&conn).len(), 0);
    assert_eq!(progress(&conn), before);
}

#[test]
fn a_superseded_run_refuses_the_continuous_preparation_before_its_body_runs() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = continuous(&handle, &registry, &db, NOW_MS);
    follow(&mut writer);
    conn.execute(
        "UPDATE updater_run_registry SET run_id = 424242, writer_epoch = 424242 WHERE projection_key = 'aave-market:1'",
        [],
    )
    .unwrap();
    let before = progress(&conn);
    let ran = Cell::new(false);

    let error = writer
        .prepare(|_prepare| {
            ran.set(true);
            Ok::<SeedRead, DbError>(SeedRead {
                assets: 0,
                users: 0,
                collateral_positions: 0,
                contracts: 0,
            })
        })
        .unwrap_err();

    assert!(
        matches!(
            error,
            BackfillPreparationError::Sync(SyncError::StaleWriter { .. })
        ),
        "a superseded run is a stale writer, got {error:?}"
    );
    assert!(!ran.get(), "a stale preparation never runs its body");
    assert_eq!(progress(&conn), before);
}

#[test]
fn a_moved_branch_cursor_refuses_the_continuous_preparation_before_its_body_runs() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = continuous(&handle, &registry, &db, NOW_MS);
    follow(&mut writer);
    conn.execute(
        "UPDATE aave_v3_continuous_cursor SET block_number = 1_200, block_hash = ?1 WHERE market_id = ?2",
        rusqlite::params![super::rendered(super::hash_at(1_200)), MARKET],
    )
    .unwrap();
    let before = progress(&conn);
    let ran = Cell::new(false);

    let error = writer
        .prepare(|_prepare| {
            ran.set(true);
            Ok::<SeedRead, DbError>(SeedRead {
                assets: 0,
                users: 0,
                collateral_positions: 0,
                contracts: 0,
            })
        })
        .unwrap_err();

    assert!(
        matches!(
            error,
            BackfillPreparationError::Sync(SyncError::CursorMoved(ref moved))
                if moved.expected.height == Some(1_000) && moved.current.height == Some(1_200)
        ),
        "the branch cursor beside the mirror is proved too, got {error:?}"
    );
    assert!(!ran.get());
    assert_eq!(progress(&conn), before);
}

#[test]
fn a_moved_numeric_mirror_refuses_the_continuous_preparation_before_its_body_runs() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = continuous(&handle, &registry, &db, NOW_MS);
    follow(&mut writer);
    conn.execute(
        "UPDATE aave_v3_markets SET last_update_block = 1_200, last_update_block_hash = ?1 WHERE id = ?2",
        rusqlite::params![super::rendered(super::hash_at(1_200)), MARKET],
    )
    .unwrap();
    let before = progress(&conn);
    let ran = Cell::new(false);

    let error = writer
        .prepare(|_prepare| {
            ran.set(true);
            Ok::<SeedRead, DbError>(SeedRead {
                assets: 0,
                users: 0,
                collateral_positions: 0,
                contracts: 0,
            })
        })
        .unwrap_err();

    assert!(
        matches!(
            error,
            BackfillPreparationError::Sync(SyncError::CursorMoved(ref moved))
                if moved.expected.height == Some(1_000) && moved.current.height == Some(1_200)
        ),
        "a numeric mirror the branch no longer describes refuses the window, got {error:?}"
    );
    assert!(!ran.get());
    assert_eq!(progress(&conn), before);
}

#[test]
fn a_refused_preparation_leaves_the_writer_ready_to_commit_its_chunk() {
    let dir = TempDir::new().unwrap();
    let (db, _conn) = fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = continuous(&handle, &registry, &db, NOW_MS);
    follow(&mut writer);

    let error = writer
        .prepare(|_prepare| {
            Err::<SeedRead, DbError>(DbError::Decode("the seed refused".to_string()))
        })
        .unwrap_err();
    assert!(matches!(
        error,
        BackfillPreparationError::Prepare(DbError::Decode(_))
    ));

    let (committed, ()) = writer
        .chunk(evidence(
            at(CURSOR),
            frame(1_001),
            vec![delta("v1", "first")],
        ))
        .unwrap()
        .commit(|_apply| Ok(()), 5_000)
        .expect("the writer still holds its fence after a refused preparation")
        .committed()
        .unwrap();

    assert_eq!(committed.branch(), at(1_001));
    assert_eq!(writer.branch(), at(1_001));
    assert!(
        writer.prepare(seed_preparation).is_ok(),
        "a preparation between chunks is still admitted"
    );
}
