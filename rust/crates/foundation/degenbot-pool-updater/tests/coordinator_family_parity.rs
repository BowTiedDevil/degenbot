//! The shared coordinator contract suite, run over the V2 and V3 adapters
//! (ADR-119): the same five behaviours — pruning, crash, no-event coverage,
//! duplicate delivery and new-pool discovery — must be identical at the
//! coordinator interface for both address-keyed families.
//!
//! Each scenario loops both families and asserts the same shape, so a family that
//! drifts from the contract fails the same test.
#![expect(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::sync::Arc;
use std::time::Duration;

use alloy::primitives::Address;
use common::bootstrap_node::{
    block_hash, v2_pair_created_log, v2_sync_log, v3_mint_log, StubNode, StubPool, StubState,
};
use degenbot_core::runtime::get_runtime;
use degenbot_db::fixture::FixtureDb;
use degenbot_db::sync::{BlockCoordinate, PoolSubject};
use degenbot_db::PoolUpdaterDb;
use degenbot_pool_updater::{
    DbPoolSyncStore, PoolSyncAdapter, PoolSyncCoordinator, StepOutcome, V2AdapterSpec,
    V2EventPayload, V2PoolAdapter, V3AdapterSpec, V3EventPayload, V3PoolAdapter,
};
use degenbot_rpc::provider::AlloyProvider;
use rusqlite::{params, Connection};
use tempfile::TempDir;

const CHAIN: i64 = 1;
const FACTORY: Address = Address::repeat_byte(0xf3);

fn pair() -> Address {
    Address::repeat_byte(0xb1)
}

fn coordinate(block: u64) -> BlockCoordinate {
    BlockCoordinate::new(block, block_hash(block).parse().unwrap())
}

/// The family under test.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Family {
    V2,
    V3,
}

impl Family {
    const fn kind(self) -> &'static str {
        match self {
            Self::V2 => "uniswap_v2",
            Self::V3 => "uniswap_v3",
        }
    }

    const fn marker_table(self) -> &'static str {
        match self {
            Self::V2 => "uniswap_v2_pools",
            Self::V3 => "uniswap_v3_pools",
        }
    }
}

/// A temp DB with one exchange and one pool row (`pools.id` 1) of the family.
fn seeded(family: Family) -> (TempDir, std::path::PathBuf, i64) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join(format!("{}.db", family.kind()));
    let exchange_id = {
        let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let exchange = db
            .upsert_exchange(CHAIN, family.kind(), FACTORY, None)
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
             VALUES (1, ?1, ?2, ?3, 1, 2, ?4)",
            params![pair().to_checksum(None), CHAIN, family.kind(), exchange.id],
        )
        .unwrap();
        let table = family.marker_table();
        let sql = match family {
            Family::V2 => format!(
                "INSERT INTO {table} (pool_id, fee_token0, fee_token1, fee_denominator) \
                 VALUES (1, 3, 3, 1000)"
            ),
            Family::V3 => format!(
                "INSERT INTO {table} (pool_id, tick_spacing, fee_token0, fee_token1, \
                 fee_denominator) VALUES (1, 60, 3000, 3000, 1000000)"
            ),
        };
        conn.execute(&sql, []).unwrap();
        exchange.id
    };
    (dir, path, exchange_id)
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

/// Pin the pool at 90 and hand the test a live stub.
fn pinned(family: Family) -> (TempDir, std::path::PathBuf, i64, StubNode) {
    let (dir, path, exchange_id) = seeded(family);
    let mut state = StubState::new(CHAIN as u64, 88, vec![stub_pool()]);
    state.honor_log_address_filter = true;
    let stub = StubNode::spawn(state);
    let outcome = step(&path, &stub, exchange_id, family, 1).unwrap();
    assert!(
        matches!(outcome, StepOutcome::Snapshotted { .. }),
        "{family:?}: {outcome:?}"
    );
    (dir, path, exchange_id, stub)
}

fn cursor(path: &std::path::Path) -> (String, Option<i64>, Option<i64>) {
    let conn = Connection::open(path).unwrap();
    conn.query_row(
        "SELECT state, snapshot_block, synced_through_block FROM pool_sync_cursors \
         WHERE subject_kind = 'pool' AND subject_id = 1",
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )
    .unwrap()
}

fn receipts(path: &std::path::Path) -> Vec<(i64, i64)> {
    let conn = Connection::open(path).unwrap();
    let mut statement = conn
        .prepare(
            "SELECT block_number, log_index FROM pool_sync_event_receipts \
             WHERE subject_kind = 'pool' AND subject_id = 1 ORDER BY block_number, log_index",
        )
        .unwrap();
    statement
        .query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)))
        .unwrap()
        .map(|row| row.unwrap())
        .collect()
}

/// One coordinator step for either family.
fn step(
    path: &std::path::Path,
    stub: &StubNode,
    exchange_id: i64,
    family: Family,
    batch_limit: usize,
) -> Result<StepOutcome, degenbot_pool_updater::CoordinatorError> {
    step_with_retry_budget(path, stub, exchange_id, family, batch_limit, None)
}

/// One coordinator step for either family, with an explicit provider retry
/// budget (a test lane can force `RetryBudgetExhausted` quickly).
fn step_with_retry_budget(
    path: &std::path::Path,
    stub: &StubNode,
    exchange_id: i64,
    family: Family,
    batch_limit: usize,
    retry_budget: Option<Duration>,
) -> Result<StepOutcome, degenbot_pool_updater::CoordinatorError> {
    let (fixture, _state) = FixtureDb::open_for_writes(path).unwrap();
    let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
    let provider = provider(stub).with_retry_budget(retry_budget);
    let store = DbPoolSyncStore::new(&updater, exchange_id);
    let known = [PoolSubject::Pool { id: 1 }];
    let outcome = match family {
        Family::V2 => {
            let adapter = V2PoolAdapter::new(
                &updater,
                Arc::new(provider),
                V2AdapterSpec {
                    exchange_id,
                    chain_id: CHAIN,
                    factory: FACTORY,
                    kind: String::from("uniswap_v2"),
                    fee_denominator: 1_000,
                    fee_token: 3,
                },
                &[(1, pair())],
            )
            .unwrap();
            let mut coordinator =
                PoolSyncCoordinator::new(adapter, store, exchange_id, batch_limit, &known).unwrap();
            coordinator.step()?
        }
        Family::V3 => {
            let adapter = V3PoolAdapter::new(
                &updater,
                Arc::new(provider),
                V3AdapterSpec {
                    exchange_id,
                    chain_id: CHAIN,
                    factory: FACTORY,
                    kind: String::from("uniswap_v3"),
                    fee_denominator: 1_000_000,
                },
                &[(1, pair())],
            )
            .unwrap();
            let mut coordinator =
                PoolSyncCoordinator::new(adapter, store, exchange_id, batch_limit, &known).unwrap();
            coordinator.step()?
        }
    };
    Ok(outcome)
}

/// A refused V2/V3 scan records no scanned interval; a later successful scan
/// records its lower bound and a subsequent refusal preserves that minimum.
#[test]
fn refused_family_scans_do_not_record_scanned_from() {
    for family in [Family::V2, Family::V3] {
        let (_dir, path, exchange_id) = seeded(family);
        let mut state = StubState::new(CHAIN as u64, 88, vec![stub_pool()]);
        state.honor_log_address_filter = true;
        state.log_range_unavailable = true;
        let stub = StubNode::spawn(state);
        let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
        let through = coordinate(90);
        match family {
            Family::V2 => {
                let mut adapter = V2PoolAdapter::new(
                    &updater,
                    Arc::new(provider(&stub)),
                    V2AdapterSpec {
                        exchange_id,
                        chain_id: CHAIN,
                        factory: FACTORY,
                        kind: String::from("uniswap_v2"),
                        fee_denominator: 1_000,
                        fee_token: 3,
                    },
                    &[(1, pair())],
                )
                .unwrap();
                assert!(adapter.scan_events(0, through).is_err());
                assert_eq!(
                    adapter.scanned_from(),
                    None,
                    "V2: a refused scan records no interval"
                );
                stub.state().log_range_unavailable = false;
                let receipt = adapter.scan_events(0, through).unwrap();
                assert_eq!(receipt.scanned_from(), Some(0));
                assert_eq!(adapter.scanned_from(), Some(0));
                stub.state().log_range_unavailable = true;
                assert!(adapter.scan_events(80, through).is_err());
                assert_eq!(
                    adapter.scanned_from(),
                    Some(0),
                    "V2: a later refusal preserves the prior minimum"
                );
            }
            Family::V3 => {
                let mut adapter = V3PoolAdapter::new(
                    &updater,
                    Arc::new(provider(&stub)),
                    V3AdapterSpec {
                        exchange_id,
                        chain_id: CHAIN,
                        factory: FACTORY,
                        kind: String::from("uniswap_v3"),
                        fee_denominator: 1_000_000,
                    },
                    &[(1, pair())],
                )
                .unwrap();
                assert!(adapter.scan_events(0, through).is_err());
                assert_eq!(
                    adapter.scanned_from(),
                    None,
                    "V3: a refused scan records no interval"
                );
                stub.state().log_range_unavailable = false;
                let receipt = adapter.scan_events(0, through).unwrap();
                assert_eq!(receipt.scanned_from(), Some(0));
                assert_eq!(adapter.scanned_from(), Some(0));
                stub.state().log_range_unavailable = true;
                assert!(adapter.scan_events(80, through).is_err());
                assert_eq!(
                    adapter.scanned_from(),
                    Some(0),
                    "V3: a later refusal preserves the prior minimum"
                );
            }
        }
    }
}

/// A node enforcing Reth's 1000-address `eth_getLogs` cap (modeled at cap 1)
/// must not fail either the cold discovery scan or the live catch-up scan: the
/// family scans never combine every known pool with the factory in one filter.
#[test]
fn family_scans_respect_a_node_address_cap() {
    for family in [Family::V2, Family::V3] {
        let (_dir, path, exchange_id) = seeded(family);
        let mut state = StubState::new(CHAIN as u64, 88, vec![stub_pool()]);
        state.honor_log_address_filter = true;
        state.max_log_addresses = Some(1);
        let stub = StubNode::spawn(state);
        let outcome = step(&path, &stub, exchange_id, family, 1).unwrap();
        assert!(
            matches!(outcome, StepOutcome::Snapshotted { .. }),
            "{family:?}: cold discovery/snapshot respects the cap: {outcome:?}"
        );
        {
            let mut state = stub.state();
            state.latest = 100;
            state.finalized = 98;
            let log = match family {
                Family::V2 => v2_sync_log(pair(), 1_500, 2_500, 95, 1),
                Family::V3 => v3_mint_log(pair(), Address::repeat_byte(0x11), -60, 60, 500, 95, 1),
            };
            state.logs.push(log);
        }
        let outcome = step(&path, &stub, exchange_id, family, 1).unwrap();
        assert_eq!(
            outcome,
            StepOutcome::CaughtUpOnly {
                head: coordinate(100)
            },
            "{family:?}: live catch-up respects the cap"
        );
        assert_eq!(receipts(&path), vec![(95, 1)], "{family:?}");
        assert!(
            stub.state().get_logs.iter().all(|params| {
                let count = match params.get(0).and_then(|filter| filter.get("address")) {
                    Some(serde_json::Value::String(_)) => 1,
                    Some(serde_json::Value::Array(addresses)) => addresses.len(),
                    _ => 0,
                };
                count <= 1
            }),
            "{family:?}: no eth_getLogs filter exceeds the node address cap"
        );
    }
}

/// 1 — no-event coverage: a pool the scan did not touch advances its coverage.
#[test]
fn no_event_coverage_advances_for_both_families() {
    for family in [Family::V2, Family::V3] {
        let (_dir, path, exchange_id, stub) = pinned(family);
        {
            let mut state = stub.state();
            state.latest = 120;
            state.finalized = 118;
        }
        let outcome = step(&path, &stub, exchange_id, family, 1).unwrap();
        assert_eq!(
            outcome,
            StepOutcome::CaughtUpOnly {
                head: coordinate(120)
            },
            "{family:?}"
        );
        assert_eq!(
            cursor(&path),
            (String::from("ready"), Some(90), Some(120)),
            "{family:?}: coverage reaches the head with no family rows to write"
        );
        assert_eq!(receipts(&path), Vec::<(i64, i64)>::new(), "{family:?}");
    }
}

/// 2 — crash after the snapshot: a restart resumes from the cursor, applies the
/// event once, and does not re-snapshot.
#[test]
fn crash_after_the_snapshot_resumes_from_cursors_for_both_families() {
    for family in [Family::V2, Family::V3] {
        let (_dir, path, exchange_id, stub) = pinned(family);
        {
            let mut state = stub.state();
            state.latest = 100;
            state.finalized = 98;
            let log = match family {
                Family::V2 => v2_sync_log(pair(), 1_500, 2_500, 95, 1),
                Family::V3 => v3_mint_log(pair(), Address::repeat_byte(0x11), -60, 60, 500, 95, 1),
            };
            state.logs.push(log);
        }
        let outcome = step(&path, &stub, exchange_id, family, 1).unwrap();
        assert_eq!(
            outcome,
            StepOutcome::CaughtUpOnly {
                head: coordinate(100)
            },
            "{family:?}"
        );
        assert_eq!(
            cursor(&path),
            (String::from("ready"), Some(90), Some(100)),
            "{family:?}: the snapshot pin is not restated"
        );
        assert_eq!(receipts(&path), vec![(95, 1)], "{family:?}");
    }
}

/// B14-C1: HTTP 503 is an ordinary scan failure for both address-keyed
/// families; it must not mark live cursors resnapshot or delete receipts.
#[test]
fn http_503_scan_failure_keeps_family_cursors_and_receipts() {
    for family in [Family::V2, Family::V3] {
        let (_dir, path, exchange_id, stub) = pinned(family);
        {
            let mut state = stub.state();
            state.latest = 100;
            state.finalized = 98;
            let log = match family {
                Family::V2 => v2_sync_log(pair(), 1_500, 2_500, 95, 1),
                Family::V3 => v3_mint_log(pair(), Address::repeat_byte(0x11), -60, 60, 500, 95, 1),
            };
            state.logs.push(log);
        }
        step(&path, &stub, exchange_id, family, 1).unwrap();
        assert_eq!(receipts(&path), vec![(95, 1)], "{family:?}");
        assert_eq!(
            cursor(&path),
            (String::from("ready"), Some(90), Some(100)),
            "{family:?}"
        );

        {
            let mut state = stub.state();
            state.latest = 105;
            state.finalized = 103;
            state.log_http_503 = true;
        }
        let error = step(&path, &stub, exchange_id, family, 1)
            .expect_err("{family:?}: HTTP 503 propagates as a scan failure");
        assert!(
            !error.to_string().contains("event range unavailable"),
            "{family:?}: HTTP 503 must not classify EventRangeUnavailable: {error}"
        );
        assert_eq!(receipts(&path), vec![(95, 1)], "{family:?}");
        assert_eq!(
            cursor(&path),
            (String::from("ready"), Some(90), Some(100)),
            "{family:?}: a transport failure invalidates no cursor"
        );
    }
}

/// B14-C1: retry exhaustion from repeated HTTP 503s is likewise an ordinary
/// scan failure for both address-keyed families.
#[test]
fn retry_budget_exhaustion_keeps_family_cursors_and_receipts() {
    for family in [Family::V2, Family::V3] {
        let (_dir, path, exchange_id, stub) = pinned(family);
        {
            let mut state = stub.state();
            state.latest = 100;
            state.finalized = 98;
            let log = match family {
                Family::V2 => v2_sync_log(pair(), 1_500, 2_500, 95, 1),
                Family::V3 => v3_mint_log(pair(), Address::repeat_byte(0x11), -60, 60, 500, 95, 1),
            };
            state.logs.push(log);
        }
        step(&path, &stub, exchange_id, family, 1).unwrap();
        assert_eq!(receipts(&path), vec![(95, 1)], "{family:?}");

        {
            let mut state = stub.state();
            state.latest = 105;
            state.finalized = 103;
            state.log_http_503 = true;
        }
        let error =
            step_with_retry_budget(&path, &stub, exchange_id, family, 1, Some(Duration::ZERO))
                .expect_err("{family:?}: retry exhaustion propagates as a scan failure");
        assert!(
            !error.to_string().contains("event range unavailable"),
            "{family:?}: retry exhaustion must not classify EventRangeUnavailable: {error}"
        );
        assert_eq!(receipts(&path), vec![(95, 1)], "{family:?}");
        assert_eq!(
            cursor(&path),
            (String::from("ready"), Some(90), Some(100)),
            "{family:?}: retry exhaustion invalidates no cursor"
        );
    }
}

/// 3 — duplicate delivery: the same position delivered again after coverage
/// passed is a duplicate, not a resnapshot, for both families.
#[test]
fn duplicate_delivery_is_skipped_for_both_families() {
    for family in [Family::V2, Family::V3] {
        let (_dir, path, exchange_id, stub) = pinned(family);
        {
            let mut state = stub.state();
            state.latest = 100;
            state.finalized = 98;
            let log = match family {
                Family::V2 => v2_sync_log(pair(), 1_500, 2_500, 95, 1),
                Family::V3 => v3_mint_log(pair(), Address::repeat_byte(0x11), -60, 60, 500, 95, 1),
            };
            state.logs.push(log);
        }
        step(&path, &stub, exchange_id, family, 1).unwrap();
        {
            let mut state = stub.state();
            state.latest = 104;
            state.finalized = 102;
            state.over_deliver_logs = true;
        }
        let outcome = step(&path, &stub, exchange_id, family, 1).unwrap();
        assert_eq!(
            outcome,
            StepOutcome::CaughtUpOnly {
                head: coordinate(104)
            },
            "{family:?}"
        );
        assert_eq!(
            receipts(&path),
            vec![(95, 1)],
            "{family:?}: the redelivery adds no receipt"
        );
        assert_eq!(
            cursor(&path),
            (String::from("ready"), Some(90), Some(104)),
            "{family:?}"
        );
    }
}

/// 4 — pruning: a batch whose pin cannot be read aborts uncommitted, and the
/// retry at a fresh head commits, for both families.
#[test]
fn pruning_aborts_then_retries_at_a_fresh_head_for_both_families() {
    for family in [Family::V2, Family::V3] {
        let (_dir, path, exchange_id) = seeded(family);
        let mut state = StubState::new(CHAIN as u64, 198, vec![stub_pool()]);
        state.honor_log_address_filter = true;
        state.pruned_state_below = Some(200);
        let stub = StubNode::spawn(state);
        let outcome = step(&path, &stub, exchange_id, family, 1).unwrap();
        assert!(
            matches!(
                outcome,
                StepOutcome::SnapshotAborted {
                    reason: degenbot_pool_updater::AbortReason::PrunedState,
                    ..
                }
            ),
            "{family:?}: {outcome:?}"
        );
        assert_eq!(
            cursor(&path),
            (String::from("resnapshot_required"), None, None),
            "{family:?}: nothing was certified"
        );
        {
            let mut state = stub.state();
            state.latest = 210;
            state.finalized = 208;
        }
        let outcome = step(&path, &stub, exchange_id, family, 1).unwrap();
        assert!(
            matches!(outcome, StepOutcome::Snapshotted { .. }),
            "{family:?}: the retry commits at the fresh head: {outcome:?}"
        );
        assert_eq!(
            cursor(&path),
            (String::from("catching_up"), Some(210), Some(210)),
            "{family:?}"
        );
    }
}

/// 5 — new-pool discovery: a creation registers its pool and a later batch
/// snapshots it, for both families.
#[test]
fn new_pool_discovery_registers_and_snapshots_for_both_families() {
    for family in [Family::V2, Family::V3] {
        let (_dir, path, exchange_id, stub) = pinned(family);
        let new_pool = Address::repeat_byte(0xb2);
        {
            let mut discovered = stub_pool();
            discovered.pool = new_pool;
            stub.state().pools.push(discovered);
        }
        {
            let mut state = stub.state();
            state.latest = 100;
            state.finalized = 98;
            let log = match family {
                Family::V2 => v2_pair_created_log(
                    FACTORY,
                    new_pool,
                    Address::repeat_byte(0x01),
                    Address::repeat_byte(0x02),
                    95,
                    1,
                ),
                Family::V3 => common::bootstrap_node::v3_pool_created_log(
                    FACTORY,
                    Address::repeat_byte(0x01),
                    Address::repeat_byte(0x02),
                    3_000,
                    60,
                    new_pool,
                    95,
                    1,
                ),
            };
            state.logs.push(log);
        }
        // B5R3-SC1: the discovered pool must be SNAPSHOTTED at the fresh pin, not
        // merely registered — a run that writes the row and cursor but never
        // snapshots must fail here.
        let outcome = step(&path, &stub, exchange_id, family, 1).unwrap();
        let StepOutcome::Snapshotted { pin, subjects } = outcome else {
            unreachable!("{family:?}: the discovered pool must snapshot: {outcome:?}");
        };
        assert_eq!(pin, coordinate(100), "{family:?}: the fresh pin");
        assert_eq!(
            subjects,
            vec![PoolSubject::Pool { id: 2 }],
            "{family:?}: the discovered subject is the batch"
        );
        let conn = Connection::open(&path).unwrap();
        let rows: Vec<i64> = conn
            .prepare("SELECT id FROM pools ORDER BY id")
            .unwrap()
            .query_map([], |row| row.get::<_, i64>(0))
            .unwrap()
            .map(|row| row.unwrap())
            .collect();
        assert_eq!(rows, vec![1, 2], "{family:?}: the creation wrote its row");
        let discovered: (String, Option<i64>) = conn
            .query_row(
                "SELECT state, snapshot_block FROM pool_sync_cursors \
                 WHERE subject_kind = 'pool' AND subject_id = 2",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            discovered,
            (String::from("catching_up"), Some(100)),
            "{family:?}: the discovered pool snapshotted at the fresh pin"
        );
    }
}

fn v3_detail_row(path: &std::path::Path, pool_id: i64) -> i64 {
    let conn = Connection::open(path).unwrap();
    conn.query_row(
        "SELECT COUNT(*) FROM uniswap_v3_pools WHERE pool_id = ?1",
        params![pool_id],
        |row| row.get(0),
    )
    .unwrap()
}

fn pool_ids(path: &std::path::Path) -> Vec<i64> {
    let conn = Connection::open(path).unwrap();
    let mut statement = conn.prepare("SELECT id FROM pools ORDER BY id").unwrap();
    statement
        .query_map([], |row| row.get::<_, i64>(0))
        .unwrap()
        .map(|row| row.unwrap())
        .collect()
}

/// B5-C1: a RECONSTRUCTED adapter must survive a base-only (named, detail-less)
/// creation. This is the case the same-instance rollback tests structurally
/// cannot catch.
#[test]
fn a_reconstructed_v3_adapter_resumes_a_base_only_creation() {
    let family = Family::V3;
    let (_dir, path, exchange_id, stub) = pinned(family);
    let new_pool = Address::repeat_byte(0xb2);
    {
        let mut discovered = stub_pool();
        discovered.pool = new_pool;
        stub.state().pools.push(discovered);
    }

    // Name the creation WITHOUT its detail — the exact state a rolled-back
    // chunk leaves behind (the door's own transaction commits the name).
    let named_id = {
        let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
        let (id, created) = updater
            .pool_sync_transaction::<(i64, bool), degenbot_db::sync::PoolSyncError>(
                exchange_id,
                |tx| {
                    let named = degenbot_db::sync::pool_sync_family::find_or_create_pool(
                        tx.connection(),
                        CHAIN,
                        "uniswap_v3",
                        exchange_id,
                        &new_pool.to_checksum(None),
                        &Address::repeat_byte(0x01).to_checksum(None),
                        &Address::repeat_byte(0x02).to_checksum(None),
                    )?;
                    Ok(named)
                },
            )
            .unwrap();
        assert!(created, "the door named a new row");
        id
    };
    assert_eq!(named_id, 2);
    assert_eq!(v3_detail_row(&path, 2), 0, "no detail exists yet");

    // RECONSTRUCT over the committed rows, with the base-only row in the census.
    let creation = {
        let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
        let mut adapter = V3PoolAdapter::new(
            &updater,
            Arc::new(provider(&stub)),
            V3AdapterSpec {
                exchange_id,
                chain_id: CHAIN,
                factory: FACTORY,
                kind: String::from("uniswap_v3"),
                fee_denominator: 1_000_000,
            },
            &[(1, pair()), (2, new_pool)],
        )
        .expect("a base-only pending row must not refuse reconstruction");
        assert_eq!(adapter.known_pools(), 1, "the pending row is skipped");

        {
            let mut state = stub.state();
            state.latest = 100;
            state.finalized = 98;
            state.logs.push(common::bootstrap_node::v3_pool_created_log(
                FACTORY,
                Address::repeat_byte(0x01),
                Address::repeat_byte(0x02),
                3_000,
                60,
                new_pool,
                95,
                1,
            ));
        }
        let scanned = adapter
            .scan_events(90, coordinate(100))
            .unwrap()
            .into_events();
        let creation = scanned
            .into_iter()
            .find(|event| matches!(event.payload(), V3EventPayload::Creation(_)))
            .expect("the redelivered creation is sequenced");
        assert_eq!(
            creation.subject(),
            PoolSubject::Pool { id: named_id },
            "the redelivery names the SAME id"
        );
        let mut guard = fixture.lock();
        let transaction = guard.transaction().unwrap();
        adapter
            .apply_event(&creation, Some(&*transaction))
            .expect("the detail write lands on the named id");
        transaction.commit().unwrap();
        creation
    };
    let _ = creation;

    assert_eq!(v3_detail_row(&path, 2), 1, "detail landed on the named id");
    assert_eq!(pool_ids(&path), vec![1, 2], "no second id was minted");
}

fn v2_detail_row(path: &std::path::Path, pool_id: i64) -> i64 {
    let conn = Connection::open(path).unwrap();
    conn.query_row(
        "SELECT COUNT(*) FROM uniswap_v2_pools WHERE pool_id = ?1",
        params![pool_id],
        |row| row.get(0),
    )
    .unwrap()
}

/// B5-C1 (V2 twin of the reconstruct case): a base-only pair row must be skipped
/// by a RECONSTRUCTED adapter, and a redelivered creation must land its detail on
/// the SAME id.
#[test]
fn a_reconstructed_v2_adapter_resumes_a_base_only_creation() {
    let family = Family::V2;
    let (_dir, path, exchange_id, stub) = pinned(family);
    let new_pool = Address::repeat_byte(0xb2);
    {
        let mut discovered = stub_pool();
        discovered.pool = new_pool;
        stub.state().pools.push(discovered);
    }
    let named_id = {
        let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
        let (id, created) = updater
            .pool_sync_transaction::<(i64, bool), degenbot_db::sync::PoolSyncError>(
                exchange_id,
                |tx| {
                    let named = degenbot_db::sync::pool_sync_family::find_or_create_pool(
                        tx.connection(),
                        CHAIN,
                        "uniswap_v2",
                        exchange_id,
                        &new_pool.to_checksum(None),
                        &Address::repeat_byte(0x01).to_checksum(None),
                        &Address::repeat_byte(0x02).to_checksum(None),
                    )?;
                    Ok(named)
                },
            )
            .unwrap();
        assert!(created, "the door named a new row");
        id
    };
    assert_eq!(named_id, 2);
    assert_eq!(v2_detail_row(&path, 2), 0, "no detail exists yet");

    {
        let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
        let mut adapter = V2PoolAdapter::new(
            &updater,
            Arc::new(provider(&stub)),
            V2AdapterSpec {
                exchange_id,
                chain_id: CHAIN,
                factory: FACTORY,
                kind: String::from("uniswap_v2"),
                fee_denominator: 1_000,
                fee_token: 3,
            },
            &[(1, pair()), (2, new_pool)],
        )
        .expect("a base-only pending row must not refuse reconstruction");
        assert_eq!(adapter.known_pools(), 1, "the pending row is skipped");

        {
            let mut state = stub.state();
            state.latest = 100;
            state.finalized = 98;
            state.logs.push(v2_pair_created_log(
                FACTORY,
                new_pool,
                Address::repeat_byte(0x01),
                Address::repeat_byte(0x02),
                95,
                1,
            ));
        }
        let scanned = adapter
            .scan_events(90, coordinate(100))
            .unwrap()
            .into_events();
        let creation = scanned
            .into_iter()
            .find(|event| matches!(event.payload(), V2EventPayload::Creation(_)))
            .expect("the redelivered creation is sequenced");
        assert_eq!(
            creation.subject(),
            PoolSubject::Pool { id: named_id },
            "the redelivery names the SAME id"
        );
        let mut lock = fixture.lock();
        let transaction = lock.transaction().unwrap();
        adapter
            .apply_event(&creation, Some(&*transaction))
            .expect("the detail write lands on the named id");
        transaction.commit().unwrap();
    }

    assert_eq!(v2_detail_row(&path, 2), 1, "detail landed on the named id");
    assert_eq!(pool_ids(&path), vec![1, 2], "no second id was minted");
}

/// B5-C1: a creation that is NAMED and then withdrawn (never redelivered) must
/// leave no pool the next run tries to snapshot — for both families.
#[test]
fn a_removed_creation_restart_leaves_the_named_row_pending_for_both_families() {
    for family in [Family::V2, Family::V3] {
        let (_dir, path, exchange_id, stub) = pinned(family);
        let new_pool = Address::repeat_byte(0xb2);
        {
            let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
            let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
            updater
                .pool_sync_transaction::<(i64, bool), degenbot_db::sync::PoolSyncError>(
                    exchange_id,
                    |tx| {
                        let named = degenbot_db::sync::pool_sync_family::find_or_create_pool(
                            tx.connection(),
                            CHAIN,
                            family.kind(),
                            exchange_id,
                            &new_pool.to_checksum(None),
                            &Address::repeat_byte(0x01).to_checksum(None),
                            &Address::repeat_byte(0x02).to_checksum(None),
                        )?;
                        Ok(named)
                    },
                )
                .unwrap();
        }
        // The creation is withdrawn: no log is ever served again.
        let outcome = step(&path, &stub, exchange_id, family, 1).unwrap();
        assert!(
            matches!(outcome, StepOutcome::CaughtUpOnly { .. }),
            "{family:?}: no batch is pending: {outcome:?}"
        );
        let conn = Connection::open(&path).unwrap();
        let cursors: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pool_sync_cursors WHERE subject_kind = 'pool' AND subject_id = 2",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(cursors, 0, "{family:?}: the detail-less pool got no cursor");
        let positions: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM liquidity_positions WHERE pool_id = 2",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(positions, 0, "{family:?}: and was never snapshotted");
    }
}
