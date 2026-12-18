//! The coordinator run entry's acceptance suite: the behaviours the
//! cutover must keep truthful, driven through `run_exchange_sync` itself.
#![expect(
    clippy::unwrap_used,
    clippy::print_stdout,
    reason = "the B9-01 demonstration tests print the observed unreconciled identities and overshoot as their evidence"
)]

mod common;

use std::sync::atomic::AtomicBool;
use std::time::Duration;

use alloy::primitives::{Address, B256};
use common::bootstrap_node::{block_hash, StubNode, StubPool, StubState};
use degenbot_core::runtime::get_runtime;
use degenbot_db::fixture::FixtureDb;
use degenbot_db::sql_ledger::LedgerDb;
use degenbot_db::sync::{
    ClearAck, DeclaredClear, Lifecycle, Mode, PoolCoordinatorRun, ProjectionId,
    ProjectionWriterGuard, RecordedMode, RunRegistry, RunStart, StopReason, SyncError,
    TerminalDisposition,
};
use degenbot_db::PoolUpdaterDb;
use degenbot_pool_updater::{
    assemble_v2_run,
    chain_sync::{run_chain_sync, ChainSyncOutcome, ChainSyncPolicy},
    drive_assembled, run_exchange_forever, run_exchange_sync, run_exchanges_forever,
    run_exchanges_sync, CoordinatorError, CoordinatorRunError, CoordinatorRunReport, ExchangeSpec,
    PoolFamily, RunStop, V4SnapshotReadPlan,
};
use degenbot_rpc::provider::AlloyProvider;
use rusqlite::{params, Connection};
use tempfile::TempDir;

const CHAIN: i64 = 1;
const FACTORY: Address = Address::repeat_byte(0xf3);

fn pair() -> Address {
    Address::repeat_byte(0xb1)
}

/// A temp DB with one `uniswap_v2` exchange and one pair row (`pools.id` 1).
fn seeded_v2() -> (TempDir, std::path::PathBuf, i64) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("run-v2.db");
    let exchange_id = {
        let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let exchange = db
            .upsert_exchange(CHAIN, "uniswap_v2", FACTORY, None)
            .unwrap();
        let conn = db.lock();
        conn.execute(
            "INSERT INTO erc20_tokens (id, chain, address, name, symbol, decimals) \
             VALUES (1, ?1, ?2, 'T0', 'T0', 18), (2, ?1, ?3, 'T1', 'T1', 18)",
            params![
                CHAIN,
                Address::repeat_byte(0x01).to_checksum(None),
                Address::repeat_byte(0x02).to_checksum(None)
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO pools (id, address, chain, kind, token0_id, token1_id, exchange_id) \
             VALUES (1, ?1, ?2, 'uniswap_v2', 1, 2, ?3)",
            params![pair().to_checksum(None), CHAIN, exchange.id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO uniswap_v2_pools (pool_id, fee_token0, fee_token1, fee_denominator) \
             VALUES (1, 3, 3, 1000)",
            [],
        )
        .unwrap();
        exchange.id
    };
    (dir, path, exchange_id)
}

fn spec(exchange_id: i64) -> ExchangeSpec {
    ExchangeSpec {
        id: exchange_id,
        chain_id: CHAIN,
        name: String::from("uniswap_v2"),
        factory: FACTORY,
        family: PoolFamily::V2,
        event_topic: B256::ZERO,
        fee_denominator: 1_000,
        v2_fee_token: Some(3),
        rpc_fee_call: None,
    }
}

fn stub_pool() -> StubPool {
    StubPool {
        pool: pair(),
        token0: Address::repeat_byte(0x01),
        token1: Address::repeat_byte(0x02),
        factory: FACTORY,
        reserves: (1_000, 2_000, 1_700_000_100),
        solidly: None,
        ticks: vec![(-120, 20, -20), (120, 20, 20)],
        tick_spacing: 60,
        sqrt_price: 1_u128 << 96,
        v3_fee: Some(3_000),
    }
}

fn provider(stub: &StubNode) -> AlloyProvider {
    get_runtime()
        .block_on(AlloyProvider::new(&stub.url, 3))
        .unwrap()
}

fn plan() -> V4SnapshotReadPlan {
    V4SnapshotReadPlan::new(4, 1, 64, 8).unwrap()
}

fn coverages(path: &std::path::Path) -> Vec<(i64, Option<i64>, Option<i64>)> {
    let conn = Connection::open(path).unwrap();
    let mut statement = conn
        .prepare(
            "SELECT subject_id, snapshot_block, synced_through_block FROM pool_sync_cursors \
             WHERE subject_kind = 'pool' ORDER BY subject_id",
        )
        .unwrap();
    statement
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, Option<i64>>(1)?,
                row.get::<_, Option<i64>>(2)?,
            ))
        })
        .unwrap()
        .map(|row| row.unwrap())
        .collect()
}

/// 1 — a cancelled run is CANCELLED, never complete.
#[test]
fn a_cancelled_run_reports_cancelled_and_never_complete() {
    let (_dir, path, exchange_id) = seeded_v2();
    let mut state = StubState::new(CHAIN as u64, 88, vec![stub_pool()]);
    state.honor_log_address_filter = true;
    let stub = StubNode::spawn(state);
    let cancel = AtomicBool::new(true);
    {
        let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
        let report = run_exchange_sync(
            &updater,
            provider(&stub),
            &spec(exchange_id),
            None,
            &cancel,
            plan(),
        )
        .unwrap();
        assert_eq!(
            report.stop,
            RunStop::Cancelled,
            "an interrupted run says so"
        );
        assert!(
            !report.is_complete(),
            "an interrupted run is never complete"
        );
    }
}

/// 2 — V2 is COVERED, not skipped: the run drives the coordinator through the V2
/// adapter, commits a batch, and the reserve read was pinned at that batch's pin.
#[test]
#[expect(clippy::manual_contains, clippy::redundant_closure_for_method_calls)]
fn a_v2_run_covers_the_family_and_pins_its_reserve_read() {
    let (_dir, path, exchange_id) = seeded_v2();
    let mut state = StubState::new(CHAIN as u64, 88, vec![stub_pool()]);
    state.honor_log_address_filter = true;
    let stub = StubNode::spawn(state);
    let cancel = AtomicBool::new(false);
    {
        let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
        let report = run_exchange_sync(
            &updater,
            provider(&stub),
            &spec(exchange_id),
            None,
            &cancel,
            plan(),
        )
        .unwrap();
        assert!(
            !report.batches.is_empty(),
            "a V2 run commits a batch: {:?}",
            report.stop
        );
        assert_eq!(report.view.total(), 1, "the V2 pool is in the report");
        assert!(
            report.is_complete(),
            "the run reaches its target: {:?}",
            report.stop
        );
    }
    let pins = stub.state().call_pins.clone();
    assert!(
        pins.iter().any(|pin| *pin == Some(90)),
        "the V2 reserve read was pinned at the batch pin: {pins:?}"
    );
    assert!(
        pins.iter().all(|pin| pin.is_some()),
        "no V2 read bypassed the pinned lane: {pins:?}"
    );
    assert_eq!(
        coverages(&path),
        vec![(1, Some(90), Some(90))],
        "the pool snapshotted at the pin and covered it"
    );
}

/// A provisional target hash is not coordinate equality: a run driven toward a
/// synthetic target reaches it by block height and completes.
#[test]
fn a_provisional_target_hash_reaches_completeness_at_its_height() {
    let (_dir, path, exchange_id) = seeded_v2();
    let mut state = StubState::new(CHAIN as u64, 88, vec![stub_pool()]);
    state.honor_log_address_filter = true;
    let stub = StubNode::spawn(state);
    let cancel = AtomicBool::new(false);
    let plan_value = plan();
    let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
    let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
    let exchange_spec = spec(exchange_id);
    let (coordinator, mut context) = assemble_v2_run(
        &updater,
        provider(&stub),
        &exchange_spec,
        None,
        &plan_value,
        &cancel,
        degenbot_rpc::factory_enumeration::FactoryEnumerator::AllPairs,
    )
    .unwrap();
    context.target = Some(degenbot_db::sync::BlockCoordinate::new(
        90,
        B256::repeat_byte(0x01),
    ));
    let report = drive_assembled(coordinator, context).unwrap();
    assert_eq!(report.view.total(), 1);
    assert_eq!(
        report.stop,
        RunStop::Complete,
        "a provisional target hash must not prevent reaching its block"
    );
}

/// 3 — a ceiling is a TARGET: the pool reaches it through its own coverage and no
/// exchange-wide pin is written.
#[test]
fn a_ceiling_is_reached_per_pool_without_an_exchange_wide_pin() {
    let (_dir, path, exchange_id) = seeded_v2();
    let mut state = StubState::new(CHAIN as u64, 108, vec![stub_pool()]);
    state.honor_log_address_filter = true;
    let stub = StubNode::spawn(state);
    let cancel = AtomicBool::new(false);
    {
        let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
        let report = run_exchange_sync(
            &updater,
            provider(&stub),
            &spec(exchange_id),
            Some(100),
            &cancel,
            plan(),
        )
        .unwrap();
        assert!(
            report.is_complete(),
            "the ceiling is reached: {:?}",
            report.stop
        );
        assert_eq!(report.view.ready(), 1);
        assert!(
            report
                .view
                .min_synced_through()
                .is_some_and(|coverage| coverage.block_number() >= 100),
            "coverage reaches the ceiling: {:?}",
            report.view.min_synced_through()
        );
    }
}

fn coordinate(block: u64) -> degenbot_db::sync::BlockCoordinate {
    degenbot_db::sync::BlockCoordinate::new(
        block,
        common::bootstrap_node::block_hash(block).parse().unwrap(),
    )
}

/// 6 — target reachability is a question about the TARGET, not about per-pool
/// coverage: one registry, complete for one target and not for a higher one.
#[test]
fn target_reachability_is_distinguished_from_coverage() {
    let (_dir, path, exchange_id) = seeded_v2();
    let mut state = StubState::new(CHAIN as u64, 88, vec![stub_pool()]);
    state.honor_log_address_filter = true;
    let stub = StubNode::spawn(state);
    let cancel = AtomicBool::new(false);
    let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
    let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
    let report = run_exchange_sync(
        &updater,
        provider(&stub),
        &spec(exchange_id),
        Some(90),
        &cancel,
        plan(),
    )
    .unwrap();
    assert!(report.view.is_complete_for(coordinate(90)), "reaches 90");
    assert!(
        !report.view.is_complete_for(coordinate(91)),
        "coverage at 90 is NOT complete for a target at 91"
    );
    assert_eq!(report.view.incomplete_count(), 0, "coverage is per pool");
}

/// An exchange with a committed exchange row but NO pool rows: the factory
/// reports one pair and serves its creation log.
fn empty_exchange_v2() -> (TempDir, std::path::PathBuf, i64) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("run-empty.db");
    let exchange_id = {
        let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let exchange = db
            .upsert_exchange(CHAIN, "uniswap_v2", FACTORY, None)
            .unwrap();
        let conn = db.lock();
        conn.execute(
            "INSERT INTO erc20_tokens (id, chain, address, name, symbol, decimals) \
             VALUES (1, ?1, ?2, 'T0', 'T0', 18), (2, ?1, ?3, 'T1', 'T1', 18)",
            params![
                CHAIN,
                Address::repeat_byte(0x01).to_checksum(None),
                Address::repeat_byte(0x02).to_checksum(None)
            ],
        )
        .unwrap();
        exchange.id
    };
    (dir, path, exchange_id)
}

/// A first run against an EMPTY exchange must DISCOVER, snapshot and
/// report the pool its factory's creation event names — not report an empty
/// registry complete.
#[test]
fn an_empty_exchange_discovers_its_first_pool_instead_of_reporting_complete() {
    let (_dir, path, exchange_id) = empty_exchange_v2();
    let mut state = StubState::new(CHAIN as u64, 88, vec![stub_pool()]);
    state.honor_log_address_filter = true;
    state.logs.push(common::bootstrap_node::v2_pair_created_log(
        FACTORY,
        pair(),
        Address::repeat_byte(0x01),
        Address::repeat_byte(0x02),
        85,
        1,
    ));
    let stub = StubNode::spawn(state);
    let cancel = AtomicBool::new(false);
    {
        let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
        let report = run_exchange_sync(
            &updater,
            provider(&stub),
            &spec(exchange_id),
            None,
            &cancel,
            plan(),
        )
        .unwrap();
        assert_eq!(
            report.view.total(),
            1,
            "the creation is discovered, not skipped: {:?}",
            report.stop
        );
        assert!(
            report.is_complete(),
            "the discovered pool is snapshotted: {:?}",
            report.stop
        );
        assert_eq!(report.view.ready(), 1);
    }
    // The family row and the cursor both exist for the discovered pool.
    let conn = Connection::open(&path).unwrap();
    let rows: Vec<i64> = conn
        .prepare("SELECT id FROM pools ORDER BY id")
        .unwrap()
        .query_map([], |row| row.get::<_, i64>(0))
        .unwrap()
        .map(|row| row.unwrap())
        .collect();
    assert_eq!(rows, vec![1], "the creation wrote the family row");
    assert_eq!(
        coverages(&path),
        vec![(1, Some(90), Some(90))],
        "and the cursor snapshotted it at the pin"
    );
}

const MANAGER: Address = Address::repeat_byte(0xcc);

fn v3_spec(exchange_id: i64) -> ExchangeSpec {
    ExchangeSpec {
        id: exchange_id,
        chain_id: CHAIN,
        name: String::from("uniswap_v3"),
        factory: FACTORY,
        family: PoolFamily::V3,
        event_topic: B256::ZERO,
        fee_denominator: 1_000_000,
        v2_fee_token: None,
        rpc_fee_call: None,
    }
}

fn seeded_v3() -> (TempDir, std::path::PathBuf, i64) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("run-v3.db");
    let exchange_id = {
        let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let exchange = db
            .upsert_exchange(CHAIN, "uniswap_v3", FACTORY, None)
            .unwrap();
        let conn = db.lock();
        conn.execute(
            "INSERT INTO erc20_tokens (id, chain, address, name, symbol, decimals) \
             VALUES (1, ?1, ?2, 'T0', 'T0', 18), (2, ?1, ?3, 'T1', 'T1', 18)",
            params![
                CHAIN,
                Address::repeat_byte(0x01).to_checksum(None),
                Address::repeat_byte(0x02).to_checksum(None)
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO pools (id, address, chain, kind, token0_id, token1_id, exchange_id) \
             VALUES (1, ?1, ?2, 'uniswap_v3', 1, 2, ?3)",
            params![pair().to_checksum(None), CHAIN, exchange.id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO uniswap_v3_pools (pool_id, tick_spacing, fee_token0, fee_token1, \
             fee_denominator) VALUES (1, 60, 3000, 3000, 1000000)",
            [],
        )
        .unwrap();
        exchange.id
    };
    (dir, path, exchange_id)
}

fn v4_spec(exchange_id: i64) -> ExchangeSpec {
    ExchangeSpec {
        id: exchange_id,
        chain_id: CHAIN,
        name: String::from("uniswap_v4"),
        factory: MANAGER,
        family: PoolFamily::V4,
        event_topic: B256::ZERO,
        fee_denominator: 1_000_000,
        v2_fee_token: None,
        rpc_fee_call: None,
    }
}

fn seeded_v4() -> (TempDir, std::path::PathBuf, i64) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("run-v4.db");
    let exchange_id = {
        let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let exchange = db
            .upsert_exchange(CHAIN, "uniswap_v4", MANAGER, None)
            .unwrap();
        let conn = db.lock();
        conn.execute(
            "INSERT INTO erc20_tokens (id, chain, address, name, symbol, decimals) \
             VALUES (1, ?1, ?2, 'T0', 'T0', 18), (2, ?1, ?3, 'T1', 'T1', 18)",
            params![
                CHAIN,
                Address::repeat_byte(0x01).to_checksum(None),
                Address::repeat_byte(0x02).to_checksum(None)
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO pool_managers (id, address, chain, kind, exchange_id) \
             VALUES (1, ?1, ?2, 'uniswap_v4', ?3)",
            params![MANAGER.to_checksum(None), CHAIN, exchange.id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO managed_pools (id, kind, manager_id) VALUES (1, 'uniswap_v4', 1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO uniswap_v4_pools (managed_pool_id, pool_hash, hooks, currency0_id, \
             currency1_id, fee_currency0, fee_currency1, fee_denominator, tick_spacing) \
             VALUES (1, ?1, ?2, 1, 2, 3000, 3000, 1000000, 60)",
            params![
                degenbot_pools::v4_pool_id(&v4_key()).to_string(),
                Address::repeat_byte(0xdd).to_checksum(None)
            ],
        )
        .unwrap();
        exchange.id
    };
    (dir, path, exchange_id)
}

fn v4_key() -> degenbot_pools::V4PoolKey {
    degenbot_pools::V4PoolKey {
        currency0: Address::repeat_byte(0x01),
        currency1: Address::repeat_byte(0x02),
        fee: 3_000,
        tick_spacing: 60,
        hooks: Address::repeat_byte(0xdd),
    }
}

fn v3_stub_pool() -> StubPool {
    StubPool {
        pool: pair(),
        token0: Address::repeat_byte(0x01),
        token1: Address::repeat_byte(0x02),
        factory: FACTORY,
        reserves: (1_000, 2_000, 1_700_000_100),
        solidly: None,
        ticks: vec![(-120, 20, -20), (120, 20, 20)],
        tick_spacing: 60,
        sqrt_price: 1_u128 << 96,
        v3_fee: Some(3_000),
    }
}

fn v4_stub_pool() -> common::bootstrap_node::StubV4Pool {
    let mut pool = common::bootstrap_node::StubV4Pool::new(MANAGER, v4_key());
    pool.ticks = vec![(-120, 20, -20), (120, 20, 20)];
    pool.sqrt_price_x96 = alloy::primitives::U256::from(1_u8) << 96;
    pool.liquidity = 1_000_000;
    pool
}

/// B6-SC1 (1) — the V3 arm runs through `run_exchange_sync`: snapshot, report,
/// pinned reads, and its own cursor.
#[test]
#[expect(clippy::manual_contains, clippy::redundant_closure_for_method_calls)]
fn a_v3_run_covers_the_family_and_pins_its_tick_map_read() {
    let (_dir, path, exchange_id) = seeded_v3();
    let mut state = StubState::new(CHAIN as u64, 88, vec![v3_stub_pool()]);
    state.honor_log_address_filter = true;
    let stub = StubNode::spawn(state);
    let cancel = AtomicBool::new(false);
    {
        let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
        let report = run_exchange_sync(
            &updater,
            provider(&stub),
            &v3_spec(exchange_id),
            None,
            &cancel,
            plan(),
        )
        .unwrap();
        assert!(
            !report.batches.is_empty(),
            "the V3 arm commits: {:?}",
            report.stop
        );
        assert_eq!(report.view.total(), 1);
        assert!(
            report.is_complete(),
            "the V3 run completes: {:?}",
            report.stop
        );
    }
    assert_eq!(
        coverages(&path),
        vec![(1, Some(90), Some(90))],
        "the V3 pool snapshotted and covered its pin"
    );
    let pins = stub.state().call_pins.clone();
    assert!(
        pins.iter().all(|pin| pin.is_some()),
        "no V3 read bypassed the pinned lane: {pins:?}"
    );
    assert!(
        pins.iter().any(|pin| *pin == Some(90)),
        "the tick-map read was pinned: {pins:?}"
    );
}

/// A canonical V3 factory exposes no `allPoolsLength()` enumerator: its
/// enumeration call reverts. The run must still build its census from the
/// committed V3 rows and complete, rather than failing at factory enumeration.
#[test]
fn a_v3_run_uses_committed_rows_when_factory_has_no_enumerator() {
    let (_dir, path, exchange_id) = seeded_v3();
    let mut state = StubState::new(CHAIN as u64, 88, vec![v3_stub_pool()]);
    state.honor_log_address_filter = true;
    state.non_enumerating_factories = vec![FACTORY];
    let stub = StubNode::spawn(state);
    let cancel = AtomicBool::new(false);
    {
        let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
        let report = run_exchange_sync(
            &updater,
            provider(&stub),
            &v3_spec(exchange_id),
            None,
            &cancel,
            plan(),
        )
        .unwrap();
        assert_eq!(
            report.stop,
            RunStop::Complete,
            "a non-enumerating V3 factory falls back to the committed-row census"
        );
        assert_eq!(report.view.total(), 1);
        assert_eq!(report.reconciliation_overshoot, 0);
    }
    assert_eq!(
        coverages(&path),
        vec![(1, Some(90), Some(90))],
        "the committed V3 pool snapshotted and covered its pin"
    );
}

/// The continuous-follow assembly path takes the same no-enumerator fallback:
/// preparing a V3 session over a canonical reverting factory must not fail at
/// factory census.
#[test]
fn a_v3_follow_session_uses_committed_rows_when_factory_has_no_enumerator() {
    let (_dir, path, exchange_id) = seeded_v3();
    let mut state = StubState::new(CHAIN as u64, 88, vec![v3_stub_pool()]);
    state.honor_log_address_filter = true;
    state.non_enumerating_factories = vec![FACTORY];
    let stub = StubNode::spawn(state);
    let cancel = AtomicBool::new(true);
    let report = {
        let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
        run_exchange_forever(
            &updater,
            provider(&stub),
            &v3_spec(exchange_id),
            &cancel,
            plan(),
            Duration::from_millis(1),
        )
        .unwrap()
    };
    assert_eq!(report.stop, RunStop::Cancelled);
    assert_eq!(report.view.total(), 1);
}

/// B6-SC1 (2) — the V4 arm runs through `run_exchange_sync`: the managed-pool
/// census, the pinned ext-load read, and the cursor on the managed subject.
#[test]
fn a_v4_run_covers_the_family_and_commits_its_managed_pool() {
    let (_dir, path, exchange_id) = seeded_v4();
    let mut state = StubState::new(CHAIN as u64, 88, Vec::new());
    state.honor_log_address_filter = true;
    state.v4_pools = vec![v4_stub_pool()];
    let stub = StubNode::spawn(state);
    let cancel = AtomicBool::new(false);
    {
        let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
        let report = run_exchange_sync(
            &updater,
            provider(&stub),
            &v4_spec(exchange_id),
            None,
            &cancel,
            plan(),
        )
        .unwrap();
        assert!(
            !report.batches.is_empty(),
            "the V4 arm commits: {:?}",
            report.stop
        );
        assert_eq!(report.view.total(), 1, "the managed pool is in the report");
        assert!(
            report.is_complete(),
            "the V4 run completes: {:?}",
            report.stop
        );
    }
    let conn = Connection::open(&path).unwrap();
    let ticks: Vec<i64> = conn
        .prepare(
            "SELECT tick FROM managed_pool_liquidity_positions \
             WHERE managed_pool_id = 1 ORDER BY tick",
        )
        .unwrap()
        .query_map([], |row| row.get::<_, i64>(0))
        .unwrap()
        .map(|row| row.unwrap())
        .collect();
    assert_eq!(ticks, vec![-120, 120], "the V4 map committed");
    let cursor: (String, Option<i64>) = conn
        .query_row(
            "SELECT state, snapshot_block FROM pool_sync_cursors \
             WHERE subject_kind = 'managed_pool' AND subject_id = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        cursor,
        (String::from("ready"), Some(90)),
        "the run caught the managed pool up to its target"
    );
}

/// KTAQGL: a coordinator V4 run loads the manager's committed rows ONCE at
/// startup; its catch-up scan and snapshot step reuse that identity set rather
/// than reloading the V4 registry from the database.
#[test]
fn a_v4_run_loads_committed_rows_once() {
    let (_dir, path, exchange_id) = seeded_v4();
    let (ledger, _state) = LedgerDb::open_for_writes(&path).unwrap();
    let updater = PoolUpdaterDb::borrow_fixture(ledger.db());
    let mut state = StubState::new(CHAIN as u64, 88, Vec::new());
    state.honor_log_address_filter = true;
    state.v4_pools = vec![v4_stub_pool()];
    let stub = StubNode::spawn(state);
    let cancel = AtomicBool::new(false);
    let report = run_exchange_sync(
        &updater,
        provider(&stub),
        &v4_spec(exchange_id),
        None,
        &cancel,
        plan(),
    )
    .unwrap();
    assert!(
        report.is_complete(),
        "the V4 run completes: {:?}",
        report.stop
    );
    let reads: Vec<String> = ledger
        .records()
        .unwrap()
        .into_iter()
        .map(|record| record.normalized_sql)
        .filter(|sql| {
            sql.contains("FROM uniswap_v4_pools v4")
                && sql.contains("JOIN managed_pools managed")
                && sql.contains("JOIN pool_managers manager")
        })
        .collect();
    assert_eq!(
        reads.len(),
        1,
        "one manager-scoped committed-row load per run: {reads:?}"
    );
    assert!(
        reads[0].contains("manager.address = ?"),
        "startup load is bounded to this exchange's manager: {}",
        reads[0]
    );
}

fn seeded_v3_empty() -> (TempDir, std::path::PathBuf, i64) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("run-v3-empty.db");
    let exchange_id = {
        let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let exchange = db
            .upsert_exchange(CHAIN, "uniswap_v3", FACTORY, None)
            .unwrap();
        let conn = db.lock();
        conn.execute(
            "INSERT INTO erc20_tokens (id, chain, address, name, symbol, decimals) \
             VALUES (1, ?1, ?2, 'T0', 'T0', 18), (2, ?1, ?3, 'T1', 'T1', 18)",
            params![
                CHAIN,
                Address::repeat_byte(0x01).to_checksum(None),
                Address::repeat_byte(0x02).to_checksum(None)
            ],
        )
        .unwrap();
        exchange.id
    };
    (dir, path, exchange_id)
}

fn seeded_v4_empty() -> (TempDir, std::path::PathBuf, i64) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("run-v4-empty.db");
    let exchange_id = {
        let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let exchange = db
            .upsert_exchange(CHAIN, "uniswap_v4", MANAGER, None)
            .unwrap();
        let conn = db.lock();
        conn.execute(
            "INSERT INTO erc20_tokens (id, chain, address, name, symbol, decimals) \
             VALUES (1, ?1, ?2, 'T0', 'T0', 18), (2, ?1, ?3, 'T1', 'T1', 18)",
            params![
                CHAIN,
                Address::repeat_byte(0x01).to_checksum(None),
                Address::repeat_byte(0x02).to_checksum(None)
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO pool_managers (id, address, chain, kind, exchange_id) \
             VALUES (1, ?1, ?2, 'uniswap_v4', ?3)",
            params![MANAGER.to_checksum(None), CHAIN, exchange.id],
        )
        .unwrap();
        exchange.id
    };
    (dir, path, exchange_id)
}

/// The empty-registry case for V3: an empty registry must DISCOVER its first pool
/// from the factory's `PoolCreated`, snapshot it, and report complete BECAUSE it
/// discovered.
#[test]
fn an_empty_v3_exchange_discovers_its_first_pool() {
    let (_dir, path, exchange_id) = seeded_v3_empty();
    let mut state = StubState::new(CHAIN as u64, 88, vec![v3_stub_pool()]);
    state.honor_log_address_filter = true;
    state.logs.push(common::bootstrap_node::v3_pool_created_log(
        FACTORY,
        Address::repeat_byte(0x01),
        Address::repeat_byte(0x02),
        3_000,
        60,
        pair(),
        85,
        1,
    ));
    let stub = StubNode::spawn(state);
    let cancel = AtomicBool::new(false);
    {
        let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
        let report = run_exchange_sync(
            &updater,
            provider(&stub),
            &v3_spec(exchange_id),
            None,
            &cancel,
            plan(),
        )
        .unwrap();
        assert_eq!(
            report.view.total(),
            1,
            "the V3 creation is discovered: {:?}",
            report.stop
        );
        assert!(
            report.is_complete(),
            "and the discovered pool is snapshotted: {:?}",
            report.stop
        );
    }
    let conn = Connection::open(&path).unwrap();
    let rows: Vec<i64> = conn
        .prepare("SELECT id FROM pools ORDER BY id")
        .unwrap()
        .query_map([], |row| row.get::<_, i64>(0))
        .unwrap()
        .map(|row| row.unwrap())
        .collect();
    assert_eq!(rows, vec![1], "the V3 creation wrote the family row");
    assert_eq!(
        coverages(&path),
        vec![(1, Some(90), Some(90))],
        "and the cursor snapshotted it"
    );
}

/// A node that no longer serves the creation range leaves the same
/// unreconciled state, and the run says so rather than reporting Complete.
#[test]
fn an_unavailable_creation_range_is_not_reported_complete() {
    let (_dir, path, exchange_id) = empty_exchange_v2();
    let mut state = StubState::new(CHAIN as u64, 88, vec![stub_pool()]);
    state.honor_log_address_filter = true;
    state.log_range_unavailable = true;
    let stub = StubNode::spawn(state);
    let cancel = AtomicBool::new(false);
    let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
    let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
    let report = run_exchange_sync(
        &updater,
        provider(&stub),
        &spec(exchange_id),
        None,
        &cancel,
        plan(),
    )
    .unwrap();
    assert!(
        !report.is_complete(),
        "a pruned log range leaves the exchange unreconciled: {:?}",
        report.stop
    );
    assert_eq!(
        report.stop,
        RunStop::DiscoveryIncomplete {
            candidates: 1,
            // Nothing was served, so no coverage claim exists; the pair
            // (covered_history, range_unavailable) keeps this distinct from
            // "scanned, but not from genesis".
            covered_history: false,
            range_unavailable: true,
        },
        "and the missing evidence is named"
    );
}

/// The last sub-case: a V4 run whose discovery scan was REFUSED
/// cannot claim an empty registry is complete either — V4 has no candidate
/// count, so the refusal itself is the evidence.
#[test]
fn an_unavailable_creation_range_is_not_reported_complete_for_v4() {
    let (_dir, path, exchange_id) = seeded_v4_empty();
    let mut state = StubState::new(CHAIN as u64, 88, Vec::new());
    state.honor_log_address_filter = true;
    state.v4_pools = vec![v4_stub_pool()];
    state.log_range_unavailable = true;
    let stub = StubNode::spawn(state);
    let cancel = AtomicBool::new(false);
    let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
    let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
    let report = run_exchange_sync(
        &updater,
        provider(&stub),
        &v4_spec(exchange_id),
        None,
        &cancel,
        plan(),
    )
    .unwrap();
    assert!(
        !report.is_complete(),
        "a refused discovery range leaves the V4 exchange unreconciled: {:?}",
        report.stop
    );
    assert_eq!(
        report.stop,
        RunStop::DiscoveryIncomplete {
            candidates: 0,
            // Nothing was served, so no coverage claim exists; the pair
            // (covered_history, range_unavailable) keeps this distinct from
            // "scanned, but not from genesis".
            covered_history: false,
            range_unavailable: true,
        },
        "the refusal names the unavailable range"
    );
    assert_eq!(report.view.total(), 0);
}

fn seed_live_v4_cursor(path: &std::path::Path, exchange_id: i64, block: u64) {
    let conn = Connection::open(path).unwrap();
    let hash = common::bootstrap_node::block_hash(block);
    conn.execute(
        "INSERT INTO pool_sync_cursors          (subject_kind, subject_id, exchange_id, state, snapshot_block, snapshot_hash,           synced_through_block, synced_through_hash)          VALUES ('managed_pool', 1, ?1, 'catching_up', ?2, ?3, ?2, ?3)",
        params![
            exchange_id,
            i64::try_from(block).unwrap(),
            hash
        ],
    )
    .unwrap();
}

fn genesis_claim(path: &std::path::Path, exchange_id: i64) -> Option<i64> {
    Connection::open(path)
        .unwrap()
        .query_row(
            "SELECT (SELECT covered_from_genesis FROM exchange_discovery_state \
                     WHERE exchange_id = ?1)",
            params![exchange_id],
            |row| row.get(0),
        )
        .unwrap()
}

fn refused_live_v4_run(
    path: &std::path::Path,
    exchange_id: i64,
    durable_claim: bool,
) -> (CoordinatorRunReport, Option<i64>) {
    seed_live_v4_cursor(path, exchange_id, 90);
    if durable_claim {
        Connection::open(path)
            .unwrap()
            .execute(
                "INSERT INTO exchange_discovery_state (exchange_id, covered_from_genesis) \
                 VALUES (?1, 1) \
                 ON CONFLICT(exchange_id) DO UPDATE SET covered_from_genesis = 1",
                params![exchange_id],
            )
            .unwrap();
    }
    assert_eq!(
        genesis_claim(path, exchange_id),
        durable_claim.then_some(1),
        "the pre-existing claim matches the scenario"
    );
    let mut state = StubState::new(CHAIN as u64, 88, Vec::new());
    state.honor_log_address_filter = true;
    state.v4_pools = vec![v4_stub_pool()];
    state.log_range_unavailable = true;
    let stub = StubNode::spawn(state);
    let cancel = AtomicBool::new(false);
    let (fixture, _state) = FixtureDb::open_for_writes(path).unwrap();
    let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
    let report = run_exchange_sync(
        &updater,
        provider(&stub),
        &v4_spec(exchange_id),
        None,
        &cancel,
        plan(),
    )
    .unwrap();
    let claim = genesis_claim(path, exchange_id);
    (report, claim)
}

/// B13-C1: a pre-existing live V4 cursor below the lookback with NO stored
/// genesis claim must not record one when its live scan is refused.
#[test]
fn a_refused_live_v4_scan_does_not_record_a_genesis_claim() {
    let (_dir, path, exchange_id) = seeded_v4();
    let (report, claim) = refused_live_v4_run(&path, exchange_id, false);
    assert_eq!(
        report.stop,
        RunStop::DiscoveryIncomplete {
            candidates: 0,
            covered_history: false,
            range_unavailable: true,
        },
        "a refused live scan names the unavailable range and claims no genesis coverage"
    );
    assert_eq!(
        claim, None,
        "a refused scan must not write discovered_from_genesis"
    );
}

/// B13-C1: an existing durable genesis claim does not turn a refused live scan
/// into Complete — the refusal still gates the run.
#[test]
fn a_refused_live_v4_scan_with_a_durable_claim_still_refuses_completion() {
    let (_dir, path, exchange_id) = seeded_v4();
    let (report, claim) = refused_live_v4_run(&path, exchange_id, true);
    assert_eq!(
        report.stop,
        RunStop::DiscoveryIncomplete {
            candidates: 0,
            covered_history: true,
            range_unavailable: true,
        },
        "the stored claim is reported alongside the refusal, never as Complete"
    );
    assert!(!report.is_complete(), "a refused interval cannot Complete");
    assert_eq!(claim, Some(1), "the pre-existing claim is preserved");
}

fn head_mismatched_v4_run(
    path: &std::path::Path,
    exchange_id: i64,
    live_cursor: bool,
    durable_claim: bool,
) -> (CoordinatorRunReport, Option<i64>, usize) {
    if live_cursor {
        seed_live_v4_cursor(path, exchange_id, 90);
    }
    if durable_claim {
        Connection::open(path)
            .unwrap()
            .execute(
                "INSERT INTO exchange_discovery_state (exchange_id, covered_from_genesis) \
                 VALUES (?1, 1) \
                 ON CONFLICT(exchange_id) DO UPDATE SET covered_from_genesis = 1",
                params![exchange_id],
            )
            .unwrap();
    }
    assert_eq!(
        genesis_claim(path, exchange_id),
        durable_claim.then_some(1),
        "the pre-existing claim matches the scenario"
    );
    // latest=100, finalized=98. The head resolves its anchor once, then the
    // canonical-hash verification sees the moved identity.
    let mut state = StubState::new(CHAIN as u64, 98, Vec::new());
    state.honor_log_address_filter = true;
    state.hash_overrides_after_first_header_read = vec![(100, B256::repeat_byte(0xEE))];
    state.v4_pools = vec![v4_stub_pool()];
    if !live_cursor {
        state.logs.push(common::bootstrap_node::v4_initialize_log(
            MANAGER,
            &v4_key(),
            alloy::primitives::U256::from(1_u8) << 96,
            0,
            80,
            1,
        ));
    }
    let stub = StubNode::spawn(state);
    let cancel = AtomicBool::new(false);
    let (fixture, _state) = FixtureDb::open_for_writes(path).unwrap();
    let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
    let report = run_exchange_sync(
        &updater,
        provider(&stub),
        &v4_spec(exchange_id),
        None,
        &cancel,
        plan(),
    )
    .unwrap();
    let claim = genesis_claim(path, exchange_id);
    let scan_requests = stub.state().get_logs_count();
    (report, claim, scan_requests)
}

/// B13-C2: a live V4 scan whose head fails canonical-hash verification must not
/// promote its provisional block-0 lower bound into a durable genesis claim, and
/// the run cannot complete from that unverified interval.
#[test]
fn an_unverified_live_v4_head_writes_no_claim_and_cannot_complete() {
    let (_dir, path, exchange_id) = seeded_v4();
    let (report, claim, _scan_requests) = head_mismatched_v4_run(&path, exchange_id, true, false);
    assert_eq!(
        report.stop,
        RunStop::DiscoveryIncomplete {
            candidates: 0,
            covered_history: false,
            range_unavailable: false,
        },
        "an unverified head refuses completion"
    );
    assert_eq!(
        claim, None,
        "the provisional scan bound was discarded, not written"
    );
}

/// B13-C2: a pre-existing durable claim does not let an unverified live head
/// complete either.
#[test]
fn an_unverified_live_v4_head_with_a_durable_claim_still_cannot_complete() {
    let (_dir, path, exchange_id) = seeded_v4();
    let (report, claim, _scan_requests) = head_mismatched_v4_run(&path, exchange_id, true, true);
    assert_eq!(
        report.stop,
        RunStop::DiscoveryIncomplete {
            candidates: 0,
            covered_history: true,
            range_unavailable: false,
        },
        "the durable claim is reported, but the unverified head still refuses completion"
    );
    assert!(!report.is_complete());
    assert_eq!(claim, Some(1), "the pre-existing claim is preserved");
}

/// B13-C2 + ADR-119 W8: the empty-live discovery branch verifies the SCANNED
/// head before folding its spool, so an unverified reorg commits no base row,
/// no cursor, no receipt, and writes no claim, and the run cannot complete even
/// though the scan itself ran.
#[test]
fn an_unverified_empty_live_v4_head_writes_no_claim_and_commits_no_discovery() {
    let (_dir, path, exchange_id) = seeded_v4_empty();
    let (report, claim, scan_requests) = head_mismatched_v4_run(&path, exchange_id, false, false);
    assert!(
        scan_requests > 0,
        "the empty-live scan ran before the scanned head was verified"
    );
    assert_eq!(
        report.stop,
        RunStop::DiscoveryIncomplete {
            candidates: 0,
            covered_history: false,
            range_unavailable: false,
        },
        "an unverified empty-live head refuses completion"
    );
    assert_eq!(
        report.view.total(),
        0,
        "no scan-time naming commits a row before the scanned head is verified"
    );
    assert_eq!(report.view.pending(), 0);
    assert_eq!(report.view.missing_cursor(), 0);
    assert_eq!(report.view.incomplete_count(), 0);
    assert_eq!(
        report.view.ready(),
        0,
        "no cursor or claim commits on an unverified head"
    );
    assert_eq!(
        claim, None,
        "no durable claim is written from the unverified head"
    );
}

/// A creation AT GENESIS must be discovered, not skipped by an interval
/// that starts at block 1. Run for all three families.
#[test]
#[expect(clippy::too_many_lines)]
fn a_genesis_creation_is_discovered_for_every_family() {
    // V2
    {
        let (_dir, path, exchange_id) = empty_exchange_v2();
        let mut state = StubState::new(CHAIN as u64, 88, vec![stub_pool()]);
        state.honor_log_address_filter = true;
        state.logs.push(common::bootstrap_node::v2_pair_created_log(
            FACTORY,
            pair(),
            Address::repeat_byte(0x01),
            Address::repeat_byte(0x02),
            0,
            1,
        ));
        let stub = StubNode::spawn(state);
        let cancel = AtomicBool::new(false);
        let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
        let report = run_exchange_sync(
            &updater,
            provider(&stub),
            &spec(exchange_id),
            None,
            &cancel,
            plan(),
        )
        .unwrap();
        assert_eq!(
            report.view.total(),
            1,
            "V2: the genesis creation is discovered: {:?}",
            report.stop
        );
        assert!(report.is_complete(), "V2: and snapshotted");
    }
    // V3
    {
        let (_dir, path, exchange_id) = seeded_v3_empty();
        let mut state = StubState::new(CHAIN as u64, 88, vec![v3_stub_pool()]);
        state.honor_log_address_filter = true;
        state.logs.push(common::bootstrap_node::v3_pool_created_log(
            FACTORY,
            Address::repeat_byte(0x01),
            Address::repeat_byte(0x02),
            3_000,
            60,
            pair(),
            0,
            1,
        ));
        let stub = StubNode::spawn(state);
        let cancel = AtomicBool::new(false);
        let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
        let report = run_exchange_sync(
            &updater,
            provider(&stub),
            &v3_spec(exchange_id),
            None,
            &cancel,
            plan(),
        )
        .unwrap();
        assert_eq!(
            report.view.total(),
            1,
            "V3: the genesis creation is discovered: {:?}",
            report.stop
        );
    }
    // V4 — the family the reviewer's falsifier named.
    {
        let (_dir, path, exchange_id) = seeded_v4_empty();
        let mut state = StubState::new(CHAIN as u64, 88, Vec::new());
        state.honor_log_address_filter = true;
        state.v4_pools = vec![v4_stub_pool()];
        state.logs.push(common::bootstrap_node::v4_initialize_log(
            MANAGER,
            &v4_key(),
            alloy::primitives::U256::from(1_u8) << 96,
            0,
            0,
            1,
        ));
        let stub = StubNode::spawn(state);
        let cancel = AtomicBool::new(false);
        let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
        let report = run_exchange_sync(
            &updater,
            provider(&stub),
            &v4_spec(exchange_id),
            None,
            &cancel,
            plan(),
        )
        .unwrap();
        assert_eq!(
            report.view.total(),
            1,
            "V4: an `Initialize` at block 0 is discovered, not reported empty-complete: {:?}",
            report.stop
        );
        assert!(report.is_complete());
    }
}

#[expect(clippy::doc_markdown)]
/// A PARTIAL discovery must not complete: two candidates, one inside the
/// lookback (discovered) and one before it (never delivered). Run for all three
/// families, both directions: partial -> DiscoveryIncomplete, both-in-window -> Complete.
#[test]
fn a_partially_discovered_candidate_set_is_never_complete() {
    // ---- V2 ----
    {
        let (_dir, path, exchange_id) = empty_exchange_v2();
        let mut state = StubState::new(CHAIN as u64, 6_084, vec![stub_pool()]);
        state.honor_log_address_filter = true;
        let mut listed_b = stub_pool();
        listed_b.pool = Address::repeat_byte(0xb5);
        state.pools.push(listed_b);
        // A: inside the window (block 6_085); B: far outside (block 85).
        state.logs.push(common::bootstrap_node::v2_pair_created_log(
            FACTORY,
            pair(),
            Address::repeat_byte(0x01),
            Address::repeat_byte(0x02),
            6_085,
            1,
        ));
        // B's creation log is NEVER served: a listed candidate with no row, which is
        // undeliverable rather than merely outside a window.
        let stub = StubNode::spawn(state);
        let cancel = AtomicBool::new(false);
        let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
        let report = run_exchange_sync(
            &updater,
            provider(&stub),
            &spec(exchange_id),
            None,
            &cancel,
            plan(),
        )
        .unwrap();
        assert!(
            !report.is_complete(),
            "V2 partial discovery is not complete: {:?}",
            report.stop
        );
        assert_eq!(report.view.total(), 1, "V2: only A was discovered");
        assert_eq!(
            report.stop,
            RunStop::DiscoveryIncomplete {
                candidates: 1,
                covered_history: true,
                range_unavailable: false
            }
        );
        assert_eq!(report.reconciliation_overshoot, 0);
    }
    // ---- V3 ----
    {
        let (_dir, path, exchange_id) = seeded_v3_empty();
        let mut state = StubState::new(CHAIN as u64, 6_084, vec![v3_stub_pool()]);
        state.honor_log_address_filter = true;
        let mut listed_b = v3_stub_pool();
        listed_b.pool = Address::repeat_byte(0xb5);
        state.pools.push(listed_b);
        state.logs.push(common::bootstrap_node::v3_pool_created_log(
            FACTORY,
            Address::repeat_byte(0x01),
            Address::repeat_byte(0x02),
            3_000,
            60,
            pair(),
            6_085,
            1,
        ));
        // B's creation log is NEVER served: undeliverable, not out of window.
        let stub = StubNode::spawn(state);
        let cancel = AtomicBool::new(false);
        let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
        let report = run_exchange_sync(
            &updater,
            provider(&stub),
            &v3_spec(exchange_id),
            None,
            &cancel,
            plan(),
        )
        .unwrap();
        assert!(
            !report.is_complete(),
            "V3 partial discovery is not complete: {:?}",
            report.stop
        );
        assert_eq!(report.view.total(), 1);
        assert_eq!(
            report.stop,
            RunStop::DiscoveryIncomplete {
                candidates: 1,
                covered_history: true,
                range_unavailable: false
            }
        );
    }
}

/// An adopted legacy baseline with a multi-chunk catch-up must drive every
/// chunk before declaring an unreconciled candidate terminal: the candidate's
/// creation event sits in the second chunk, so the old first-chunk
/// `DiscoveryIncomplete` stop missed it.
#[test]
#[expect(clippy::assert_is_empty)]
fn an_adopted_baseline_candidate_is_discovered_across_catch_up_chunks() {
    const BASELINE: u64 = 10_000;
    const HEAD: u64 = 210_000;
    const CREATION: u64 = 110_500;
    let (_dir, path, exchange_id) = seeded_v2();
    let candidate = Address::repeat_byte(0xb5);
    let mut second = stub_pool();
    second.pool = candidate;
    let mut state = StubState::new(CHAIN as u64, HEAD, vec![stub_pool(), second]);
    state.latest = HEAD;
    state.finalized = HEAD - 2;
    state.honor_log_address_filter = true;
    state.logs.push(common::bootstrap_node::v2_pair_created_log(
        FACTORY,
        candidate,
        Address::repeat_byte(0x01),
        Address::repeat_byte(0x02),
        CREATION,
        1,
    ));
    let stub = StubNode::spawn(state);
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute(
            "INSERT INTO exchange_discovery_state              (exchange_id, legacy_adopted_block, legacy_adopted_hash, legacy_adopted_source,               legacy_baseline_verification, legacy_baseline_invalidated, resolved_by_resnapshot)              VALUES (?1, ?2, ?3, 'operator_attestation', 'verified', 0, 0)",
            params![
                exchange_id,
                i64::try_from(BASELINE).unwrap(),
                block_hash(BASELINE)
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO pool_sync_cursors              (subject_kind, subject_id, exchange_id, state, snapshot_block, snapshot_hash,               synced_through_block, synced_through_hash)              VALUES ('pool', 1, ?1, 'catching_up', ?2, ?3, ?2, ?3)",
            params![
                exchange_id,
                i64::try_from(BASELINE).unwrap(),
                block_hash(BASELINE)
            ],
        )
        .unwrap();
    }
    let cancel = AtomicBool::new(false);
    let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
    let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
    let report = run_exchange_sync(
        &updater,
        provider(&stub),
        &spec(exchange_id),
        Some(HEAD),
        &cancel,
        plan(),
    )
    .unwrap();
    assert_eq!(
        report.view.total(),
        2,
        "the second-chunk creation is discovered: {:?}",
        report.stop
    );
    assert!(
        report.is_complete(),
        "the adopted-baseline run completes after all catch-up chunks: {:?}",
        report.stop
    );
    assert!(report.unreconciled.is_empty());
}

/// The other direction: BOTH candidates inside the window reconcile and complete —
/// a rule that never completes would be as wrong as one that always does.
#[test]
fn a_fully_reconciled_candidate_set_completes() {
    let (_dir, path, exchange_id) = empty_exchange_v2();
    let mut state = StubState::new(CHAIN as u64, 88, vec![stub_pool()]);
    state.honor_log_address_filter = true;
    let mut second = stub_pool();
    second.pool = Address::repeat_byte(0xb5);
    state.pools.push(second);
    state.logs.push(common::bootstrap_node::v2_pair_created_log(
        FACTORY,
        pair(),
        Address::repeat_byte(0x01),
        Address::repeat_byte(0x02),
        85,
        1,
    ));
    state.logs.push(common::bootstrap_node::v2_pair_created_log(
        FACTORY,
        Address::repeat_byte(0xb5),
        Address::repeat_byte(0x01),
        Address::repeat_byte(0x02),
        86,
        1,
    ));
    let stub = StubNode::spawn(state);
    let cancel = AtomicBool::new(false);
    let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
    let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
    let report = run_exchange_sync(
        &updater,
        provider(&stub),
        &spec(exchange_id),
        None,
        &cancel,
        plan(),
    )
    .unwrap();
    assert_eq!(
        report.view.total(),
        2,
        "both candidates discovered: {:?}",
        report.stop
    );
    assert!(report.is_complete(), "and reconciled: {:?}", report.stop);
    assert_eq!(report.reconciliation_overshoot, 0);
}

/// Emitter scope: a creation log from an address that is NOT the exchange factory
/// is ignored, so it can never inflate the store and mask an outstanding candidate.
#[test]
fn a_foreign_emitter_creation_cannot_inflate_the_store() {
    let (_dir, path, exchange_id) = empty_exchange_v2();
    let mut state = StubState::new(CHAIN as u64, 88, Vec::new());
    state.honor_log_address_filter = true;
    let foreign = Address::repeat_byte(0x99);
    state.logs.push(common::bootstrap_node::v2_pair_created_log(
        foreign,
        pair(),
        Address::repeat_byte(0x01),
        Address::repeat_byte(0x02),
        85,
        1,
    ));
    let stub = StubNode::spawn(state);
    let cancel = AtomicBool::new(false);
    let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
    let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
    let report = run_exchange_sync(
        &updater,
        provider(&stub),
        &spec(exchange_id),
        None,
        &cancel,
        plan(),
    )
    .unwrap();
    assert_eq!(
        report.view.total(),
        0,
        "a foreign emitter registers nothing"
    );
    assert_eq!(report.reconciliation_overshoot, 0);
    assert!(
        report.is_complete(),
        "an empty factory stays complete: {:?}",
        report.stop
    );
}

/// Two exchanges SHARING one factory: exchange 1 must complete once its
/// own pair is caught up. A row-less-scope-blind count left it perpetually
/// `DiscoveryIncomplete`.
#[test]
fn a_shared_factory_does_not_leave_an_exchange_incomplete() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("run-shared-factory.db");
    let (exchange_one, exchange_two) = {
        let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let one = db
            .upsert_exchange(CHAIN, "uniswap_v2", FACTORY, None)
            .unwrap();
        // A SECOND exchange row sharing the factory: upsert is factory-identity
        // keyed, so the shared-factory case must be inserted directly.
        let two = {
            let conn = db.lock();
            conn.execute(
                "INSERT INTO exchanges (chain_id, name, factory, active) VALUES (?1, ?2, ?3, 1)",
                params![CHAIN, "uniswap_v2", FACTORY.to_checksum(None)],
            )
            .unwrap();
            let id = conn.last_insert_rowid();
            drop(conn);
            id
        };
        let conn = db.lock();
        conn.execute(
            "INSERT INTO erc20_tokens (id, chain, address, name, symbol, decimals)              VALUES (1, ?1, ?2, 'T0', 'T0', 18), (2, ?1, ?3, 'T1', 'T1', 18)",
            params![CHAIN, Address::repeat_byte(0x01).to_checksum(None), Address::repeat_byte(0x02).to_checksum(None)],
        )
        .unwrap();
        for (id, address, exchange_id) in [
            (1_i64, pair(), one.id),
            (2, Address::repeat_byte(0xb5), two),
        ] {
            conn.execute(
                "INSERT INTO pools (id, address, chain, kind, token0_id, token1_id, exchange_id)                  VALUES (?1, ?2, ?3, 'uniswap_v2', 1, 2, ?4)",
                params![id, address.to_checksum(None), CHAIN, exchange_id],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO uniswap_v2_pools (pool_id, fee_token0, fee_token1, fee_denominator)                  VALUES (?1, 3, 3, 1000)",
                params![id],
            )
            .unwrap();
        }
        (one.id, two)
    };
    let _ = exchange_two;
    let mut first = stub_pool();
    first.pool = pair();
    let mut second = stub_pool();
    second.pool = Address::repeat_byte(0xb5);
    let mut state = StubState::new(CHAIN as u64, 88, vec![first, second]);
    state.honor_log_address_filter = true;
    let stub = StubNode::spawn(state);
    let cancel = AtomicBool::new(false);
    let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
    let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
    let report = run_exchange_sync(
        &updater,
        provider(&stub),
        &spec(exchange_one),
        None,
        &cancel,
        plan(),
    )
    .unwrap();
    assert_eq!(report.view.total(), 1, "exchange 1 owns one pool");
    assert_eq!(report.reconciliation_overshoot, 0);
    assert!(
        report.is_complete(),
        "exchange 1 has no outstanding candidate and must complete: {:?}",
        report.stop
    );
}

/// The other direction, unchanged: a genuine unregistered candidate for THIS
/// exchange still reports incomplete.
#[test]
fn an_unregistered_candidate_still_reports_incomplete() {
    let (_dir, path, exchange_id) = empty_exchange_v2();
    let mut state = StubState::new(CHAIN as u64, 88, vec![stub_pool()]);
    state.honor_log_address_filter = true;
    let stub = StubNode::spawn(state);
    let cancel = AtomicBool::new(false);
    let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
    let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
    let report = run_exchange_sync(
        &updater,
        provider(&stub),
        &spec(exchange_id),
        None,
        &cancel,
        plan(),
    )
    .unwrap();
    assert!(
        !report.is_complete(),
        "a row-less candidate is outstanding: {:?}",
        report.stop
    );
    assert_eq!(
        report.stop,
        RunStop::DiscoveryIncomplete {
            candidates: 1,
            covered_history: true,
            range_unavailable: false
        }
    );
}

/// B9-01's trigger, the refusing side: a pool gains a row OUTSIDE the factory census
/// snapshot while a factory candidate still has none. A count subtraction would let
/// the gained pool cancel the missing candidate; identities cannot, and the report
/// names the address that is missing.
#[test]
fn a_pool_outside_the_census_cannot_mask_an_unreconciled_candidate() {
    let (_dir, path, exchange_id) = empty_exchange_v2();
    let mut state = StubState::new(CHAIN as u64, 88, vec![stub_pool()]);
    state.honor_log_address_filter = true;
    // The factory lists one pair (`pair()`, row-less). A second pool is registered
    // from its creation log and never appears in the enumeration: it is the pool
    // gained outside the census.
    let gained = Address::repeat_byte(0xb2);
    let mut gained_pool = stub_pool();
    gained_pool.pool = gained;
    state.pools.push(gained_pool);
    state.logs.push(common::bootstrap_node::v2_pair_created_log(
        FACTORY,
        gained,
        Address::repeat_byte(0x01),
        Address::repeat_byte(0x02),
        80,
        1,
    ));
    let stub = StubNode::spawn(state);
    let cancel = AtomicBool::new(false);
    let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
    let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
    let report = run_exchange_sync(
        &updater,
        provider(&stub),
        &spec(exchange_id),
        None,
        &cancel,
        plan(),
    )
    .unwrap();
    println!(
        "B9-01 refusing side: stop={:?} unreconciled={:?} overshoot={}",
        report.stop, report.unreconciled, report.reconciliation_overshoot
    );
    assert!(
        !report.is_complete(),
        "a missing candidate forbids completion"
    );
    assert_eq!(
        report.unreconciled,
        vec![pair()],
        "the report NAMES the candidate that never got a row"
    );
    // The gained pool's row is applied in the batch the guard then refuses, so the
    // store may hold one or two subjects here; the refusing claim is the identity
    // list, and the overshoot side is asserted in the completing test.
    assert!(
        !report.unreconciled.is_empty(),
        "the refusal carries identities, not a count"
    );
}

/// The counter-side: once the candidate has its row, the overshoot is the only
/// difference and the run DOES complete -- recorded, not blocking. The gained pool
/// is served as state but omitted from the factory enumeration, so its row can only
/// come from its own `PairCreated` and the census count stays one short of the store.
#[test]
fn a_gained_pool_alone_does_not_block_completion() {
    let (_dir, path, exchange_id) = seeded_v2();
    let mut state = StubState::new(CHAIN as u64, 88, vec![stub_pool()]);
    state.honor_log_address_filter = true;
    let gained = Address::repeat_byte(0xb2);
    let mut gained_pool = stub_pool();
    gained_pool.pool = gained;
    state.pools.push(gained_pool);
    state.omitted_from_enumeration.push(gained);
    state.logs.push(common::bootstrap_node::v2_pair_created_log(
        FACTORY,
        gained,
        Address::repeat_byte(0x01),
        Address::repeat_byte(0x02),
        80,
        1,
    ));
    let stub = StubNode::spawn(state);
    let cancel = AtomicBool::new(false);
    let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
    let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
    let report = run_exchange_sync(
        &updater,
        provider(&stub),
        &spec(exchange_id),
        None,
        &cancel,
        plan(),
    )
    .unwrap();
    println!(
        "B9-01 completing side: stop={:?} unreconciled={:?} overshoot={}",
        report.stop, report.unreconciled, report.reconciliation_overshoot
    );
    assert!(report.unreconciled.is_empty(), "no candidate is missing");
    assert_eq!(report.stop, RunStop::Complete);
    assert_eq!(
        report.view.total(),
        2,
        "the pair absent from the census is registered from its PairCreated"
    );
    assert!(
        report.reconciliation_overshoot > 0,
        "the gained pool is recorded as overshoot"
    );
}

/// RED-GREEN fixture, the completing side: a fresh exchange at a head ABOVE the
/// retired lookback must reach `Complete`. Below height 5 000 the old predicate and
/// the scan's own bound agree, which is why every existing positive fixture sits at
/// 88..198 and could not tell the two apart.
#[test]
fn a_fresh_exchange_above_five_thousand_completes() {
    const HIGH: u64 = 6_100;
    let (_dir, path, exchange_id) = empty_exchange_v2();
    let mut state = StubState::new(CHAIN as u64, HIGH, vec![stub_pool()]);
    state.honor_log_address_filter = true;
    state.logs.push(common::bootstrap_node::v2_pair_created_log(
        FACTORY,
        pair(),
        Address::repeat_byte(0x01),
        Address::repeat_byte(0x02),
        HIGH - 3,
        1,
    ));
    let stub = StubNode::spawn(state);
    let cancel = AtomicBool::new(false);
    let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
    let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
    let report = run_exchange_sync(
        &updater,
        provider(&stub),
        &spec(exchange_id),
        Some(HIGH),
        &cancel,
        plan(),
    )
    .unwrap();
    println!(
        "RED-GREEN completing side head={HIGH} stop={:?} total={} overshoot={}",
        report.stop,
        report.view.total(),
        report.reconciliation_overshoot
    );
    assert_eq!(report.view.total(), 1, "the candidate was discovered");
    assert_eq!(
        report.stop,
        RunStop::Complete,
        "a fresh run above 5 000 completes"
    );
}

/// The refusing side at the same head: a factory candidate with no committed row
/// must still forbid completion above 5 000, or the completing fixture above would
/// be satisfied by a guard that never refuses.
#[test]
fn an_unreconciled_candidate_above_five_thousand_is_refused() {
    const HIGH: u64 = 6_100;
    let (_dir, path, exchange_id) = empty_exchange_v2();
    let mut state = StubState::new(CHAIN as u64, HIGH, vec![stub_pool()]);
    state.honor_log_address_filter = true;
    // The factory lists `pair()`; no creation log is served for it, so it never gets
    // a row and stays an unreconciled candidate.
    let stub = StubNode::spawn(state);
    let cancel = AtomicBool::new(false);
    let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
    let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
    let report = run_exchange_sync(
        &updater,
        provider(&stub),
        &spec(exchange_id),
        Some(HIGH),
        &cancel,
        plan(),
    )
    .unwrap();
    println!(
        "RED-GREEN refusing side head={HIGH} stop={:?} unreconciled={:?}",
        report.stop, report.unreconciled
    );
    assert!(
        report.unreconciled == vec![pair()],
        "the candidate is named"
    );
    assert!(
        matches!(report.stop, RunStop::DiscoveryIncomplete { .. }),
        "a missing candidate is refused above 5 000 too"
    );
}
/// F3, the V4 half-discovery shape: two pools exist, but only ONE `Initialize` is
/// served. V4 enumerates nothing, so the omitted pool cannot be named as a candidate
/// and the run has no way to notice its absence.
#[test]
#[ignore = "RED: a V4 run that never sees the second pool's Initialize reports Complete with that pool silently absent (stop=Complete, total=1, unreconciled=[]); V4 enumerates nothing, so nothing can name the omission"]
fn a_v4_half_discovered_pool_is_not_silently_absent() {
    let (_dir, path, exchange_id) = seeded_v4_empty();
    let mut state = StubState::new(CHAIN as u64, 6_084, Vec::new());
    state.honor_log_address_filter = true;
    state.v4_pools = vec![v4_stub_pool()];
    state.logs.push(common::bootstrap_node::v4_initialize_log(
        MANAGER,
        &v4_key(),
        alloy::primitives::U256::from(1_u8) << 96,
        0,
        6_080,
        0,
    ));
    // A SECOND pool exists on the manager, and its Initialize is NOT served.
    let stub = StubNode::spawn(state);
    let cancel = AtomicBool::new(false);
    let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
    let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
    let report = run_exchange_sync(
        &updater,
        provider(&stub),
        &v4_spec(exchange_id),
        None,
        &cancel,
        plan(),
    )
    .unwrap();
    println!(
        "F3 v4 half-discovery head=6084 stop={:?} total={} unreconciled={:?}",
        report.stop,
        report.view.total(),
        report.unreconciled
    );
    assert!(
        !report.is_complete(),
        "a pool whose Initialize was never served must not be silently absent"
    );
}

/// The positive control: a factory that reports NO candidate and a store with no
/// pool is legitimately complete — emptiness must still be allowed to be success.
#[test]
fn an_empty_factory_is_still_legitimately_complete() {
    let (_dir, path, exchange_id) = empty_exchange_v2();
    let mut state = StubState::new(CHAIN as u64, 88, Vec::new());
    state.honor_log_address_filter = true;
    let stub = StubNode::spawn(state);
    let cancel = AtomicBool::new(false);
    let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
    let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
    let report = run_exchange_sync(
        &updater,
        provider(&stub),
        &spec(exchange_id),
        None,
        &cancel,
        plan(),
    )
    .unwrap();
    assert_eq!(report.view.total(), 0);
    assert!(
        report.is_complete(),
        "an empty factory is complete: {:?}",
        report.stop
    );
    assert_eq!(report.stop, RunStop::Complete);
}

/// B9R2-C2, the resumed shape with the DURABLE claim recorded honestly: a first run
/// at the head discovers from block 0 (which records `discovered_from_genesis`), the
/// cursors are then rolled back below the head, and the SECOND run is a genuine
/// resumed run whose scan starts at its coverage. It must still complete.
#[test]
fn a_resumed_run_above_five_thousand_completes() {
    const HIGH: u64 = 6_100;
    let (_dir, path, exchange_id) = seeded_v2();

    // First run: fresh, so discovery begins at block 0 and the durable claim is made.
    {
        let stub = StubNode::spawn(StubState::new(CHAIN as u64, HIGH, vec![stub_pool()]));
        let cancel = AtomicBool::new(false);
        let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
        let first = run_exchange_sync(
            &updater,
            provider(&stub),
            &spec(exchange_id),
            Some(HIGH),
            &cancel,
            plan(),
        )
        .unwrap();
        assert_eq!(
            first.stop,
            RunStop::Complete,
            "the first run establishes coverage"
        );
    }
    {
        // The durable claim the first run made, ASSERTED rather than inferred.
        let conn = rusqlite::Connection::open(&path).unwrap();
        let claim: Option<i64> = conn
            .query_row(
                "SELECT (SELECT covered_from_genesis FROM exchange_discovery_state \
                         WHERE exchange_id = ?1)",
                rusqlite::params![exchange_id],
                |row| row.get(0),
            )
            .unwrap();
        println!("B9R2-C2 durable claim after the first pass: {claim:?}");
        assert_eq!(claim, Some(1), "the first run records the coverage claim");
    }
    {
        // Roll the cursor back so the second run is resumed, not current.
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute(
            "UPDATE pool_sync_cursors SET synced_through_block = ?1, synced_through_hash = ?2              WHERE subject_kind = 'pool' AND subject_id = 1",
            rusqlite::params![
                i64::try_from(HIGH).unwrap() - 5,
                common::bootstrap_node::block_hash(HIGH - 5)
            ],
        )
        .unwrap();
    }

    let stub = StubNode::spawn(StubState::new(CHAIN as u64, HIGH, vec![stub_pool()]));
    let cancel = AtomicBool::new(false);
    let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
    let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
    let report = run_exchange_sync(
        &updater,
        provider(&stub),
        &spec(exchange_id),
        Some(HIGH),
        &cancel,
        plan(),
    )
    .unwrap();
    println!(
        "B9R2-C2 resumed head={HIGH} stop={:?} unreconciled={:?}",
        report.stop, report.unreconciled
    );
    assert_eq!(
        report.stop,
        RunStop::Complete,
        "a resumed run must be able to finish"
    );
}

/// B9R2-C2, the fully synced shape: the first run leaves the cursors current at the
/// head, so the second run has nothing outstanding and no rescan to hide behind.
#[test]
fn a_fully_synced_resumed_run_completes() {
    const HIGH: u64 = 6_100;
    let (_dir, path, exchange_id) = seeded_v2();
    for pass in 0..2 {
        if pass == 1 {
            let conn = rusqlite::Connection::open(&path).unwrap();
            let claim: Option<i64> = conn
                .query_row(
                    "SELECT (SELECT covered_from_genesis FROM exchange_discovery_state \
                             WHERE exchange_id = ?1)",
                    rusqlite::params![exchange_id],
                    |row| row.get(0),
                )
                .unwrap();
            println!("B9R2-C2 durable claim before the resumed pass: {claim:?}");
            assert_eq!(claim, Some(1), "pass 0 recorded the claim durably");
        }
        let stub = StubNode::spawn(StubState::new(CHAIN as u64, HIGH, vec![stub_pool()]));
        let cancel = AtomicBool::new(false);
        let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
        let report = run_exchange_sync(
            &updater,
            provider(&stub),
            &spec(exchange_id),
            Some(HIGH),
            &cancel,
            plan(),
        )
        .unwrap();
        println!(
            "B9R2-C2 current-cursor pass={pass} head={HIGH} stop={:?} unreconciled={:?}",
            report.stop, report.unreconciled
        );
        assert_eq!(
            report.stop,
            RunStop::Complete,
            "a run with nothing outstanding must finish"
        );
    }
}

fn v2_projection(path: &std::path::Path, exchange_id: i64) -> ProjectionId {
    ProjectionId::pool_exchange(path, CHAIN, exchange_id).unwrap()
}

fn load_run_record(
    path: &std::path::Path,
    projection: &ProjectionId,
) -> degenbot_db::sync::RunRecord {
    let registry = RunRegistry::new(path).unwrap();
    let conn = Connection::open(path).unwrap();
    registry.load(&conn, projection).unwrap().unwrap()
}

#[test]
fn coordinator_run_records_outcome_heartbeat_checkpoint_and_releases_fence() {
    let (_dir, path, exchange_id) = seeded_v2();
    let stub = StubNode::spawn(StubState::new(CHAIN as u64, 88, vec![stub_pool()]));
    let cancel = AtomicBool::new(false);
    let projection = v2_projection(&path, exchange_id);
    let first = {
        let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
        run_exchange_sync(
            &updater,
            provider(&stub),
            &spec(exchange_id),
            Some(88),
            &cancel,
            plan(),
        )
        .unwrap()
    };
    assert_eq!(first.stop, RunStop::Complete);
    let record = load_run_record(&path, &projection);
    assert_eq!(record.mode, Some(RecordedMode::Runnable(Mode::Continuous)));
    assert_eq!(record.lifecycle, Lifecycle::Stopped);
    assert_eq!(record.stop_reason, Some(StopReason::TargetComplete));
    assert_eq!(record.disposition, TerminalDisposition::Clean);
    assert!(
        record.fence.is_some(),
        "the run records the held fence identity"
    );
    assert!(record.heartbeat_at_ms.is_some());
    assert!(record.started_at_ms.is_some());
    assert!(record.stopped_at_ms.is_some());
    assert!(
        record
            .evidence
            .checkpoint
            .as_deref()
            .is_some_and(|value| value.starts_with("snapshot:") || value.starts_with("coverage:")),
        "a committed step records checkpoint evidence: {:?}",
        record.evidence
    );
    assert!(record.observed_head.is_some());
    let first_run = record.run_id;

    // The fence was released cleanly, so a second run is admitted and
    // supersedes the completed record.
    let second = {
        let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
        run_exchange_sync(
            &updater,
            provider(&stub),
            &spec(exchange_id),
            Some(88),
            &cancel,
            plan(),
        )
        .unwrap()
    };
    assert_eq!(second.stop, RunStop::Complete);
    let next = load_run_record(&path, &projection);
    assert_ne!(next.run_id, first_run);
    assert_eq!(next.predecessor_run_id, first_run);
    assert_eq!(next.lifecycle, Lifecycle::Stopped);
    assert_eq!(next.stop_reason, Some(StopReason::TargetComplete));
}

#[test]
fn second_writer_is_refused_before_any_rpc_or_projection_write() {
    let (_dir, path, exchange_id) = seeded_v2();
    let stub = StubNode::spawn(StubState::new(CHAIN as u64, 88, vec![stub_pool()]));
    let cancel = AtomicBool::new(false);
    let projection = v2_projection(&path, exchange_id);
    let held = ProjectionWriterGuard::acquire(&path, std::slice::from_ref(&projection)).unwrap();
    let before_cursors: i64 = Connection::open(&path)
        .unwrap()
        .query_row("SELECT COUNT(*) FROM pool_sync_cursors", [], |row| {
            row.get(0)
        })
        .unwrap();
    let error = {
        let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
        run_exchange_sync(
            &updater,
            provider(&stub),
            &spec(exchange_id),
            Some(88),
            &cancel,
            plan(),
        )
        .unwrap_err()
    };
    assert!(
        matches!(
            error,
            CoordinatorRunError::Fence(SyncError::MarketHeld { .. })
        ),
        "a held projection refuses loudly before work: {error}"
    );
    assert_eq!(stub.state().requests, 0, "no RPC was issued");
    let conn = Connection::open(&path).unwrap();
    let after_cursors: i64 = conn
        .query_row("SELECT COUNT(*) FROM pool_sync_cursors", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(
        after_cursors, before_cursors,
        "no projection row was written"
    );
    let records: i64 = conn
        .query_row("SELECT COUNT(*) FROM updater_run_registry", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(records, 0, "the refused writer created no run record");
    drop(held);
    let report = {
        let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
        run_exchange_sync(
            &updater,
            provider(&stub),
            &spec(exchange_id),
            Some(88),
            &cancel,
            plan(),
        )
        .unwrap()
    };
    assert_eq!(report.stop, RunStop::Complete);
}

#[test]
fn cancelled_run_records_cancelled_and_allows_resume() {
    let (_dir, path, exchange_id) = seeded_v2();
    let stub = StubNode::spawn(StubState::new(CHAIN as u64, 88, vec![stub_pool()]));
    let projection = v2_projection(&path, exchange_id);
    let cancel = AtomicBool::new(true);
    {
        let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
        let report = run_exchange_sync(
            &updater,
            provider(&stub),
            &spec(exchange_id),
            Some(88),
            &cancel,
            plan(),
        )
        .unwrap();
        assert_eq!(report.stop, RunStop::Cancelled);
    }
    let record = load_run_record(&path, &projection);
    assert_eq!(record.lifecycle, Lifecycle::Stopped);
    assert_eq!(record.stop_reason, Some(StopReason::Cancelled));
    assert_eq!(record.disposition, TerminalDisposition::Clean);
    assert_eq!(record.last_error, None);
    assert!(
        record.record_version >= 3,
        "Stopping was recorded before Stopped"
    );

    let cancel = AtomicBool::new(false);
    let report = {
        let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
        run_exchange_sync(
            &updater,
            provider(&stub),
            &spec(exchange_id),
            Some(88),
            &cancel,
            plan(),
        )
        .unwrap()
    };
    assert_eq!(report.stop, RunStop::Complete);
}

#[test]
fn crashed_active_record_releases_fence_and_next_run_supersedes_it() {
    let (_dir, path, exchange_id) = seeded_v2();
    let projection = v2_projection(&path, exchange_id);
    let crashed_run = {
        let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
        let run = PoolCoordinatorRun::acquire(
            &updater,
            std::slice::from_ref(&projection),
            &RunStart {
                mode: Mode::Continuous,
                target_spec: Some(String::from("forever")),
                family: Some(String::from("pool")),
                pending_action_resolved: false,
                now_ms: 10,
            },
        )
        .unwrap();
        let id = run.run_id();
        assert_eq!(run.records()[0].lifecycle, Lifecycle::Starting);
        // Drop without stop simulates a crash: the fence is released, while
        // the active record remains as recovery evidence.
        drop(run);
        id
    };
    let active = load_run_record(&path, &projection);
    assert!(active.is_active());
    assert_eq!(active.run_id, Some(crashed_run));
    let stub = StubNode::spawn(StubState::new(CHAIN as u64, 88, vec![stub_pool()]));
    let cancel = AtomicBool::new(false);
    let report = {
        let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
        run_exchange_sync(
            &updater,
            provider(&stub),
            &spec(exchange_id),
            Some(88),
            &cancel,
            plan(),
        )
        .unwrap()
    };
    assert_eq!(report.stop, RunStop::Complete);
    let ended = load_run_record(&path, &projection);
    assert_eq!(ended.predecessor_run_id, Some(crashed_run));
    assert_eq!(ended.stop_reason, Some(StopReason::TargetComplete));
}

#[test]
fn intervention_record_blocks_admission_until_clear_updater() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("blocked-run.db");
    let exchange_id = {
        let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
        db.upsert_exchange(CHAIN, "uniswap_v4", Address::repeat_byte(0x44), None)
            .unwrap()
            .id
    };
    let projection = ProjectionId::pool_exchange(&path, CHAIN, exchange_id).unwrap();
    let cancel = AtomicBool::new(false);
    let exchange = ExchangeSpec {
        id: exchange_id,
        chain_id: CHAIN,
        name: String::from("uniswap_v4"),
        factory: Address::repeat_byte(0x44),
        family: PoolFamily::V4,
        event_topic: B256::ZERO,
        fee_denominator: 1_000_000,
        v2_fee_token: None,
        rpc_fee_call: None,
    };
    let error = {
        let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
        run_exchange_sync(
            &updater,
            provider(&StubNode::spawn(StubState::new(CHAIN as u64, 88, vec![]))),
            &exchange,
            None,
            &cancel,
            plan(),
        )
        .unwrap_err()
    };
    assert!(matches!(
        error,
        CoordinatorRunError::MissingPoolManager { .. }
    ));
    let blocked = load_run_record(&path, &projection);
    assert_eq!(
        blocked.stop_reason,
        Some(StopReason::ObservationUnavailable)
    );
    assert_eq!(
        blocked.disposition,
        TerminalDisposition::InterventionRequired
    );
    assert_eq!(blocked.lifecycle, Lifecycle::Stopped);
    let refused = {
        let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
        run_exchange_sync(
            &updater,
            provider(&StubNode::spawn(StubState::new(CHAIN as u64, 88, vec![]))),
            &exchange,
            None,
            &cancel,
            plan(),
        )
        .unwrap_err()
    };
    assert!(
        matches!(&refused, CoordinatorRunError::Fence(SyncError::ClearRequired { declared, .. }) if *declared == DeclaredClear::ClearUpdater),
        "an InterventionRequired record blocks a new run until cleared: {refused}"
    );
    let clearance: ClearAck = RunRegistry::new(&path)
        .unwrap()
        .acknowledge_updater(&projection, "test clear", 20)
        .unwrap()
        .acknowledgement()
        .clone();
    assert_eq!(
        clearance.record_version,
        blocked.record_version + 1,
        "the acknowledgement pins the version its own write produced"
    );
    let after_clear = {
        let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
        run_exchange_sync(
            &updater,
            provider(&StubNode::spawn(StubState::new(CHAIN as u64, 88, vec![]))),
            &exchange,
            None,
            &cancel,
            plan(),
        )
        .unwrap_err()
    };
    assert!(
        matches!(after_clear, CoordinatorRunError::MissingPoolManager { .. }),
        "the clear admits the run again: {after_clear}"
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "the multi-exchange scenario sets up two exchanges, a stub, and both sorted-refusal assertions as one evidence flow"
)]
fn multi_exchange_run_acquires_sorted_guards_one_run_identity_and_refuses_a_peer() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("multi-exchange.db");
    let factory_one = Address::repeat_byte(0xa1);
    let factory_two = Address::repeat_byte(0xa2);
    let pair_one = Address::repeat_byte(0xb1);
    let pair_two = Address::repeat_byte(0xb2);
    let (exchange_one, exchange_two) = {
        let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let one = db
            .upsert_exchange(CHAIN, "uniswap_v2", factory_one, None)
            .unwrap();
        let two = db
            .upsert_exchange(CHAIN, "pancakeswap_v2", factory_two, None)
            .unwrap();
        let conn = db.lock();
        for (id, token) in [(1, 0x01), (2, 0x02), (3, 0x03), (4, 0x04)] {
            conn.execute(
                "INSERT INTO erc20_tokens (id, chain, address, name, symbol, decimals) \
                 VALUES (?1, ?2, ?3, 'T', 'T', 18)",
                params![id, CHAIN, Address::repeat_byte(token).to_checksum(None)],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO pools (id, address, chain, kind, token0_id, token1_id, exchange_id) \
             VALUES (1, ?1, ?2, 'uniswap_v2', 1, 2, ?3), (2, ?4, ?2, 'pancakeswap_v2', 3, 4, ?5)",
            params![
                pair_one.to_checksum(None),
                CHAIN,
                one.id,
                pair_two.to_checksum(None),
                two.id
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO uniswap_v2_pools (pool_id, fee_token0, fee_token1, fee_denominator) \
             VALUES (1, 3, 3, 1000)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO pancakeswap_v2_pools (pool_id, fee_token0, fee_token1, fee_denominator) \
             VALUES (2, 3, 3, 1000)",
            [],
        )
        .unwrap();
        (one.id, two.id)
    };
    let mut pool_one = stub_pool();
    pool_one.pool = pair_one;
    pool_one.factory = factory_one;
    let mut pool_two = stub_pool();
    pool_two.pool = pair_two;
    pool_two.factory = factory_two;
    pool_two.token0 = Address::repeat_byte(0x03);
    pool_two.token1 = Address::repeat_byte(0x04);
    let stub = StubNode::spawn(StubState::new(CHAIN as u64, 88, vec![pool_one, pool_two]));
    let mut spec_one = spec(exchange_one);
    spec_one.factory = factory_one;
    let mut spec_two = spec(exchange_two);
    spec_two.name = String::from("pancakeswap_v2");
    spec_two.factory = factory_two;
    let cancel = AtomicBool::new(false);
    let projection_one = v2_projection(&path, exchange_one);
    let projection_two = v2_projection(&path, exchange_two);
    let reports = {
        let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
        run_exchanges_sync(
            &updater,
            provider(&stub),
            &[spec_two.clone(), spec_one.clone()],
            Some(88),
            &cancel,
            plan(),
        )
        .unwrap()
    };
    assert_eq!(reports.len(), 2);
    assert!(reports
        .iter()
        .all(|report| report.stop == RunStop::Complete));
    let record_one = load_run_record(&path, &projection_one);
    let record_two = load_run_record(&path, &projection_two);
    assert_eq!(record_one.run_id, record_two.run_id);
    assert_eq!(record_one.writer_epoch, record_two.writer_epoch);
    assert_eq!(record_one.stop_reason, Some(StopReason::TargetComplete));
    assert_eq!(record_two.stop_reason, Some(StopReason::TargetComplete));

    // Acquisition sorts the scopes regardless of caller order and holds the
    // whole set; a peer naming the same scopes in the opposite order is
    // refused by the bounded acquisition instead of deadlocking or partially
    // acquiring.
    let started = std::time::Instant::now();
    let guard =
        ProjectionWriterGuard::acquire(&path, &[projection_two.clone(), projection_one.clone()])
            .unwrap();
    let keys: Vec<String> = guard
        .scopes()
        .iter()
        .map(|scope| scope.projection.key())
        .collect();
    let mut sorted = keys.clone();
    sorted.sort();
    assert_eq!(
        keys, sorted,
        "multi-exchange guards are acquired in sorted order"
    );
    assert!(started.elapsed() < std::time::Duration::from_secs(2));
    let refused = ProjectionWriterGuard::acquire(&path, &[projection_one, projection_two]);
    assert!(matches!(refused, Err(SyncError::MarketHeld { .. })));
    drop(guard);
}

#[test]
fn forever_run_reaches_idle_records_checkpoint_and_stops_cooperatively() {
    let (_dir, path, exchange_id) = seeded_v2();
    let stub = StubNode::spawn(StubState::new(CHAIN as u64, 88, vec![stub_pool()]));
    let cancel = std::sync::Arc::new(AtomicBool::new(false));
    let stopper = std::sync::Arc::clone(&cancel);
    let thread = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(250));
        stopper.store(true, std::sync::atomic::Ordering::Release);
    });
    let projection = v2_projection(&path, exchange_id);
    let report = {
        let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
        run_exchange_forever(
            &updater,
            provider(&stub),
            &spec(exchange_id),
            cancel.as_ref(),
            plan(),
            std::time::Duration::from_millis(10),
        )
        .unwrap()
    };
    thread.join().unwrap();
    assert_eq!(report.stop, RunStop::Cancelled);
    let record = load_run_record(&path, &projection);
    assert_eq!(record.lifecycle, Lifecycle::Stopped);
    assert_eq!(record.stop_reason, Some(StopReason::Cancelled));
    assert_eq!(record.disposition, TerminalDisposition::Clean);
    assert!(
        record
            .evidence
            .checkpoint
            .as_deref()
            .is_some_and(|checkpoint| {
                checkpoint.starts_with("idle:")
                    || checkpoint.starts_with("snapshot:")
                    || checkpoint.starts_with("coverage:")
                    || checkpoint.starts_with("caught_up:")
            }),
        "Forever records a step or idle checkpoint: {:?}",
        record.evidence
    );
    assert!(record.observed_head.is_some());
    assert!(record.record_version >= 4);
    assert!(
        report.scan_frontier.is_some(),
        "Forever report exposes the durable scan frontier"
    );
    assert!(report.last_head.is_some());
    // The fence is released after the cooperative stop, so a later one-shot
    // run is admitted immediately.
    let cancel = AtomicBool::new(false);
    let report = {
        let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
        run_exchange_sync(
            &updater,
            provider(&stub),
            &spec(exchange_id),
            Some(88),
            &cancel,
            plan(),
        )
        .unwrap()
    };
    assert_eq!(report.stop, RunStop::Complete);
}

#[test]
fn forever_preparation_error_terminalizes_record_and_releases_fence() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("forever-prep-v4.db");
    let exchange_id = {
        let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
        db.upsert_exchange(CHAIN, "uniswap_v4", Address::repeat_byte(0x44), None)
            .unwrap()
            .id
    };
    let projection = ProjectionId::pool_exchange(&path, CHAIN, exchange_id).unwrap();
    let exchange = ExchangeSpec {
        id: exchange_id,
        chain_id: CHAIN,
        name: String::from("uniswap_v4"),
        factory: Address::repeat_byte(0x44),
        family: PoolFamily::V4,
        event_topic: B256::ZERO,
        fee_denominator: 1_000_000,
        v2_fee_token: None,
        rpc_fee_call: None,
    };
    let cancel = AtomicBool::new(false);
    let stub = StubNode::spawn(StubState::new(CHAIN as u64, 88, vec![]));
    let error = {
        let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
        run_exchange_forever(
            &updater,
            provider(&stub),
            &exchange,
            &cancel,
            plan(),
            std::time::Duration::from_millis(5),
        )
        .unwrap_err()
    };
    assert!(matches!(
        error,
        CoordinatorRunError::MissingPoolManager { .. }
    ));
    let record = load_run_record(&path, &projection);
    assert_eq!(record.lifecycle, Lifecycle::Stopped);
    assert_eq!(record.stop_reason, Some(StopReason::ObservationUnavailable));
    assert_eq!(
        record.disposition,
        TerminalDisposition::InterventionRequired
    );
    assert!(
        record
            .last_error
            .as_deref()
            .is_some_and(|error| error.contains("PoolManager")),
        "terminal error evidence is recorded: {:?}",
        record.last_error
    );
    let guard = ProjectionWriterGuard::acquire(&path, std::slice::from_ref(&projection)).unwrap();
    drop(guard);
}

#[test]
fn forever_family_preparation_error_terminalizes_and_releases_fence() {
    for family in [PoolFamily::V2, PoolFamily::V3] {
        let (_dir, path, exchange_id) = seeded_v2();
        let projection = v2_projection(&path, exchange_id);
        let mut state = StubState::new(CHAIN as u64, 88, vec![stub_pool()]);
        state.factory_deployments.push((FACTORY, 100));
        if family == PoolFamily::V3 {
            // V3 now falls back on an enumeration revert; force a non-revert
            // RPC failure so the family-preparation error path is still exercised.
            state.pruned_state_below = Some(90);
        }
        let stub = StubNode::spawn(state);
        let mut exchange_spec = spec(exchange_id);
        exchange_spec.family = family;
        let cancel = AtomicBool::new(false);
        let error = {
            let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
            let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
            run_exchange_forever(
                &updater,
                provider(&stub),
                &exchange_spec,
                &cancel,
                plan(),
                std::time::Duration::from_millis(5),
            )
            .unwrap_err()
        };
        assert!(
            matches!(error, CoordinatorRunError::Census { .. }),
            "family {family:?} census failure: {error}"
        );
        let record = load_run_record(&path, &projection);
        assert_eq!(record.lifecycle, Lifecycle::Stopped);
        assert_eq!(record.stop_reason, Some(StopReason::AnchorUnavailable));
        assert_eq!(record.disposition, TerminalDisposition::Retryable);
        assert!(!record.is_active());
        assert!(record.last_error.is_some());
        let guard =
            ProjectionWriterGuard::acquire(&path, std::slice::from_ref(&projection)).unwrap();
        drop(guard);
    }
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "the two-exchange Forever scenario seeds both exchanges, a stub, a stopper observation, and the chain assertions as one evidence flow"
)]
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::range_plus_one
)]
fn multi_exchange_forever_interleaves_later_exchange_until_cancel() {
    const SECOND_POOLS: usize = 64;
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("multi-forever.db");
    let factory_one = Address::repeat_byte(0xa1);
    let factory_two = Address::repeat_byte(0xa2);
    let (exchange_one, exchange_two) = {
        let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let one = db
            .upsert_exchange(CHAIN, "uniswap_v2", factory_one, None)
            .unwrap();
        let two = db
            .upsert_exchange(CHAIN, "pancakeswap_v2", factory_two, None)
            .unwrap();
        let conn = db.lock();
        let token_count = 2 * (1 + SECOND_POOLS);
        for token in 1..=token_count {
            conn.execute(
                "INSERT INTO erc20_tokens (id, chain, address, name, symbol, decimals) \
                 VALUES (?1, ?2, ?3, 'T', 'T', 18)",
                params![
                    token as i64,
                    CHAIN,
                    Address::repeat_byte((0x10 + token) as u8).to_checksum(None)
                ],
            )
            .unwrap();
        }
        for index in 0..(1 + SECOND_POOLS) {
            let pool_id = (index + 1) as i64;
            let token0 = (2 * index + 1) as i64;
            let token1 = (2 * index + 2) as i64;
            let (exchange_id, kind, detail_table) = if index == 0 {
                (one.id, "uniswap_v2", "uniswap_v2_pools")
            } else {
                (two.id, "pancakeswap_v2", "pancakeswap_v2_pools")
            };
            conn.execute(
                "INSERT INTO pools (id, address, chain, kind, token0_id, token1_id, exchange_id) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    pool_id,
                    Address::repeat_byte((0x80 + index) as u8).to_checksum(None),
                    CHAIN,
                    kind,
                    token0,
                    token1,
                    exchange_id
                ],
            )
            .unwrap();
            conn.execute(
                &format!(
                    "INSERT INTO {detail_table} (pool_id, fee_token0, fee_token1, fee_denominator) \
                     VALUES (?1, 3, 3, 1000)"
                ),
                params![pool_id],
            )
            .unwrap();
        }
        (one.id, two.id)
    };
    let stub_pools = |factory: Address, offset: usize, count: usize| -> Vec<StubPool> {
        (0..count)
            .map(|index| {
                let global = offset + index;
                StubPool {
                    pool: Address::repeat_byte((0x80 + global) as u8),
                    token0: Address::repeat_byte((0x10 + 2 * global + 1) as u8),
                    token1: Address::repeat_byte((0x10 + 2 * global + 2) as u8),
                    factory,
                    reserves: (1_000, 2_000, 1_700_000_100),
                    solidly: None,
                    ticks: vec![],
                    tick_spacing: 60,
                    sqrt_price: 1_u128 << 96,
                    v3_fee: None,
                }
            })
            .collect()
    };
    let mut pools = stub_pools(factory_one, 0, 1);
    pools.extend(stub_pools(factory_two, 1, SECOND_POOLS));
    let stub = StubNode::spawn(StubState::new(CHAIN as u64, 88, pools));
    let mut spec_one = spec(exchange_one);
    spec_one.factory = factory_one;
    let mut spec_two = spec(exchange_two);
    spec_two.name = String::from("pancakeswap_v2");
    spec_two.factory = factory_two;
    let cancel = std::sync::Arc::new(AtomicBool::new(false));
    let projection_one = v2_projection(&path, exchange_one);
    let stopper_cancel = std::sync::Arc::clone(&cancel);
    let stopper_path = path.clone();
    let stopper_projection = projection_one.clone();
    let stopper = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let first_idle = RunRegistry::new(&stopper_path)
                .ok()
                .and_then(|registry| {
                    let conn = Connection::open(&stopper_path).ok()?;
                    registry.load(&conn, &stopper_projection).ok().flatten()
                })
                .is_some_and(|record| {
                    record
                        .evidence
                        .checkpoint
                        .as_deref()
                        .is_some_and(|checkpoint| checkpoint.starts_with("idle:"))
                });
            let second_snapshots: i64 = Connection::open(&stopper_path)
                .unwrap()
                .query_row(
                    "SELECT COUNT(*) FROM pool_sync_cursors c \
                     JOIN pools p ON p.id = c.subject_id \
                     WHERE p.exchange_id = ?1 AND c.snapshot_block IS NOT NULL",
                    params![exchange_two],
                    |row| row.get(0),
                )
                .unwrap_or(0);
            if (first_idle && second_snapshots > 0) || std::time::Instant::now() >= deadline {
                stopper_cancel.store(true, std::sync::atomic::Ordering::Release);
                return second_snapshots;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    });
    let reports = {
        let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
        run_exchanges_forever(
            &updater,
            provider(&stub),
            &[spec_one, spec_two],
            cancel.as_ref(),
            plan(),
            std::time::Duration::from_millis(1),
        )
        .unwrap()
    };
    let second_snapshots = stopper.join().unwrap();
    assert_eq!(reports.len(), 2);
    assert!(reports
        .iter()
        .all(|report| report.stop == RunStop::Cancelled));
    assert!(
        second_snapshots > 0 && second_snapshots < SECOND_POOLS as i64,
        "the later exchange committed while the first was idle and still had work: {second_snapshots}/{SECOND_POOLS}"
    );
    let record_one = load_run_record(&path, &projection_one);
    let record_two = load_run_record(&path, &v2_projection(&path, exchange_two));
    assert_eq!(record_one.stop_reason, Some(StopReason::Cancelled));
    assert_eq!(record_two.stop_reason, Some(StopReason::Cancelled));
    assert_eq!(record_one.lifecycle, Lifecycle::Stopped);
    assert_eq!(record_two.lifecycle, Lifecycle::Stopped);
    assert!(
        record_one
            .evidence
            .checkpoint
            .as_deref()
            .is_some_and(|checkpoint| checkpoint.starts_with("idle:")),
        "the idle exchange keeps its own truthful evidence: {:?}",
        record_one.evidence
    );
}

#[test]
fn an_empty_factory_with_explicit_ceiling_completes() {
    let (_dir, path, exchange_id) = empty_exchange_v2();
    let mut state = StubState::new(CHAIN as u64, 88, Vec::new());
    state.honor_log_address_filter = true;
    let stub = StubNode::spawn(state);
    let cancel = AtomicBool::new(false);
    let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
    let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
    let report = run_exchange_sync(
        &updater,
        provider(&stub),
        &spec(exchange_id),
        Some(88),
        &cancel,
        plan(),
    )
    .unwrap();
    assert_eq!(report.view.total(), 0);
    assert!(
        report.scan_frontier.is_some(),
        "the report exposes the durable scan frontier"
    );
    assert!(report.last_head.is_some());
    assert_eq!(
        report.stop,
        RunStop::Complete,
        "an empty factory completes for an explicit ceiling"
    );
}

#[test]
fn empty_forever_records_idle_and_waits_for_poll_interval() {
    let (_dir, path, exchange_id) = empty_exchange_v2();
    let mut state = StubState::new(CHAIN as u64, 88, Vec::new());
    state.honor_log_address_filter = true;
    let stub = StubNode::spawn(state);
    let cancel = std::sync::Arc::new(AtomicBool::new(false));
    let projection = v2_projection(&path, exchange_id);
    let stopper_path = path.clone();
    let stopper_projection = projection.clone();
    let stopper_cancel = std::sync::Arc::clone(&cancel);
    let stopper = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            let idle = RunRegistry::new(&stopper_path)
                .ok()
                .and_then(|registry| {
                    let conn = Connection::open(&stopper_path).ok()?;
                    registry.load(&conn, &stopper_projection).ok().flatten()
                })
                .is_some_and(|record| {
                    record
                        .evidence
                        .checkpoint
                        .as_deref()
                        .is_some_and(|checkpoint| checkpoint.starts_with("idle:"))
                });
            if idle || std::time::Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        std::thread::sleep(std::time::Duration::from_millis(15));
        stopper_cancel.store(true, std::sync::atomic::Ordering::Release);
    });
    let started = std::time::Instant::now();
    let report = {
        let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
        run_exchange_forever(
            &updater,
            provider(&stub),
            &spec(exchange_id),
            cancel.as_ref(),
            plan(),
            std::time::Duration::from_millis(120),
        )
        .unwrap()
    };
    let elapsed = started.elapsed();
    stopper.join().unwrap();
    assert_eq!(report.stop, RunStop::Cancelled);
    assert!(
        elapsed >= std::time::Duration::from_millis(80),
        "empty Forever entered the polling sleep instead of busy-spinning: {elapsed:?}"
    );
    let requests = stub.state().requests;
    assert!(
        requests < 50,
        "empty Forever stopped issuing continuous head RPCs while idle: {requests} requests"
    );
    let record = load_run_record(&path, &projection);
    assert_eq!(record.stop_reason, Some(StopReason::Cancelled));
    assert_eq!(record.lifecycle, Lifecycle::Stopped);
    assert!(
        record
            .evidence
            .checkpoint
            .as_deref()
            .is_some_and(|checkpoint| checkpoint.starts_with("idle:")),
        "empty Forever records Following/idle checkpoint evidence: {:?}",
        record.evidence
    );
}

#[test]
fn chain_empty_forever_members_share_idle_poll_sleep() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("empty-chain-forever.db");
    let factory_one = Address::repeat_byte(0xa1);
    let factory_two = Address::repeat_byte(0xa2);
    let (exchange_one, exchange_two) = {
        let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let one = db
            .upsert_exchange(CHAIN, "uniswap_v2", factory_one, None)
            .unwrap();
        let two = db
            .upsert_exchange(CHAIN, "pancakeswap_v2", factory_two, None)
            .unwrap();
        (one.id, two.id)
    };
    let stub = StubNode::spawn(StubState::new(CHAIN as u64, 88, Vec::new()));
    let mut spec_one = spec(exchange_one);
    spec_one.factory = factory_one;
    let mut spec_two = spec(exchange_two);
    spec_two.name = String::from("pancakeswap_v2");
    spec_two.factory = factory_two;
    let cancel = std::sync::Arc::new(AtomicBool::new(false));
    let projection_one = v2_projection(&path, exchange_one);
    let projection_two = v2_projection(&path, exchange_two);
    let stopper_path = path.clone();
    let stopper_one = projection_one.clone();
    let stopper_two = projection_two.clone();
    let stopper_cancel = std::sync::Arc::clone(&cancel);
    let stopper = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            let idle = |projection: &ProjectionId| {
                RunRegistry::new(&stopper_path)
                    .ok()
                    .and_then(|registry| {
                        let conn = Connection::open(&stopper_path).ok()?;
                        registry.load(&conn, projection).ok().flatten()
                    })
                    .is_some_and(|record| {
                        record
                            .evidence
                            .checkpoint
                            .as_deref()
                            .is_some_and(|checkpoint| checkpoint.starts_with("idle:"))
                    })
            };
            if (idle(&stopper_one) && idle(&stopper_two)) || std::time::Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        std::thread::sleep(std::time::Duration::from_millis(15));
        stopper_cancel.store(true, std::sync::atomic::Ordering::Release);
    });
    let started = std::time::Instant::now();
    let reports = {
        let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
        run_exchanges_forever(
            &updater,
            provider(&stub),
            &[spec_one, spec_two],
            cancel.as_ref(),
            plan(),
            std::time::Duration::from_millis(120),
        )
        .unwrap()
    };
    let elapsed = started.elapsed();
    stopper.join().unwrap();
    assert_eq!(reports.len(), 2);
    assert!(reports
        .iter()
        .all(|report| report.stop == RunStop::Cancelled));
    assert!(
        elapsed >= std::time::Duration::from_millis(80),
        "all-idle empty chain entered the polling sleep: {elapsed:?}"
    );
    let requests = stub.state().requests;
    assert!(
        requests < 80,
        "all-idle empty chain stopped issuing continuous head RPCs: {requests} requests"
    );
    for projection in [&projection_one, &projection_two] {
        let record = load_run_record(&path, projection);
        assert_eq!(record.stop_reason, Some(StopReason::Cancelled));
        assert_eq!(record.lifecycle, Lifecycle::Stopped);
        assert!(
            record
                .evidence
                .checkpoint
                .as_deref()
                .is_some_and(|checkpoint| checkpoint.starts_with("idle:")),
            "empty chain member records idle evidence: {:?}",
            record.evidence
        );
    }
}

#[test]
fn forever_discovers_snapshots_and_catches_up_a_new_v2_pool() {
    let (_dir, path, exchange_id) = empty_exchange_v2();
    let new_pair = pair();
    let token0 = Address::repeat_byte(0x01);
    let token1 = Address::repeat_byte(0x02);
    let mut state = StubState::new(
        CHAIN as u64,
        88,
        vec![StubPool {
            pool: new_pair,
            token0,
            token1,
            factory: FACTORY,
            reserves: (1_000, 2_000, 1_700_000_100),
            solidly: None,
            ticks: vec![],
            tick_spacing: 60,
            sqrt_price: 1_u128 << 96,
            v3_fee: None,
        }],
    );
    state.honor_log_address_filter = true;
    state.logs.push(common::bootstrap_node::v2_pair_created_log(
        FACTORY, new_pair, token0, token1, 85, 1,
    ));
    let stub = StubNode::spawn(state);
    let cancel = std::sync::Arc::new(AtomicBool::new(false));
    let stopper_cancel = std::sync::Arc::clone(&cancel);
    let stopper_path = path.clone();
    let stopper = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let ready: i64 = Connection::open(&stopper_path)
                .ok()
                .and_then(|conn| {
                    conn.query_row(
                        "SELECT COUNT(*) FROM pool_sync_cursors \
                         WHERE subject_kind = 'pool' AND state = 'ready' \
                           AND snapshot_block IS NOT NULL AND synced_through_block IS NOT NULL",
                        [],
                        |row| row.get(0),
                    )
                    .ok()
                })
                .unwrap_or(0);
            if ready > 0 || std::time::Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        stopper_cancel.store(true, std::sync::atomic::Ordering::Release);
    });
    let report = {
        let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
        run_exchange_forever(
            &updater,
            provider(&stub),
            &spec(exchange_id),
            cancel.as_ref(),
            plan(),
            std::time::Duration::from_millis(5),
        )
        .unwrap()
    };
    stopper.join().unwrap();
    assert_eq!(report.stop, RunStop::Cancelled);
    assert_eq!(report.view.total(), 1, "the created pool was discovered");
    assert_eq!(report.view.ready(), 1, "the new pool reached Ready");
    assert_eq!(
        report.view.incomplete_count(),
        0,
        "the followed pool is fully caught up"
    );
    assert!(
        report.batches.iter().any(|batch| batch.subjects == 1),
        "the new pool committed through a bounded snapshot batch: {:?}",
        report.batches
    );
    assert!(report.scan_frontier.is_some());
}

#[test]
#[expect(clippy::assert_is_empty)]
fn forever_repairs_genesis_frontier_with_null_discovery_claim_by_rescanning_genesis() {
    let (_dir, path, exchange_id) = empty_exchange_v2();
    let head_block = 90_u64;
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute(
            "INSERT INTO exchange_discovery_state \
             (exchange_id, scanned_block, scanned_hash, scanned_origin) \
             VALUES (?1, ?2, ?3, 'genesis')",
            params![
                exchange_id,
                i64::try_from(head_block).unwrap(),
                common::bootstrap_node::block_hash(head_block)
            ],
        )
        .unwrap();
        let claim: Option<i64> = conn
            .query_row(
                "SELECT (SELECT covered_from_genesis FROM exchange_discovery_state \
                         WHERE exchange_id = ?1)",
                params![exchange_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            claim,
            Some(0),
            "precondition: frontier exists with no genesis claim"
        );
    }
    let mut state = StubState::new(CHAIN as u64, 88, Vec::new());
    state.honor_log_address_filter = true;
    let stub = StubNode::spawn(state);
    let cancel = std::sync::Arc::new(AtomicBool::new(false));
    let stopper_cancel = std::sync::Arc::clone(&cancel);
    let stopper_path = path.clone();
    let stopper = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let repaired: Option<i64> = Connection::open(&stopper_path).ok().and_then(|conn| {
                conn.query_row(
                    "SELECT covered_from_genesis FROM exchange_discovery_state \
                     WHERE exchange_id = ?1",
                    params![exchange_id],
                    |row| row.get(0),
                )
                .ok()
            });
            if repaired == Some(1) || std::time::Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        stopper_cancel.store(true, std::sync::atomic::Ordering::Release);
    });
    let report = {
        let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
        run_exchange_forever(
            &updater,
            provider(&stub),
            &spec(exchange_id),
            cancel.as_ref(),
            plan(),
            std::time::Duration::from_millis(5),
        )
        .unwrap()
    };
    stopper.join().unwrap();
    assert_eq!(
        report.stop,
        RunStop::Cancelled,
        "the run repaired the claim and entered steady state rather than stopping DiscoveryIncomplete"
    );
    let claim: Option<i64> = Connection::open(&path)
        .unwrap()
        .query_row(
            "SELECT covered_from_genesis FROM exchange_discovery_state \
             WHERE exchange_id = ?1",
            params![exchange_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        claim,
        Some(1),
        "a Genesis frontier without a claim recovers by rescanning genesis and recording the claim"
    );
    assert!(report.unreconciled.is_empty());
    assert!(report.scan_frontier.is_some());
}

#[test]
#[expect(clippy::too_many_lines)]
fn forever_repairs_live_cursor_null_claim_from_genesis_for_v2_v3_and_v4() {
    let head_block = 10_000_u64;
    let head_hash = common::bootstrap_node::block_hash(head_block);
    for family in [PoolFamily::V2, PoolFamily::V3, PoolFamily::V4] {
        let (dir, path, exchange_id, stub, exchange_spec) = match family {
            PoolFamily::V2 => {
                let (dir, path, exchange_id) = seeded_v2();
                let mut state = StubState::new(CHAIN as u64, 9_998, vec![stub_pool()]);
                state.honor_log_address_filter = true;
                let stub = StubNode::spawn(state);
                (dir, path, exchange_id, stub, spec(exchange_id))
            }
            PoolFamily::V3 => {
                let (dir, path, exchange_id) = seeded_v3();
                let mut state = StubState::new(CHAIN as u64, 9_998, vec![v3_stub_pool()]);
                state.honor_log_address_filter = true;
                let stub = StubNode::spawn(state);
                (dir, path, exchange_id, stub, v3_spec(exchange_id))
            }
            _ => {
                let (dir, path, exchange_id) = seeded_v4();
                let mut state = StubState::new(CHAIN as u64, 9_998, Vec::new());
                state.honor_log_address_filter = true;
                state.v4_pools.push(v4_stub_pool());
                let stub = StubNode::spawn(state);
                (dir, path, exchange_id, stub, v4_spec(exchange_id))
            }
        };
        let subject_kind = if matches!(family, PoolFamily::V4) {
            "managed_pool"
        } else {
            "pool"
        };
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute(
                "INSERT INTO pool_sync_cursors \
                 (subject_kind, subject_id, exchange_id, state, snapshot_block, snapshot_hash, \
                  synced_through_block, synced_through_hash) \
                 VALUES (?1, 1, ?2, 'catching_up', ?3, ?4, ?3, ?4)",
                params![
                    subject_kind,
                    exchange_id,
                    i64::try_from(head_block).unwrap(),
                    head_hash
                ],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO exchange_discovery_state \
                 (exchange_id, scanned_block, scanned_hash, scanned_origin) \
                 VALUES (?1, ?2, ?3, 'genesis')",
                params![exchange_id, i64::try_from(head_block).unwrap(), head_hash],
            )
            .unwrap();
            let claim: Option<i64> = conn
                .query_row(
                    "SELECT (SELECT covered_from_genesis FROM exchange_discovery_state \
                             WHERE exchange_id = ?1)",
                    params![exchange_id],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(
                claim,
                Some(0),
                "precondition: live cursor with no genesis claim"
            );
        }
        let cancel = std::sync::Arc::new(AtomicBool::new(false));
        let stopper_cancel = std::sync::Arc::clone(&cancel);
        let stopper_path = path.clone();
        let stopper = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                let repaired: Option<i64> = Connection::open(&stopper_path).ok().and_then(|conn| {
                    conn.query_row(
                        "SELECT covered_from_genesis FROM exchange_discovery_state \
                             WHERE exchange_id = ?1",
                        params![exchange_id],
                        |row| row.get(0),
                    )
                    .ok()
                });
                if repaired == Some(1) || std::time::Instant::now() >= deadline {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            stopper_cancel.store(true, std::sync::atomic::Ordering::Release);
        });
        let report = {
            let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
            let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
            run_exchange_forever(
                &updater,
                provider(&stub),
                &exchange_spec,
                cancel.as_ref(),
                plan(),
                std::time::Duration::from_millis(5),
            )
            .unwrap()
        };
        stopper.join().unwrap();
        assert_eq!(
            report.stop,
            RunStop::Cancelled,
            "{family:?} repaired the live-cursor claim and entered steady state"
        );
        let claim: Option<i64> = Connection::open(&path)
            .unwrap()
            .query_row(
                "SELECT covered_from_genesis FROM exchange_discovery_state \
                 WHERE exchange_id = ?1",
                params![exchange_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            claim,
            Some(1),
            "{family:?} live-cursor genesis rescan recorded the durable claim"
        );
        assert_eq!(report.view.total(), 1);
        drop(dir);
    }
}

#[test]
fn chain_follow_cancels_with_durable_partial_and_restarts_to_completion() {
    let (_dir, path, exchange_id) = seeded_v2();
    Connection::open(&path)
        .unwrap()
        .execute(
            "UPDATE exchanges SET active = 1 WHERE id = ?1",
            params![exchange_id],
        )
        .unwrap();
    let stub = StubNode::spawn(StubState::new(CHAIN as u64, 88, vec![stub_pool()]));
    let cancel = std::sync::Arc::new(AtomicBool::new(false));
    let stopper_cancel = std::sync::Arc::clone(&cancel);
    let stopper = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(300));
        stopper_cancel.store(true, std::sync::atomic::Ordering::Release);
    });
    let report = {
        let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
        run_chain_sync(
            &updater,
            provider(&stub),
            CHAIN,
            ChainSyncPolicy::Follow {
                poll_interval: std::time::Duration::from_millis(5),
            },
            cancel.as_ref(),
            plan(),
        )
        .unwrap()
    };
    stopper.join().unwrap();
    assert_eq!(report.outcome, ChainSyncOutcome::Cancelled);
    assert!(report.policy.is_follow());
    assert!(!report.is_complete());
    assert_eq!(report.total, 1);
    assert!(
        !report.batches.is_empty(),
        "follow committed a snapshot batch"
    );
    assert!(report.exchanges[0].scan_frontier.is_some());
    assert!(report.exchanges[0].last_head.is_some());

    // Restarting the same coordinator-backed chain resumes from the durable rows
    // and completes one-shot.
    let cancel = AtomicBool::new(false);
    let restarted = {
        let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
        run_chain_sync(
            &updater,
            provider(&stub),
            CHAIN,
            ChainSyncPolicy::OneShot { ceiling: Some(88) },
            &cancel,
            plan(),
        )
        .unwrap()
    };
    assert_eq!(restarted.outcome, ChainSyncOutcome::Complete);
    assert!(restarted.is_complete());
    assert_eq!(restarted.target, Some(88));
}

#[test]
fn chain_one_shot_empty_factory_with_explicit_ceiling_is_complete() {
    let (_dir, path, exchange_id) = empty_exchange_v2();
    Connection::open(&path)
        .unwrap()
        .execute(
            "UPDATE exchanges SET active = 1 WHERE id = ?1",
            params![exchange_id],
        )
        .unwrap();
    let mut state = StubState::new(CHAIN as u64, 88, Vec::new());
    state.honor_log_address_filter = true;
    let stub = StubNode::spawn(state);
    let cancel = AtomicBool::new(false);
    let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
    let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
    let report = run_chain_sync(
        &updater,
        provider(&stub),
        CHAIN,
        ChainSyncPolicy::OneShot { ceiling: Some(88) },
        &cancel,
        plan(),
    )
    .unwrap();
    assert_eq!(report.outcome, ChainSyncOutcome::Complete);
    assert_eq!(report.total, 0);
    assert_eq!(report.min_synced_through, None);
    assert_eq!(report.exchanges.len(), 1);
    assert_eq!(report.exchanges[0].stop, RunStop::Complete);
    assert!(
        report.is_complete(),
        "empty exchange completes for explicit ceiling"
    );
}

#[test]
fn chain_pre_cancel_reports_durable_state_for_all_active_exchanges() {
    let (_dir, path, first) = seeded_v2();
    {
        let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let second = db
            .upsert_exchange(CHAIN, "pancakeswap_v2", Address::repeat_byte(0xf4), None)
            .unwrap()
            .id;
        {
            let conn = db.lock();
            conn.execute(
                "UPDATE exchanges SET active = 1 WHERE id = ?1",
                params![first],
            )
            .unwrap();
            conn.execute(
                "UPDATE exchanges SET active = 1 WHERE id = ?1",
                params![second],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO erc20_tokens (id, chain, address) VALUES (3, 1, ?1), (4, 1, ?2)",
                params![
                    Address::repeat_byte(0x03).to_checksum(None),
                    Address::repeat_byte(0x04).to_checksum(None),
                ],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO pools (id, address, chain, kind, token0_id, token1_id, exchange_id) \
                 VALUES (2, ?1, 1, 'pancakeswap_v2', 3, 4, ?2)",
                params![Address::repeat_byte(0x82).to_checksum(None), second],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO pancakeswap_v2_pools (pool_id, fee_token0, fee_token1, fee_denominator) VALUES (2, 3, 3, 1000)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO pool_sync_cursors (subject_kind, subject_id, exchange_id, state) \
                 VALUES ('pool', 1, ?1, 'pending'), ('pool', 2, ?2, 'pending')",
                params![first, second],
            )
            .unwrap();
        }
        let hash = B256::repeat_byte(0xab).to_string();
        let conn = Connection::open(&path).unwrap();
        conn.execute(
            "INSERT INTO exchange_discovery_state \
             (exchange_id, scanned_block, scanned_hash, scanned_origin) \
             VALUES (?1, 80, ?3, 'windowed'), (?2, 80, ?3, 'windowed')",
            params![first, second, hash],
        )
        .unwrap();
    }
    let stub = StubNode::spawn(StubState::new(CHAIN as u64, 88, Vec::new()));
    let cancel = AtomicBool::new(true);
    let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
    let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
    let report = run_chain_sync(
        &updater,
        provider(&stub),
        CHAIN,
        ChainSyncPolicy::OneShot { ceiling: Some(88) },
        &cancel,
        plan(),
    )
    .unwrap();
    assert_eq!(report.outcome, ChainSyncOutcome::Cancelled);
    assert_eq!(report.total, 2);
    assert_eq!(report.incomplete_count(), 2);
    assert_eq!(report.pending, 2);
    assert_eq!(report.missing_cursor, 0);
    assert_eq!(report.exchanges.len(), 2);
    assert!(report
        .exchanges
        .iter()
        .all(|exchange| exchange.stop == RunStop::Cancelled));
    assert!(report
        .exchanges
        .iter()
        .all(|exchange| exchange.incomplete == 1 && exchange.pending == 1));
    assert!(report
        .exchanges
        .iter()
        .all(|exchange| exchange.last_head.is_none()));
    assert!(report
        .exchanges
        .iter()
        .all(|exchange| exchange.scan_frontier.is_some()));
    let names: Vec<&str> = report
        .exchanges
        .iter()
        .map(|exchange| exchange.name.as_str())
        .collect();
    assert_eq!(names, vec!["uniswap_v2", "pancakeswap_v2"]);
    assert!(!report.is_complete());
}

fn seed_legacy_refusal_state(path: &std::path::Path, exchange_id: i64, mode: &str) {
    let conn = Connection::open(path).unwrap();
    conn.execute(
        "UPDATE exchanges SET active = 1 WHERE id = ?1",
        params![exchange_id],
    )
    .unwrap();
    match mode {
        "adoption_required" => {
            conn.execute(
                "INSERT INTO legacy_exchange_sync_evidence \
                 (exchange_id, captured_at_ms, source, resolution_state) \
                 VALUES (?1, 1, 'v25_staging', 'unresolved')",
                params![exchange_id],
            )
            .unwrap();
        }
        "baseline_invalidated" => {
            conn.execute(
                "INSERT INTO exchange_discovery_state \
                 (exchange_id, legacy_adopted_block, legacy_adopted_hash, legacy_adopted_source, \
                  legacy_baseline_verification, legacy_baseline_invalidated) \
                 VALUES (?1, 50, ?2, 'v25_staging', 'mismatch', 1)",
                params![exchange_id, block_hash(50)],
            )
            .unwrap();
        }
        "anchor_within_lookback" => {
            conn.execute(
                "INSERT INTO exchange_discovery_state \
                 (exchange_id, legacy_adopted_block, legacy_adopted_hash, legacy_adopted_source, \
                  legacy_baseline_verification, legacy_baseline_invalidated) \
                 VALUES (?1, 0, ?2, 'v25_staging', 'verified', 0)",
                params![exchange_id, block_hash(0)],
            )
            .unwrap();
        }
        _ => {}
    }
}

fn clear_legacy_refusal_state(path: &std::path::Path, exchange_id: i64) {
    let conn = Connection::open(path).unwrap();
    conn.execute(
        "DELETE FROM legacy_exchange_sync_evidence WHERE exchange_id = ?1",
        params![exchange_id],
    )
    .unwrap();
    conn.execute(
        "UPDATE exchange_discovery_state SET \
           resolved_by_resnapshot = 1, \
           legacy_baseline_invalidated = 0, \
           legacy_adopted_block = NULL, \
           legacy_adopted_hash = NULL, \
           legacy_adopted_source = NULL, \
           legacy_baseline_verification = NULL \
         WHERE exchange_id = ?1",
        params![exchange_id],
    )
    .unwrap();
}

#[test]
#[expect(clippy::too_many_lines)]
fn legacy_refusals_record_retryable_anchor_unavailable_and_admit_post_recovery_run() {
    for (mode, expected_message) in [
        ("adoption_required", "legacy_adoption_required"),
        ("baseline_invalidated", "legacy_baseline_invalidated"),
        ("anchor_within_lookback", "anchor_within_lookback"),
    ] {
        let (_dir, path, exchange_id) = seeded_v2();
        let projection = v2_projection(&path, exchange_id);
        seed_legacy_refusal_state(&path, exchange_id, mode);
        let stub = StubNode::spawn(StubState::new(CHAIN as u64, 88, vec![stub_pool()]));
        let cancel = AtomicBool::new(false);
        let first = {
            let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
            let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
            run_exchange_sync(
                &updater,
                provider(&stub),
                &spec(exchange_id),
                Some(88),
                &cancel,
                plan(),
            )
        };
        assert!(first.is_err(), "legacy refusal must fail the run");
        let error = first.err().unwrap();
        assert!(
            matches!(error, CoordinatorRunError::Coordinator(_)),
            "{mode}: typed coordinator refusal, got {error:?}"
        );
        assert!(
            error.to_string().contains(expected_message),
            "{mode}: typed refusal text preserved: {error}"
        );
        assert!(
            matches!(
                error,
                CoordinatorRunError::Coordinator(
                    CoordinatorError::LegacyAdoptionRequired { .. }
                        | CoordinatorError::LegacyBaselineInvalidated { .. }
                        | CoordinatorError::AnchorWithinLookback { .. }
                )
            ),
            "{mode}: typed legacy refusal variant preserved: {error:?}"
        );
        let record = load_run_record(&path, &projection);
        assert_eq!(record.lifecycle, Lifecycle::Stopped, "{mode}");
        assert_eq!(
            record.stop_reason,
            Some(StopReason::AnchorUnavailable),
            "{mode}: legacy refusal must be retryable anchor_unavailable"
        );
        assert_eq!(
            record.disposition,
            TerminalDisposition::Retryable,
            "{mode}: legacy refusal disposition"
        );
        assert!(
            record.clear_satisfied(),
            "{mode}: retryable record needs no intervention acknowledgement"
        );
        assert_eq!(
            record.declared_clear().unwrap(),
            DeclaredClear::ClearUpdater,
            "{mode}: not a destructive PoolReset clear"
        );
        assert_ne!(
            record.declared_clear().unwrap(),
            DeclaredClear::PoolReset,
            "{mode}"
        );
        assert!(
            record
                .last_error
                .as_deref()
                .is_some_and(|last_error| last_error.contains(expected_message)),
            "{mode}: terminal error evidence preserved: {:?}",
            record.last_error
        );
        let first_run = record.run_id;

        // Recovery clears the legacy refusal state; the next run is admitted
        // without a PoolReset or clear-updater acknowledgement.
        clear_legacy_refusal_state(&path, exchange_id);
        let recovery_cancel = AtomicBool::new(true);
        let second = {
            let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
            let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
            run_exchange_sync(
                &updater,
                provider(&stub),
                &spec(exchange_id),
                Some(88),
                &recovery_cancel,
                plan(),
            )
        };
        assert!(
            second.is_ok(),
            "{mode}: post-recovery run must be admitted, not ClearRequired: {second:?}"
        );
        let next = load_run_record(&path, &projection);
        assert_ne!(next.run_id, first_run, "{mode}: a new run was admitted");
        assert_eq!(
            next.predecessor_run_id, first_run,
            "{mode}: the admitted run supersedes the refused record"
        );
        assert_ne!(
            next.disposition,
            TerminalDisposition::InterventionRequired,
            "{mode}: no blocking intervention remains"
        );
    }
}
