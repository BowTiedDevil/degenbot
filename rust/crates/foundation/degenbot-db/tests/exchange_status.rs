//! Derived exchange status over `exchange_sync_status` and the probe-backed
//! pool status reader: discovery classification, liquidity summary, configured
//! never-run exchanges, orphan registry rows, and run health that ignores
//! inherited cursors.
#![expect(clippy::unwrap_used, clippy::panic)]

use std::path::{Path, PathBuf};

use rusqlite::{params, Connection};
use tempfile::TempDir;

use degenbot_db::sync::{
    DiagnosticWrite, FenceProbe, Health, Lifecycle, Mode, PreviewGuard, ProjectionId,
    ProjectionWriterGuard, RecordOrigin, RunOutcome, RunRegistry, RunStart, StartedRun,
    StatusUpdate, StopReason, TerminalDisposition, HEARTBEAT_STALE_MS,
};
use degenbot_db::{
    create_new_database, read_exchange_status, read_updater_status, DiscoveryState,
    ExchangeStatusEntry,
};

const FACTORY: &str = "0x1F98431c8aD98523631AE4a59f267346ea31F984";
const RUN_MS: i64 = 1_000;
const STOP_MS: i64 = 2_000;

fn database(dir: &Path) -> PathBuf {
    let path = dir.join("degenbot.db");
    create_new_database(&path).unwrap();
    path
}

fn conn(db: &Path) -> Connection {
    let connection = Connection::open(db).unwrap();
    connection.execute_batch("PRAGMA foreign_keys=ON;").unwrap();
    connection
}

fn hash(byte: u8) -> String {
    format!("0x{}", format!("{byte:02x}").repeat(32))
}

fn address(seed: u8) -> String {
    format!("0x{}", format!("{seed:02x}").repeat(20))
}

fn add_exchange(db: &Path, id: i64, chain_id: i64, name: &str, active: bool) {
    let connection = conn(db);
    connection
        .execute(
            "INSERT INTO exchanges (id, chain_id, name, active, factory) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![id, chain_id, name, active, FACTORY],
        )
        .unwrap();
    connection
        .execute(
            "INSERT OR IGNORE INTO erc20_tokens (id, chain, address, name, symbol, decimals) \
             VALUES (1, ?1, ?2, 'T0', 'T0', 18), (2, ?1, ?3, 'T1', 'T1', 18)",
            params![chain_id, address(1), address(2)],
        )
        .unwrap();
}

fn add_discovery(
    db: &Path,
    exchange_id: i64,
    from_genesis: bool,
    scanned: Option<(i64, u8, &str)>,
) {
    let connection = conn(db);
    match scanned {
        Some((block, hash_byte, origin)) => connection
            .execute(
                "INSERT INTO exchange_discovery_state \
                 (exchange_id, covered_from_genesis, scanned_block, scanned_hash, scanned_origin) \
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    exchange_id,
                    i64::from(from_genesis),
                    block,
                    hash(hash_byte),
                    origin
                ],
            )
            .unwrap(),
        None => connection
            .execute(
                "INSERT INTO exchange_discovery_state \
                 (exchange_id, covered_from_genesis, scanned_block, scanned_hash, scanned_origin) \
                 VALUES (?1, ?2, NULL, NULL, NULL)",
                params![exchange_id, i64::from(from_genesis)],
            )
            .unwrap(),
    };
}

#[expect(clippy::cast_sign_loss)]
fn add_pool(db: &Path, exchange_id: i64, chain_id: i64, pool_id: i64) {
    let connection = conn(db);
    connection
        .execute(
            "INSERT INTO pools (id, address, chain, kind, token0_id, token1_id, exchange_id) \
             VALUES (?1, ?2, ?3, 'uniswap_v3', 1, 2, ?4)",
            params![
                pool_id,
                address((pool_id % 200) as u8 + 10),
                chain_id,
                exchange_id
            ],
        )
        .unwrap();
}

#[expect(clippy::cast_sign_loss)]
fn add_managed_pool(db: &Path, exchange_id: i64, chain_id: i64, manager_id: i64, pool_id: i64) {
    let connection = conn(db);
    connection
        .execute(
            "INSERT INTO pool_managers (id, address, chain, kind, exchange_id) \
             VALUES (?1, ?2, ?3, 'uniswap_v4', ?4)",
            params![
                manager_id,
                address((manager_id % 200) as u8 + 60),
                chain_id,
                exchange_id
            ],
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO managed_pools (id, kind, manager_id) VALUES (?1, 'uniswap_v4', ?2)",
            params![pool_id, manager_id],
        )
        .unwrap();
}

fn add_cursor(
    db: &Path,
    subject_kind: &str,
    subject_id: i64,
    exchange_id: i64,
    state: &str,
    snapshot_block: Option<i64>,
    synced_through_block: Option<i64>,
) {
    let connection = conn(db);
    let snapshot_hash = snapshot_block.map(|_| hash(0xAA));
    let synced_hash = synced_through_block.map(|_| hash(0xBB));
    connection
        .execute(
            "INSERT INTO pool_sync_cursors \
             (subject_kind, subject_id, exchange_id, state, snapshot_block, snapshot_hash, \
              synced_through_block, synced_through_hash) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                subject_kind,
                subject_id,
                exchange_id,
                state,
                snapshot_block,
                snapshot_hash,
                synced_through_block,
                synced_hash
            ],
        )
        .unwrap();
}

fn request() -> RunStart {
    RunStart {
        mode: Mode::Continuous,
        target_spec: Some("latest".to_string()),
        family: Some("pool".to_string()),
        pending_action_resolved: false,
        now_ms: RUN_MS,
    }
}

fn projection(db: &Path, chain_id: i64, exchange_id: i64) -> ProjectionId {
    ProjectionId::pool_exchange(db, chain_id, exchange_id).unwrap()
}

fn live_run(db: &Path, chain_id: i64, exchange_id: i64) -> (StartedRun, ProjectionWriterGuard) {
    let projection = projection(db, chain_id, exchange_id);
    let guard = ProjectionWriterGuard::acquire(db, std::slice::from_ref(&projection)).unwrap();
    let mut connection = Connection::open(db).unwrap();
    let started = RunRegistry::new(db)
        .unwrap()
        .start(&mut connection, &guard, request())
        .unwrap();
    (started, guard)
}

fn stopped_run(db: &Path, chain_id: i64, exchange_id: i64, reason: StopReason) -> StartedRun {
    let (started, guard) = live_run(db, chain_id, exchange_id);
    let mut connection = Connection::open(db).unwrap();
    RunRegistry::new(db)
        .unwrap()
        .stop(
            &mut connection,
            &started,
            RunOutcome {
                reason,
                last_error: None,
            },
            STOP_MS,
        )
        .unwrap();
    drop(guard);
    started
}

fn entry(entries: &[ExchangeStatusEntry], exchange_id: i64) -> &ExchangeStatusEntry {
    entries
        .iter()
        .find(|entry| entry.exchange_id == exchange_id)
        .unwrap_or_else(|| panic!("exchange {exchange_id} missing from {entries:?}"))
}

#[test]
fn discovery_states_classify_scanned_claim_only_frontier_unavailable_and_never_scanned() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let chain = 111;
    for exchange_id in 1..=5 {
        add_exchange(&db, exchange_id, chain, &format!("dex_{exchange_id}"), true);
    }
    add_discovery(&db, 1, true, Some((100, 0x11, "genesis")));
    add_discovery(&db, 2, false, Some((200, 0x22, "windowed")));
    add_discovery(&db, 3, true, None);
    add_discovery(&db, 4, false, None);

    let snapshot = read_exchange_status(&db, chain, None, RUN_MS).unwrap();
    assert_eq!(snapshot.len(), 5);
    assert_eq!(snapshot.recorded(), 0);
    assert_eq!(snapshot.disposition(), None);

    let scanned_genesis = entry(snapshot.entries(), 1);
    assert_eq!(
        scanned_genesis
            .exchange_sync
            .as_ref()
            .unwrap()
            .discovery
            .state,
        DiscoveryState::Scanned
    );
    assert_eq!(
        scanned_genesis
            .exchange_sync
            .as_ref()
            .unwrap()
            .discovery
            .text(),
        "scanned through 100 (genesis, from genesis: yes)"
    );
    assert_eq!(
        scanned_genesis
            .exchange_sync
            .as_ref()
            .unwrap()
            .discovery
            .scanned_block,
        Some(100)
    );

    let scanned_windowed = entry(snapshot.entries(), 2);
    let discovery = &scanned_windowed.exchange_sync.as_ref().unwrap().discovery;
    assert_eq!(discovery.state, DiscoveryState::Scanned);
    assert!(!discovery.from_genesis);
    assert_eq!(
        discovery.text(),
        "scanned through 200 (windowed, from genesis: no)"
    );

    let claim_only = entry(snapshot.entries(), 3);
    let discovery = &claim_only.exchange_sync.as_ref().unwrap().discovery;
    assert_eq!(discovery.state, DiscoveryState::ClaimOnly);
    assert_eq!(discovery.state.as_str(), "claim_only");
    assert!(discovery.state_present);
    assert!(discovery.from_genesis);
    assert!(!discovery.scanned);
    assert_eq!(discovery.scanned_block, None);
    assert_eq!(discovery.scanned_hash, None);
    assert_eq!(discovery.origin, None);
    assert_eq!(
        discovery.text(),
        "from genesis: yes; scan frontier unavailable (claim retained)"
    );
    assert!(!discovery.text().contains("never scanned"));

    let frontier_unavailable = entry(snapshot.entries(), 4);
    let discovery = &frontier_unavailable
        .exchange_sync
        .as_ref()
        .unwrap()
        .discovery;
    assert_eq!(discovery.state, DiscoveryState::FrontierUnavailable);
    assert_eq!(discovery.state.as_str(), "frontier_unavailable");
    assert_eq!(
        discovery.text(),
        "from genesis: no; scan frontier unavailable"
    );

    let never_scanned = entry(snapshot.entries(), 5);
    let discovery = &never_scanned.exchange_sync.as_ref().unwrap().discovery;
    assert_eq!(discovery.state, DiscoveryState::NeverScanned);
    assert_eq!(discovery.state.as_str(), "never_scanned");
    assert!(!discovery.state_present);
    assert_eq!(discovery.text(), "never scanned");
}

#[test]
#[expect(clippy::too_many_lines)]
fn liquidity_summary_covers_states_cursorless_subjects_and_sticky_floors() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let chain = 222;
    for exchange_id in [10, 11, 12, 13, 14] {
        add_exchange(&db, exchange_id, chain, &format!("dex_{exchange_id}"), true);
    }

    // Exchange 10: ready + managed catching-up + a V2/V3 cursor-less subject.
    add_pool(&db, 10, chain, 1);
    add_cursor(&db, "pool", 1, 10, "ready", Some(50), Some(100));
    add_managed_pool(&db, 10, chain, 1, 1);
    add_cursor(
        &db,
        "managed_pool",
        1,
        10,
        "catching_up",
        Some(40),
        Some(90),
    );
    add_pool(&db, 10, chain, 2);

    // Exchange 11: resnapshot_required with retained coordinates.
    add_pool(&db, 11, chain, 3);
    add_cursor(
        &db,
        "pool",
        3,
        11,
        "resnapshot_required",
        Some(10),
        Some(20),
    );

    // Exchange 12: snapshotting with retained coordinates.
    add_pool(&db, 12, chain, 4);
    add_cursor(&db, "pool", 4, 12, "snapshotting", Some(30), Some(40));

    // Exchange 14: every subject live -> numeric floors.
    add_pool(&db, 14, chain, 5);
    add_cursor(&db, "pool", 5, 14, "ready", Some(50), Some(100));
    add_managed_pool(&db, 14, chain, 2, 2);
    add_cursor(
        &db,
        "managed_pool",
        2,
        14,
        "catching_up",
        Some(40),
        Some(90),
    );

    let snapshot = read_exchange_status(&db, chain, None, RUN_MS).unwrap();

    let mixed = entry(snapshot.entries(), 10)
        .exchange_sync
        .as_ref()
        .unwrap()
        .liquidity
        .clone();
    assert_eq!(mixed.total_pools, 3);
    assert_eq!(mixed.ready_pools, 1);
    assert_eq!(mixed.catching_up_pools, 1);
    assert_eq!(mixed.pending_pools, 1);
    assert_eq!(mixed.missing_cursor_pools, 1);
    assert_eq!(mixed.incomplete_pools, 2);
    assert_eq!(
        mixed.liquidity_coverage_floor, None,
        "a missing cursor poisons the floor"
    );
    assert_eq!(mixed.snapshot_floor, None);

    let resnapshot = entry(snapshot.entries(), 11)
        .exchange_sync
        .as_ref()
        .unwrap()
        .liquidity
        .clone();
    assert_eq!(resnapshot.total_pools, 1);
    assert_eq!(resnapshot.resnapshot_required_pools, 1);
    assert_eq!(resnapshot.incomplete_pools, 1);
    assert_eq!(resnapshot.liquidity_coverage_floor, None);
    assert_eq!(resnapshot.snapshot_floor, None);

    let snapshotting = entry(snapshot.entries(), 12)
        .exchange_sync
        .as_ref()
        .unwrap()
        .liquidity
        .clone();
    assert_eq!(snapshotting.total_pools, 1);
    assert_eq!(snapshotting.snapshotting_pools, 1);
    assert_eq!(snapshotting.incomplete_pools, 1);
    assert_eq!(snapshotting.liquidity_coverage_floor, None);
    assert_eq!(snapshotting.snapshot_floor, None);

    let empty = entry(snapshot.entries(), 13)
        .exchange_sync
        .as_ref()
        .unwrap()
        .liquidity
        .clone();
    assert_eq!(empty.total_pools, 0);
    assert_eq!(empty.incomplete_pools, 0);
    assert_eq!(empty.liquidity_coverage_floor, None);
    assert_eq!(empty.snapshot_floor, None);

    let live = entry(snapshot.entries(), 14)
        .exchange_sync
        .as_ref()
        .unwrap()
        .liquidity
        .clone();
    assert_eq!(live.total_pools, 2);
    assert_eq!(live.ready_pools, 1);
    assert_eq!(live.catching_up_pools, 1);
    assert_eq!(live.incomplete_pools, 1);
    assert_eq!(live.liquidity_coverage_floor, Some(90));
    assert_eq!(live.snapshot_floor, Some(40));
}

#[test]
fn configured_never_run_exchange_returns_real_discovery_liquidity_and_no_run() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let chain = 333;
    add_exchange(&db, 1, chain, "uniswap_v3", true);
    add_discovery(&db, 1, true, Some((100, 0x31, "genesis")));
    add_pool(&db, 1, chain, 1);
    add_cursor(&db, "pool", 1, 1, "ready", Some(90), Some(100));

    let snapshot = read_exchange_status(&db, chain, None, RUN_MS).unwrap();
    assert_eq!(
        snapshot.len(),
        1,
        "configured exchange appears exactly once"
    );
    let entry = entry(snapshot.entries(), 1);
    assert!(!entry.orphan);
    assert_eq!(entry.name.as_deref(), Some("uniswap_v3"));
    assert_eq!(entry.active, Some(true));
    assert_eq!(entry.record, None);
    assert_eq!(entry.health, Health::NotApplicable);
    let sync = entry.exchange_sync.as_ref().unwrap();
    assert_eq!(sync.discovery.state, DiscoveryState::Scanned);
    assert_eq!(sync.liquidity.total_pools, 1);
    assert_eq!(sync.liquidity.ready_pools, 1);
    assert_eq!(sync.liquidity.liquidity_coverage_floor, Some(100));
    assert_eq!(snapshot.disposition(), None);

    // The updater spine attaches the same view row to the configured entry.
    let spine = read_updater_status(&db, RUN_MS).unwrap();
    let status = spine
        .find(degenbot_db::sync::ProjectionFamily::PoolExchange {
            chain_id: chain,
            exchange_id: 1,
        })
        .unwrap();
    assert_eq!(
        status.exchange_sync().unwrap().discovery.state,
        DiscoveryState::Scanned
    );
    assert_eq!(status.record(), None);
    assert_eq!(status.health(), Health::NotApplicable);
}

#[test]
fn orphan_registry_records_remain_visible_with_preserved_run_and_worst_disposition() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let chain = 444;
    add_exchange(&db, 20, chain, "deleted_dex", true);
    add_exchange(&db, 21, chain, "deleted_dex_two", true);
    stopped_run(&db, chain, 20, StopReason::ResetRequired);
    let (_started, guard) = live_run(&db, chain, 21);
    let fence_path = projection(&db, chain, 21).lock_path();
    drop(guard);
    std::fs::remove_file(&fence_path).unwrap();

    // Delete the exchange configuration rows outside the view.
    let connection = conn(&db);
    connection
        .execute("DELETE FROM exchanges WHERE chain_id = ?1", params![chain])
        .unwrap();
    drop(connection);

    let snapshot = read_exchange_status(&db, chain, None, STOP_MS + 100).unwrap();
    assert_eq!(snapshot.len(), 2);

    let stopped = entry(snapshot.entries(), 20);
    assert!(stopped.orphan);
    assert_eq!(stopped.projection_key, "pool-exchange:444:20");
    assert_eq!(stopped.chain_id, 444);
    assert_eq!(stopped.exchange_id, 20);
    assert_eq!(stopped.name, None);
    assert_eq!(stopped.active, None);
    assert_eq!(stopped.exchange_sync, None);
    assert_eq!(
        stopped.record.as_ref().unwrap().stop_reason,
        Some(StopReason::ResetRequired)
    );
    assert_eq!(stopped.health, Health::NotApplicable);
    assert_eq!(
        stopped.supervisor_disposition(),
        Some(TerminalDisposition::InterventionRequired)
    );

    let active = entry(snapshot.entries(), 21);
    assert!(active.orphan);
    assert_eq!(active.exchange_sync, None);
    assert!(active.record.as_ref().unwrap().is_active());
    assert_eq!(active.fence, FenceProbe::Missing);
    assert_eq!(active.health, Health::Compromised);

    assert_eq!(
        snapshot.disposition(),
        Some(TerminalDisposition::InterventionRequired),
        "orphan registry entries contribute to the worst-disposition exit"
    );

    // A name filter never matches an orphan with no configured exchange row.
    let named = read_exchange_status(&db, chain, Some("deleted_dex"), STOP_MS + 100).unwrap();
    assert!(named.is_empty());

    // The supervision spine still reports both orphans after the config delete.
    let spine = read_updater_status(&db, STOP_MS + 100).unwrap();
    assert_eq!(spine.len(), 2);
    assert_eq!(
        spine.disposition(),
        Some(TerminalDisposition::InterventionRequired)
    );
}

fn assert_health_stays_live_without_cursor_lag(
    db: &Path,
    chain: i64,
    exchange_id: i64,
    started: &StartedRun,
    guard: ProjectionWriterGuard,
) {
    let mut connection = Connection::open(db).unwrap();
    RunRegistry::new(db)
        .unwrap()
        .record_status(
            &mut connection,
            started,
            StatusUpdate {
                cursor: Some(1),
                observed_head: Some(10_000),
                ..StatusUpdate::default()
            },
            RUN_MS + 100,
        )
        .unwrap();
    drop(connection);
    let snapshot = read_exchange_status(db, chain, None, RUN_MS + 200).unwrap();
    let entry = entry(snapshot.entries(), exchange_id);
    assert_eq!(
        entry.health,
        Health::Unknown,
        "a status read with no chain observation cannot certify liveness or cursor lag"
    );
    assert_eq!(entry.record.as_ref().unwrap().observed_head, Some(10_000));
    assert_eq!(entry.record.as_ref().unwrap().cursor, Some(1));
    drop(guard);
}

#[test]
#[expect(clippy::too_many_lines)]
fn pool_run_health_is_fence_and_heartbeat_based_and_never_cursor_lagging() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let chain = 555;
    for exchange_id in 30..=38 {
        add_exchange(&db, exchange_id, chain, &format!("dex_{exchange_id}"), true);
    }
    // A genuine liquidity floor below the run's observed head is reported only
    // in liquidity fields.
    add_pool(&db, 30, chain, 30);
    add_cursor(&db, "pool", 30, 30, "ready", Some(50), Some(50));

    // 30: active first Starting run with observed_head NULL, live fence:
    // liveness is not certifiable without an observed head.
    let (_started, guard) = live_run(&db, chain, 30);
    let entry_30 = entry(
        read_exchange_status(&db, chain, None, RUN_MS + 100)
            .unwrap()
            .entries(),
        30,
    )
    .clone();
    assert_eq!(entry_30.health, Health::Unknown);
    assert_eq!(
        entry_30.record.as_ref().unwrap().lifecycle,
        Lifecycle::Starting
    );
    assert_eq!(entry_30.record.as_ref().unwrap().observed_head, None);
    assert_eq!(entry_30.heartbeat_age_ms, Some(100));
    assert_eq!(
        entry_30
            .exchange_sync
            .as_ref()
            .unwrap()
            .liquidity
            .liquidity_coverage_floor,
        Some(50)
    );
    drop(guard);

    // 31: stale inherited registry cursor with observed head still live.
    let (started_31, guard_31) = live_run(&db, chain, 31);
    assert_health_stays_live_without_cursor_lag(&db, chain, 31, &started_31, guard_31);

    // 32: NULL registry cursor cannot certify liveness.
    let (_started_32, guard_32) = live_run(&db, chain, 32);
    let entry_32 = entry(
        read_exchange_status(&db, chain, None, RUN_MS + 100)
            .unwrap()
            .entries(),
        32,
    )
    .clone();
    assert_eq!(entry_32.record.as_ref().unwrap().cursor, None);
    assert_eq!(entry_32.health, Health::Unknown);
    drop(guard_32);

    // 33: absent heartbeat -> Stale with no heartbeat age.
    let (_started_33, guard_33) = live_run(&db, chain, 33);
    conn(&db)
        .execute(
            "UPDATE updater_run_registry SET heartbeat_at_ms = NULL \
             WHERE projection_key = 'pool-exchange:555:33'",
            [],
        )
        .unwrap();
    let entry_33 = entry(
        read_exchange_status(&db, chain, None, RUN_MS + 100)
            .unwrap()
            .entries(),
        33,
    )
    .clone();
    assert_eq!(entry_33.health, Health::Stale);
    assert_eq!(entry_33.heartbeat_age_ms, None);
    assert!(matches!(entry_33.fence, FenceProbe::Held(_)));
    drop(guard_33);

    // 34: stale heartbeat -> Stale.
    let (_started_34, guard_34) = live_run(&db, chain, 34);
    conn(&db)
        .execute(
            "UPDATE updater_run_registry SET heartbeat_at_ms = ?1 \
             WHERE projection_key = 'pool-exchange:555:34'",
            params![RUN_MS - HEARTBEAT_STALE_MS - 1],
        )
        .unwrap();
    let entry_34 = entry(
        read_exchange_status(&db, chain, None, RUN_MS + 10)
            .unwrap()
            .entries(),
        34,
    )
    .clone();
    assert_eq!(entry_34.health, Health::Stale);
    assert!(entry_34.heartbeat_age_ms.unwrap() > HEARTBEAT_STALE_MS);
    drop(guard_34);

    // 35: missing fence under an active record -> Compromised.
    let (_started_35, guard_35) = live_run(&db, chain, 35);
    drop(guard_35);
    std::fs::remove_file(projection(&db, chain, 35).lock_path()).unwrap();
    let entry_35 = entry(
        read_exchange_status(&db, chain, None, RUN_MS + 100)
            .unwrap()
            .entries(),
        35,
    )
    .clone();
    assert_eq!(entry_35.fence, FenceProbe::Missing);
    assert_eq!(entry_35.health, Health::Compromised);

    // 36: free fence under an active record -> Stale.
    let (_started_36, guard_36) = live_run(&db, chain, 36);
    drop(guard_36);
    let entry_36 = entry(
        read_exchange_status(&db, chain, None, RUN_MS + 100)
            .unwrap()
            .entries(),
        36,
    )
    .clone();
    assert_eq!(entry_36.health, Health::Stale);
    assert!(matches!(entry_36.fence, FenceProbe::Free(_)));

    // 37: inode-replaced fence -> Compromised.
    let (_started_37, guard_37) = live_run(&db, chain, 37);
    let fence_37 = projection(&db, chain, 37).lock_path();
    let held = std::fs::File::open(&fence_37).unwrap();
    std::fs::remove_file(&fence_37).unwrap();
    std::fs::write(&fence_37, b"").unwrap();
    drop(held);
    drop(guard_37);
    let entry_37 = entry(
        read_exchange_status(&db, chain, None, RUN_MS + 100)
            .unwrap()
            .entries(),
        37,
    )
    .clone();
    assert!(matches!(entry_37.fence, FenceProbe::Free(_)));
    assert_eq!(entry_37.health, Health::Compromised);

    // 38: stopped/failed terminal row is not applicable; diagnostic is not
    // applicable too.
    stopped_run(&db, chain, 38, StopReason::TargetComplete);
    let entry_38 = entry(
        read_exchange_status(&db, chain, None, RUN_MS + 100)
            .unwrap()
            .entries(),
        38,
    )
    .clone();
    assert!(!entry_38.record.as_ref().unwrap().is_active());
    assert_eq!(entry_38.health, Health::NotApplicable);

    let projection_38 = projection(&db, chain, 38);
    let mut connection = Connection::open(&db).unwrap();
    let preview = PreviewGuard::acquire(&db, std::slice::from_ref(&projection_38)).unwrap();
    RunRegistry::new(&db)
        .unwrap()
        .record_diagnostic(
            &mut connection,
            &preview,
            DiagnosticWrite {
                projection: projection_38,
                expected_version: Some(entry_38.record.as_ref().unwrap().record_version),
                reason: StopReason::FinalizedUnsupported,
                target_spec: "latest".to_string(),
                family: "pool".to_string(),
                last_error: Some("diagnostic".to_string()),
                now_ms: STOP_MS + 1_000,
            },
        )
        .unwrap();
    drop(preview);
    let entry_diag = entry(
        read_exchange_status(&db, chain, None, STOP_MS + 1_100)
            .unwrap()
            .entries(),
        38,
    )
    .clone();
    assert_eq!(
        entry_diag.record.as_ref().unwrap().origin,
        RecordOrigin::Diagnostic
    );
    assert_eq!(entry_diag.record.as_ref().unwrap().run_id, None);
    assert_eq!(entry_diag.health, Health::NotApplicable);
}
