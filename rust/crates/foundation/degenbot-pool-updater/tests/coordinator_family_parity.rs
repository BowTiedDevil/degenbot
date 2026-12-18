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

use alloy::primitives::{Address, B256};
use common::bootstrap_node::{
    block_hash, v2_pair_created_log, v2_sync_log, v3_mint_log, StubNode, StubPool, StubState,
};
use degenbot_core::runtime::get_runtime;
use degenbot_db::fixture::FixtureDb;
use degenbot_db::sync::{BlockCoordinate, PoolSubject};
use degenbot_db::PoolUpdaterDb;
use degenbot_pool_updater::{
    CoordinatorTrace, DbPoolSyncStore, PoolSyncAdapter, PoolSyncCoordinator, ScanSpool,
    ScanSpoolCodec, SpoolSubjectKey, StepOutcome, V2AdapterSpec, V2EventPayload, V2PoolAdapter,
    V3AdapterSpec, V3EventPayload, V3PoolAdapter,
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

/// The topic0 OR-group an `eth_getLogs` request names, flattened.
fn requested_topics(params: &serde_json::Value) -> Vec<B256> {
    let mut out = Vec::new();
    if let Some(groups) = params[0]
        .get("topics")
        .and_then(serde_json::Value::as_array)
    {
        for group in groups {
            if let Some(list) = group.as_array() {
                for topic in list {
                    if let Some(text) = topic.as_str() {
                        out.push(text.parse::<B256>().unwrap());
                    }
                }
            } else if let Some(text) = group.as_str() {
                out.push(text.parse::<B256>().unwrap());
            }
        }
    }
    out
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

/// A V2 `Sync` is never scanned (V2 has no state-bearing pool events), so only
/// V3's `Mint` activity event is receipted.
fn activity_receipts(family: Family) -> Vec<(i64, i64)> {
    match family {
        Family::V2 => Vec::new(),
        Family::V3 => vec![(95, 1)],
    }
}

/// One coordinator step for either family.
#[expect(clippy::result_large_err)]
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
#[expect(clippy::result_large_err)]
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

/// Only state-bearing topics are ever requested: a V2 scan asks for its own
/// creation event alone; a V3 scan asks for creation or `Mint`/`Burn`. Neither
/// requests the no-op V2 `Sync`/`Swap` or V3 `Swap` topics.
#[test]
fn family_scans_request_only_state_bearing_topics() {
    let v2_creation = degenbot_decoders::pool_created_decoder::V2_PAIR_CREATED_TOPIC;
    let v2_sync = degenbot_decoders::v2_sync_decoder::V2_SYNC_TOPIC;
    let v2_swap = degenbot_decoders::v2_swap_decoder::V2_SWAP_TOPIC;
    let v3_creation = degenbot_decoders::pool_created_decoder::V3_POOL_CREATED_TOPIC;
    let v3_mint = degenbot_decoders::v3_mint_burn_decoder::V3_MINT_TOPIC;
    let v3_burn = degenbot_decoders::v3_mint_burn_decoder::V3_BURN_TOPIC;
    let v3_swap = degenbot_decoders::v3_swap_decoder::V3_SWAP_TOPIC;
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
        let requests = stub.state().get_logs.clone();
        assert!(!requests.is_empty(), "{family:?}: the scan issued requests");
        for params in requests {
            let topics = requested_topics(&params);
            match family {
                Family::V2 => assert_eq!(
                    topics,
                    vec![v2_creation],
                    "V2 asks only for PairCreated: {params}"
                ),
                Family::V3 => {
                    assert!(
                        topics == vec![v3_creation]
                            || (topics.len() == 2
                                && topics.contains(&v3_mint)
                                && topics.contains(&v3_burn)),
                        "V3 asks for PoolCreated or Mint/Burn only: {params}"
                    );
                    let addresses = params[0].get("address");
                    assert!(
                        addresses.is_some_and(|value| match value {
                            serde_json::Value::String(text) => !text.is_empty(),
                            serde_json::Value::Array(items) => !items.is_empty(),
                            _ => false,
                        }),
                        "V3 requests must carry an address filter so address-less eth_getLogs refusals cannot fail the scan: {params}"
                    );
                }
            }
            for banned in [v2_sync, v2_swap, v3_swap] {
                assert!(
                    !topics.contains(&banned),
                    "{family:?}: requested a no-op pool event topic: {params}"
                );
            }
        }
    }
}

/// Aerodrome V2's live/factory scan requests only its `PoolCreated` topic, not
/// the canonical V2 `PairCreated` or any `Sync`/`Swap` topic.
#[test]
fn aerodrome_v2_scans_only_its_own_creation_topic() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("aerodrome-v2-topics.db");
    let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
    let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
    let exchange_id = 1_i64;
    let mut state = StubState::new(CHAIN as u64, 10, Vec::new());
    state.latest = 12;
    state.finalized = 10;
    state.honor_log_address_filter = true;
    let stub = StubNode::spawn(state);
    let mut adapter = V2PoolAdapter::new(
        &updater,
        Arc::new(provider(&stub)),
        V2AdapterSpec {
            exchange_id,
            chain_id: CHAIN,
            factory: FACTORY,
            kind: String::from("aerodrome_v2"),
            fee_denominator: 10_000,
            fee_token: 0,
        },
        &[],
    )
    .unwrap();
    let mut spool = ScanSpool::acquire(exchange_id);
    adapter
        .scan_window(0, coordinate(12), None, &mut spool)
        .unwrap();
    drop(spool);
    let requests = stub.state().get_logs.clone();
    assert!(!requests.is_empty(), "the scan issued a request");
    for params in requests {
        assert_eq!(
            requested_topics(&params),
            vec![degenbot_decoders::pool_created_decoder::AERODROME_V2_POOL_CREATED_TOPIC],
            "Aerodrome V2 asks only for its own PoolCreated: {params}"
        );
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
        assert_eq!(receipts(&path), activity_receipts(family), "{family:?}");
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
        assert_eq!(receipts(&path), activity_receipts(family), "{family:?}");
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
        let expected_receipts = activity_receipts(family);
        assert_eq!(receipts(&path), expected_receipts, "{family:?}");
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
        assert_eq!(receipts(&path), expected_receipts, "{family:?}");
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
        let expected_receipts = activity_receipts(family);
        assert_eq!(receipts(&path), expected_receipts, "{family:?}");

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
        assert_eq!(receipts(&path), expected_receipts, "{family:?}");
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
            activity_receipts(family),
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

fn assert_family_spool<E: ScanSpoolCodec>(
    spool: &mut ScanSpool<E>,
    scanned: u64,
    expect_discovery: bool,
) {
    assert_eq!(scanned, 90);
    assert!(spool.chunk_count() > 1, "bounded subchunks");
    assert!(spool.overflowed(), "one-record batch spilled");
    assert_eq!(spool.record_count(), 5);
    assert!(spool.in_memory_records() <= 1);
    assert_eq!(spool.continuity().len(), spool.chunk_count());
    let keys = spool.subjects_ordered();
    assert_eq!(keys, vec![SpoolSubjectKey::Pool { id: 1 }]);
    let records = spool.take_subject_records(&keys[0]).unwrap();
    assert_eq!(records.len(), 5, "spilled payloads decode");
    assert!(
        records
            .iter()
            .all(|record| record.is_discovery == expect_discovery),
        "every record is a creation iff the fixture served creations"
    );
}

/// V2/V3 streaming scans consume an explicit range in bounded RPC chunks into
/// a spilling spool; every decoded payload survives the spill codec.
#[test]
fn family_scans_stream_into_bounded_spool() {
    for family in [Family::V2, Family::V3] {
        let (_dir, path, exchange_id, stub) = pinned(family);
        {
            let mut state = stub.state();
            state.latest = 120;
            state.finalized = 118;
            for i in 0..5_u64 {
                let block = 95 + i * 5;
                let log = match family {
                    Family::V2 => v2_pair_created_log(
                        FACTORY,
                        pair(),
                        Address::repeat_byte(0x01),
                        Address::repeat_byte(0x02),
                        block,
                        i + 1,
                    ),
                    Family::V3 => v3_mint_log(
                        pair(),
                        Address::repeat_byte(0x11),
                        -60,
                        60,
                        500,
                        block,
                        i + 1,
                    ),
                };
                state.logs.push(log);
            }
        }
        let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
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
                .unwrap()
                .with_max_blocks_per_request(5);
                let mut spool = ScanSpool::acquire_with_budget(exchange_id, 1);
                let scanned = adapter
                    .scan_window(90, coordinate(120), None, &mut spool)
                    .unwrap()
                    .unwrap();
                assert_family_spool(&mut spool, scanned, true);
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
                .unwrap()
                .with_max_blocks_per_request(5);
                let mut spool = ScanSpool::acquire_with_budget(exchange_id, 1);
                let scanned = adapter
                    .scan_window(90, coordinate(120), None, &mut spool)
                    .unwrap()
                    .unwrap();
                assert_family_spool(&mut spool, scanned, false);
            }
        }
    }
}

/// V2/V3 crash-mid-window discovery: the scan spools its candidate without
/// naming; a failed fold leaves zero discovery/cursor/receipt rows and the
/// retry allocates id 2 atomically with no duplicate row.
#[test]
fn family_crash_mid_window_discovery_commits_nothing_and_resumes_once() {
    for family in [Family::V2, Family::V3] {
        let (_dir, path, exchange_id, stub) = pinned(family);
        let new_pool = Address::repeat_byte(0xb2);
        {
            let mut discovered = stub_pool();
            discovered.pool = new_pool;
            discovered.ticks = vec![(-60, 10, -10), (60, 10, 10)];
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
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TRIGGER fail_window_receipt BEFORE INSERT ON pool_sync_event_receipts \
                 BEGIN SELECT RAISE(ABORT, 'simulated crash mid-window'); END;",
            )
            .unwrap();
        }
        let failed = step(&path, &stub, exchange_id, family, 1);
        assert!(failed.is_err(), "{family:?}: the fold fails mid-window");
        assert_eq!(
            pool_ids(&path),
            vec![1],
            "{family:?}: zero main-DB discovery rows survive the failed window"
        );
        let conn = Connection::open(&path).unwrap();
        let cursors: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pool_sync_cursors WHERE subject_kind = 'pool' AND subject_id = 2",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let receipts: i64 = conn
            .query_row("SELECT COUNT(*) FROM pool_sync_event_receipts", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(cursors, 0, "{family:?}: no cursor committed");
        assert_eq!(receipts, 0, "{family:?}: no receipt committed");
        assert_eq!(
            cursor(&path),
            (String::from("catching_up"), Some(90), Some(90)),
            "{family:?}: the existing pool's committed cursor is unchanged"
        );
        conn.execute_batch("DROP TRIGGER fail_window_receipt;")
            .unwrap();
        drop(conn);

        let outcome = step(&path, &stub, exchange_id, family, 1).unwrap();
        assert!(
            matches!(outcome, StepOutcome::Snapshotted { .. }),
            "{family:?}: resume discovers, registers and snapshots: {outcome:?}"
        );
        assert_eq!(pool_ids(&path), vec![1, 2], "{family:?}: one new id only");
        let detail = match family {
            Family::V2 => v2_detail_row(&path, 2),
            Family::V3 => v3_detail_row(&path, 2),
        };
        assert_eq!(detail, 1, "{family:?}: detail row committed once");
        let conn = Connection::open(&path).unwrap();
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
            "{family:?}: resumed discovery allocated id 2 and snapshotted it"
        );
    }
}

fn assert_live_window_cursor_writes<A: PoolSyncAdapter>(
    coordinator: &mut PoolSyncCoordinator<A, DbPoolSyncStore<'_>>,
    ledger: &degenbot_db::sql_ledger::LedgerDb,
    stub: &StubNode,
    count: usize,
    family: Family,
) {
    let baseline = ledger.records().unwrap().len();
    let outcome = coordinator.step().unwrap();
    assert!(
        matches!(outcome, StepOutcome::CaughtUpOnly { .. }),
        "{family:?}: live window: {outcome:?}"
    );
    let trace = coordinator.trace().to_vec();
    let coverage: Vec<_> = trace
        .iter()
        .filter_map(|entry| match entry {
            CoordinatorTrace::CoverageAdvanced { subjects, .. } => Some(subjects.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(coverage.len(), 1, "{family:?}: one commit window");
    assert_eq!(
        coverage[0].len(),
        count,
        "{family:?}: every live cursor once"
    );
    assert!(
        stub.state().get_logs_count() > count,
        "{family:?}: multiple RPC subchunks in the window"
    );
    let records = ledger.records().unwrap();
    let captured = &records[baseline..];
    let cursor_updates = captured
        .iter()
        .filter(|record| {
            record
                .normalized_sql
                .starts_with("UPDATE pool_sync_cursors")
        })
        .count();
    assert_eq!(
        cursor_updates, count,
        "{family:?}: one cursor UPDATE per live cursor, not per subchunk: {captured:?}"
    );
}

/// Write amplification: many live cursors and many RPC subchunks inside ONE
/// commit window advance each cursor once (cursor UPDATE count == live cursors,
/// never live cursors x subchunks).
#[test]
#[expect(clippy::too_many_lines)]
fn family_bounded_window_advances_each_live_cursor_once() {
    use degenbot_db::sql_ledger::LedgerDb;
    for family in [Family::V2, Family::V3] {
        let count = 6_usize;
        let dir = TempDir::new().unwrap();
        let path = dir.path().join(format!("{}-many.db", family.kind()));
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
            for id in 1..=i64::try_from(count).unwrap() {
                let address = Address::repeat_byte(u8::try_from(id + 0x40).unwrap());
                conn.execute(
                    "INSERT INTO pools (id, address, chain, kind, token0_id, token1_id, exchange_id) \
                     VALUES (?1, ?2, ?3, ?4, 1, 2, ?5)",
                    params![
                        id,
                        address.to_checksum(None),
                        CHAIN,
                        family.kind(),
                        exchange.id
                    ],
                )
                .unwrap();
                let sql = match family {
                    Family::V2 => format!(
                        "INSERT INTO {} (pool_id, fee_token0, fee_token1, fee_denominator) \
                         VALUES (?1, 3, 3, 1000)",
                        family.marker_table()
                    ),
                    Family::V3 => format!(
                        "INSERT INTO {} (pool_id, tick_spacing, fee_token0, fee_token1, \
                         fee_denominator) VALUES (?1, 60, 3000, 3000, 1000000)",
                        family.marker_table()
                    ),
                };
                conn.execute(&sql, params![id]).unwrap();
            }
            exchange.id
        };
        let mut pools = Vec::new();
        for id in 1..=count {
            let mut stub = stub_pool();
            stub.pool = Address::repeat_byte(u8::try_from(id + 0x40).unwrap());
            pools.push(stub);
        }
        let mut state = StubState::new(CHAIN as u64, 18, pools);
        state.honor_log_address_filter = true;
        let stub = StubNode::spawn(state);
        let known: Vec<PoolSubject> = (1..=i64::try_from(count).unwrap())
            .map(|id| PoolSubject::Pool { id })
            .collect();
        // Initial snapshot of every pool at block 20.
        {
            let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
            let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
            let store = DbPoolSyncStore::new(&updater, exchange_id);
            let outcome = match family {
                Family::V2 => {
                    let adapter = V2PoolAdapter::new(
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
                        &known
                            .iter()
                            .map(|subject| {
                                (
                                    subject.id(),
                                    Address::repeat_byte(
                                        u8::try_from(subject.id() + 0x40).unwrap(),
                                    ),
                                )
                            })
                            .collect::<Vec<_>>(),
                    )
                    .unwrap();
                    let mut coordinator =
                        PoolSyncCoordinator::new(adapter, store, exchange_id, count, &known)
                            .unwrap();
                    coordinator.step().unwrap()
                }
                Family::V3 => {
                    let adapter = V3PoolAdapter::new(
                        &updater,
                        Arc::new(provider(&stub)),
                        V3AdapterSpec {
                            exchange_id,
                            chain_id: CHAIN,
                            factory: FACTORY,
                            kind: String::from("uniswap_v3"),
                            fee_denominator: 1_000_000,
                        },
                        &known
                            .iter()
                            .map(|subject| {
                                (
                                    subject.id(),
                                    Address::repeat_byte(
                                        u8::try_from(subject.id() + 0x40).unwrap(),
                                    ),
                                )
                            })
                            .collect::<Vec<_>>(),
                    )
                    .unwrap();
                    let mut coordinator =
                        PoolSyncCoordinator::new(adapter, store, exchange_id, count, &known)
                            .unwrap();
                    coordinator.step().unwrap()
                }
            };
            assert!(
                matches!(outcome, StepOutcome::Snapshotted { .. }),
                "{family:?}: initial snapshot: {outcome:?}"
            );
        }
        {
            let mut state = stub.state();
            state.latest = 80;
            state.finalized = 78;
            for id in 1..=u64::try_from(count).unwrap() {
                let pool = Address::repeat_byte(u8::try_from(id + 0x40).unwrap());
                let log = match family {
                    Family::V2 => v2_sync_log(pool, 1_500, 2_500, 70, id),
                    Family::V3 => {
                        v3_mint_log(pool, Address::repeat_byte(0x11), -60, 60, 500, 70, id)
                    }
                };
                state.logs.push(log);
            }
        }
        let (ledger, _state) = LedgerDb::open_for_writes(&path).unwrap();
        let updater = PoolUpdaterDb::borrow_fixture(ledger.db());
        let census: Vec<(i64, Address)> = known
            .iter()
            .map(|subject| {
                (
                    subject.id(),
                    Address::repeat_byte(u8::try_from(subject.id() + 0x40).unwrap()),
                )
            })
            .collect();
        match family {
            Family::V2 => {
                let adapter = V2PoolAdapter::new(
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
                    &census,
                )
                .unwrap()
                .with_max_blocks_per_request(5);
                let store = DbPoolSyncStore::new(&updater, exchange_id);
                let mut coordinator =
                    PoolSyncCoordinator::new(adapter, store, exchange_id, count, &known)
                        .unwrap()
                        .with_catch_up_chunk_blocks(100_000);
                assert_live_window_cursor_writes(&mut coordinator, &ledger, &stub, count, family);
            }
            Family::V3 => {
                let adapter = V3PoolAdapter::new(
                    &updater,
                    Arc::new(provider(&stub)),
                    V3AdapterSpec {
                        exchange_id,
                        chain_id: CHAIN,
                        factory: FACTORY,
                        kind: String::from("uniswap_v3"),
                        fee_denominator: 1_000_000,
                    },
                    &census,
                )
                .unwrap()
                .with_max_blocks_per_request(5);
                let store = DbPoolSyncStore::new(&updater, exchange_id);
                let mut coordinator =
                    PoolSyncCoordinator::new(adapter, store, exchange_id, count, &known)
                        .unwrap()
                        .with_catch_up_chunk_blocks(100_000);
                assert_live_window_cursor_writes(&mut coordinator, &ledger, &stub, count, family);
            }
        }
    }
}
