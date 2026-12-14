//! A V3 pool behind the sync coordinator (ADR-119): the family's pinned snapshot
//! read and its family rows commit at one fresh pin, through the same store and
//! cursor semantics the V4 adapters use.
//!
//! PARTIAL (see the lane sign-off): this file proves the V3 snapshot path. The V3
//! catch-up fold, V3 discovery, and the V2 family are named as unmet there.
#![expect(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::sync::Arc;

use alloy::primitives::{Address, U256};
use common::bootstrap_node::{
    block_hash, mark_removed, v3_burn_log, v3_mint_log, v3_pool_created_log, v4_log, StubNode,
    StubPool, StubState,
};
use degenbot_core::runtime::get_runtime;
use degenbot_db::fixture::FixtureDb;
use degenbot_db::sync::{BlockCoordinate, PoolSubject};
use degenbot_db::PoolUpdaterDb;
use degenbot_pool_updater::{
    CoordinatorTrace, DbPoolSyncStore, PoolSyncAdapter, PoolSyncCoordinator, StepOutcome,
    V3AdapterSpec, V3EventPayload, V3PoolAdapter,
};
use degenbot_rpc::provider::AlloyProvider;
use rusqlite::{params, Connection};
use tempfile::TempDir;

const CHAIN: i64 = 1;
const FACTORY: Address = Address::repeat_byte(0xf3);

fn pool_address() -> Address {
    Address::repeat_byte(0xa1)
}

/// A temp DB with one `uniswap_v3` exchange and one V3 pool row (`pools.id` 1).
fn seeded() -> (TempDir, std::path::PathBuf, i64) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("v3-family.db");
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
            params![pool_address().to_checksum(None), CHAIN, exchange.id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO uniswap_v3_pools (pool_id, tick_spacing, fee_token0, fee_token1, \
             fee_denominator) VALUES (1, 60, 3000, 3000, 1_000_000)",
            [],
        )
        .unwrap();
        exchange.id
    };
    (dir, path, exchange_id)
}

fn stub_pool() -> StubPool {
    StubPool {
        pool: pool_address(),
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

fn tick_rows(path: &std::path::Path) -> Vec<i64> {
    let conn = Connection::open(path).unwrap();
    let mut statement = conn
        .prepare("SELECT tick FROM liquidity_positions WHERE pool_id = 1 ORDER BY tick")
        .unwrap();
    statement
        .query_map([], |row| row.get::<_, i64>(0))
        .unwrap()
        .map(|row| row.unwrap())
        .collect()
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

fn marker(path: &std::path::Path) -> (Option<i64>, Option<i64>) {
    let conn = Connection::open(path).unwrap();
    conn.query_row(
        "SELECT liquidity_update_block, liquidity_update_log_index FROM uniswap_v3_pools \
         WHERE pool_id = 1",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .unwrap()
}

/// One pinned batch commits the V3 tick map AND the cursor that certifies it.
#[test]
fn a_v3_pool_commits_its_tick_map_and_cursor_at_one_pin() {
    let (_dir, path, exchange_id) = seeded();
    let mut state = StubState::new(CHAIN as u64, 88, vec![stub_pool()]);
    state.honor_log_address_filter = true;
    let stub = StubNode::spawn(state);
    let provider = provider(&stub);

    {
        let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
        let adapter = V3PoolAdapter::new(
            &updater,
            Arc::new(provider.clone()),
            V3AdapterSpec {
                exchange_id,
                chain_id: CHAIN,
                factory: FACTORY,
                kind: "uniswap_v3".to_string(),
                fee_denominator: 1_000_000,
            },
            &[(1, pool_address())],
        )
        .unwrap();
        let store = DbPoolSyncStore::new(&updater, exchange_id);
        let mut coordinator = PoolSyncCoordinator::new(
            adapter,
            store,
            exchange_id,
            4,
            &[PoolSubject::Pool { id: 1 }],
        )
        .unwrap();
        let outcome = coordinator.step().unwrap();
        assert_eq!(
            outcome,
            StepOutcome::Snapshotted {
                pin: BlockCoordinate::new(90, block_hash(90).parse().unwrap()),
                subjects: vec![PoolSubject::Pool { id: 1 }],
            }
        );
    }

    assert_eq!(tick_rows(&path), vec![-120, 120], "the pin's map committed");
    assert_eq!(
        marker(&path),
        (Some(90), Some(0)),
        "the shipped (H, 0) snapshot marker"
    );
    assert_eq!(
        cursor(&path),
        (String::from("catching_up"), Some(90), Some(90))
    );
    assert_eq!(
        stub.state().v4_extsload_calls,
        0,
        "a V3 batch issues no V4 storage read"
    );
}

// ── shared drive ─────────────────────────────────────────────

/// The subclass table a family's marker lives in.
fn subclass_table(kind: &str) -> &'static str {
    match kind {
        "sushiswap_v3" => "sushiswap_v3_pools",
        "pancakeswap_v3" => "pancakeswap_v3_pools",
        "aerodrome_v3" => "aerodrome_v3_pools",
        _ => "uniswap_v3_pools",
    }
}

/// A temp DB with one V3 exchange (`kind`) and one pool row (`pools.id` 1).
fn seeded_kind(kind: &str) -> (TempDir, std::path::PathBuf, i64) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join(format!("{kind}.db"));
    let exchange_id = {
        let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let exchange = db.upsert_exchange(CHAIN, kind, FACTORY, None).unwrap();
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
            params![pool_address().to_checksum(None), CHAIN, kind, exchange.id],
        )
        .unwrap();
        conn.execute(
            &format!(
                "INSERT INTO {} (pool_id, tick_spacing, fee_token0, fee_token1, fee_denominator) \
                 VALUES (1, 60, 3000, 3000, 1_000_000)",
                subclass_table(kind)
            ),
            [],
        )
        .unwrap();
        exchange.id
    };
    (dir, path, exchange_id)
}

fn marker_in(path: &std::path::Path, kind: &str) -> (Option<i64>, Option<i64>) {
    let conn = Connection::open(path).unwrap();
    conn.query_row(
        &format!(
            "SELECT liquidity_update_block, liquidity_update_log_index FROM {} WHERE pool_id = 1",
            subclass_table(kind)
        ),
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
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

/// One coordinator step over the seeded pool.
fn drive(
    path: &std::path::Path,
    stub: &StubNode,
    exchange_id: i64,
    kind: &str,
) -> Result<degenbot_pool_updater::StepOutcome, degenbot_pool_updater::CoordinatorError> {
    let (fixture, _state) = FixtureDb::open_for_writes(path).unwrap();
    let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
    let provider = provider(stub);
    let adapter = V3PoolAdapter::new(
        &updater,
        Arc::new(provider),
        V3AdapterSpec {
            exchange_id,
            chain_id: CHAIN,
            factory: FACTORY,
            kind: kind.to_string(),
            fee_denominator: 1_000_000,
        },
        &[(1, pool_address())],
    )
    .unwrap();
    let store = DbPoolSyncStore::new(&updater, exchange_id);
    let mut coordinator = PoolSyncCoordinator::new(
        adapter,
        store,
        exchange_id,
        4,
        &[PoolSubject::Pool { id: 1 }],
    )
    .unwrap();
    coordinator.step()
}

/// Pin the pool at 90 (head 90), then hand the test a live stub.
fn pinned(kind: &str) -> (TempDir, std::path::PathBuf, i64, StubNode) {
    let (dir, path, exchange_id) = seeded_kind(kind);
    let mut state = StubState::new(CHAIN as u64, 88, vec![stub_pool()]);
    state.honor_log_address_filter = true;
    let stub = StubNode::spawn(state);
    let outcome = drive(&path, &stub, exchange_id, kind).unwrap();
    assert!(matches!(outcome, StepOutcome::Snapshotted { .. }));
    assert_eq!(tick_rows(&path), vec![-120, 120]);
    (dir, path, exchange_id, stub)
}

// ── B4-SC1: the behaviour suite ───────────────────────────────

/// A `Mint` folds into the committed map through the kernel, and its marker and
/// receipt commit beside it.
#[test]
fn a_v3_mint_folds_into_the_committed_map() {
    let (_dir, path, exchange_id, stub) = pinned("uniswap_v3");
    {
        let mut state = stub.state();
        state.latest = 100;
        state.finalized = 98;
        state.logs.push(v3_mint_log(
            pool_address(),
            Address::repeat_byte(0x11),
            -60,
            60,
            500,
            95,
            1,
        ));
    }
    let outcome = drive(&path, &stub, exchange_id, "uniswap_v3").unwrap();
    assert_eq!(
        outcome,
        StepOutcome::CaughtUpOnly {
            head: BlockCoordinate::new(100, block_hash(100).parse().unwrap())
        }
    );
    assert_eq!(tick_rows(&path), vec![-120, -60, 60, 120]);
    assert_eq!(marker_in(&path, "uniswap_v3"), (Some(95), Some(1)));
    assert_eq!(receipts(&path), vec![(95, 1)]);
    assert_eq!(cursor(&path), (String::from("ready"), Some(90), Some(100)));
}

/// A `Burn` that empties a tick deletes its row, and the marker follows.
#[test]
fn a_v3_burn_drains_the_tick_it_empties() {
    let (_dir, path, exchange_id, stub) = pinned("uniswap_v3");
    {
        let mut state = stub.state();
        state.latest = 100;
        state.finalized = 98;
        state.logs.push(v3_burn_log(
            pool_address(),
            Address::repeat_byte(0x11),
            -120,
            0,
            20,
            95,
            1,
        ));
    }
    drive(&path, &stub, exchange_id, "uniswap_v3").unwrap();
    assert_eq!(
        tick_rows(&path),
        vec![120],
        "the emptied tick's row is gone"
    );
    assert_eq!(marker_in(&path, "uniswap_v3"), (Some(95), Some(1)));
}

/// B4-C3: an off-grid or inverted movement is refused as evidence (not folded in
/// release, not panicked on in debug), for both `Mint` and `Burn`.
#[test]
fn off_grid_and_inverted_v3_movements_are_refused() {
    for (label, log) in [
        (
            "mint off grid",
            v3_mint_log(
                pool_address(),
                Address::repeat_byte(0x11),
                -90,
                90,
                5,
                95,
                1,
            ),
        ),
        (
            "burn off grid",
            v3_burn_log(
                pool_address(),
                Address::repeat_byte(0x11),
                -90,
                90,
                5,
                95,
                1,
            ),
        ),
        (
            "mint inverted",
            v3_mint_log(
                pool_address(),
                Address::repeat_byte(0x11),
                120,
                -120,
                5,
                95,
                1,
            ),
        ),
        (
            "burn inverted",
            v3_burn_log(
                pool_address(),
                Address::repeat_byte(0x11),
                120,
                -120,
                5,
                95,
                1,
            ),
        ),
    ] {
        let (_dir, path, exchange_id, stub) = pinned("uniswap_v3");
        {
            let mut state = stub.state();
            state.latest = 100;
            state.finalized = 98;
            state.logs.push(log);
        }
        let error =
            drive(&path, &stub, exchange_id, "uniswap_v3").expect_err("the movement is refused");
        let text = format!("{error}");
        assert!(
            text.contains("grid") || text.contains("lower tick must be below"),
            "{label}: {text}"
        );
        assert_eq!(tick_rows(&path), vec![-120, 120], "{label}: nothing folded");
        assert_eq!(
            receipts(&path),
            Vec::<(i64, i64)>::new(),
            "{label}: no receipt"
        );
    }
}

/// A `Swap` is sequenced as coverage evidence and moves no tick row.
#[test]
fn a_v3_swap_is_sequenced_without_touching_the_tick_map() {
    let (_dir, path, exchange_id, stub) = pinned("uniswap_v3");
    {
        let mut state = stub.state();
        state.latest = 100;
        state.finalized = 98;
        let mut data = Vec::with_capacity(160);
        for value in [
            U256::ZERO,
            U256::ZERO,
            U256::from(1_u8) << 96,
            U256::from(1_000_000u64),
            U256::ZERO,
        ] {
            data.extend_from_slice(&value.to_be_bytes::<32>());
        }
        let topics = vec![
            degenbot_decoders::v3_swap_decoder::V3_SWAP_TOPIC,
            Address::repeat_byte(0x11).into_word(),
            Address::repeat_byte(0x12).into_word(),
        ];
        state.logs.push(v4_log(pool_address(), topics, data, 95, 1));
    }
    drive(&path, &stub, exchange_id, "uniswap_v3").unwrap();
    assert_eq!(
        tick_rows(&path),
        vec![-120, 120],
        "a swap moves no tick row"
    );
    assert_eq!(receipts(&path), vec![(95, 1)], "the swap is receipted");
    assert_eq!(
        marker_in(&path, "uniswap_v3"),
        (Some(90), Some(0)),
        "the liquidity marker does not move for a swap"
    );
}

/// B4-C2 plus B4-SC1: EVERY V3 subclass keeps its marker on its own subclass
/// table, and catch-up advances it twice (the second chunk proves sustained
/// progress past an existing marker).
#[test]
fn a_non_uniswap_v3_subclass_advances_its_marker_twice() {
    for kind in [
        "uniswap_v3",
        "sushiswap_v3",
        "pancakeswap_v3",
        "aerodrome_v3",
    ] {
        one_subclass_advances_its_marker_twice(kind);
    }
}

fn one_subclass_advances_its_marker_twice(kind: &str) {
    let (_dir, path, exchange_id, stub) = pinned(kind);
    {
        let mut state = stub.state();
        state.latest = 100;
        state.finalized = 98;
        state.logs.push(v3_mint_log(
            pool_address(),
            Address::repeat_byte(0x11),
            -60,
            60,
            500,
            95,
            1,
        ));
    }
    drive(&path, &stub, exchange_id, kind).unwrap();
    assert_eq!(marker_in(&path, kind), (Some(95), Some(1)));

    {
        let mut state = stub.state();
        state.latest = 110;
        state.finalized = 108;
        state.logs.push(v3_mint_log(
            pool_address(),
            Address::repeat_byte(0x11),
            -60,
            60,
            100,
            105,
            1,
        ));
    }
    drive(&path, &stub, exchange_id, kind).unwrap();
    assert_eq!(
        marker_in(&path, kind),
        (Some(105), Some(1)),
        "the second chunk advances the marker again"
    );
    assert_eq!(receipts(&path), vec![(95, 1), (105, 1)]);
}

/// B4-SC1: the shared removed-log refusal, through the V3 adapter.
#[test]
fn a_removed_v3_log_refuses_the_range() {
    let (_dir, path, exchange_id, stub) = pinned("uniswap_v3");
    {
        let mut state = stub.state();
        state.latest = 100;
        state.finalized = 98;
        let log = v3_mint_log(
            pool_address(),
            Address::repeat_byte(0x11),
            -60,
            60,
            500,
            95,
            1,
        );
        state.logs.push(mark_removed(log));
    }
    let outcome = drive(&path, &stub, exchange_id, "uniswap_v3").unwrap();
    assert!(
        matches!(outcome, StepOutcome::Snapshotted { pin: committed, .. } if committed.block_number() == 100),
        "the refused pool resnapshots at the fresh head: {outcome:?}"
    );
    assert_eq!(
        tick_rows(&path),
        vec![-120, 120],
        "the removed movement never folds"
    );
    assert_eq!(receipts(&path), Vec::<(i64, i64)>::new());
}

/// B4-C4: a census whose id disagrees with the committed row, and a census that
/// names one address twice, are both refused at construction.
#[test]
fn a_mismatched_or_duplicated_census_is_refused() {
    let (_dir, path, exchange_id) = seeded_kind("uniswap_v3");
    let stub = StubNode::spawn({
        let mut state = StubState::new(CHAIN as u64, 88, vec![stub_pool()]);
        state.honor_log_address_filter = true;
        state
    });
    let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
    let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
    for census in [
        vec![(7_i64, pool_address())],
        vec![(2_i64, pool_address())],
        vec![(1_i64, pool_address()), (2, pool_address())],
    ] {
        let error = V3PoolAdapter::new(
            &updater,
            Arc::new(provider(&stub)),
            V3AdapterSpec {
                exchange_id,
                chain_id: CHAIN,
                factory: FACTORY,
                kind: "uniswap_v3".to_string(),
                fee_denominator: 1_000_000,
            },
            &census,
        )
        .err()
        .expect("the census is refused");
        assert!(
            format!("{error}").contains("census"),
            "the refusal names the census: {error}"
        );
    }
}

fn v3_detail_count(path: &std::path::Path, pool_id: i64) -> i64 {
    let conn = Connection::open(path).unwrap();
    conn.query_row(
        "SELECT COUNT(*) FROM uniswap_v3_pools WHERE pool_id = ?1",
        params![pool_id],
        |row| row.get(0),
    )
    .unwrap()
}

fn pool_row_count(path: &std::path::Path) -> i64 {
    let conn = Connection::open(path).unwrap();
    conn.query_row("SELECT COUNT(*) FROM pools", [], |row| row.get(0))
        .unwrap()
}

/// One coordinator step, returning the sequencing trace as well.
fn drive_trace(
    path: &std::path::Path,
    stub: &StubNode,
    exchange_id: i64,
    kind: &str,
) -> (StepOutcome, Vec<CoordinatorTrace>) {
    let (fixture, _state) = FixtureDb::open_for_writes(path).unwrap();
    let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
    let provider = provider(stub);
    let adapter = V3PoolAdapter::new(
        &updater,
        Arc::new(provider),
        V3AdapterSpec {
            exchange_id,
            chain_id: CHAIN,
            factory: FACTORY,
            kind: kind.to_string(),
            fee_denominator: 1_000_000,
        },
        &[(1, pool_address())],
    )
    .unwrap();
    let store = DbPoolSyncStore::new(&updater, exchange_id);
    let mut coordinator = PoolSyncCoordinator::new(
        adapter,
        store,
        exchange_id,
        4,
        &[PoolSubject::Pool { id: 1 }],
    )
    .unwrap();
    let outcome = coordinator.step().unwrap();
    (outcome, coordinator.trace().to_vec())
}

/// B4-C1: a creation write that rolls back must leave the SAME instance able to
/// retry: the next scan's total rebuild drops the identity whose row is absent,
/// so the retry writes the row instead of skipping it.
#[test]
fn a_rolled_back_v3_creation_is_retried_by_the_same_instance() {
    let (_dir, path, exchange_id) = seeded_kind("uniswap_v3");
    let new_pool = Address::repeat_byte(0xa2);
    let mut state = StubState::new(CHAIN as u64, 88, vec![stub_pool()]);
    state.honor_log_address_filter = true;
    state.logs.push(v3_pool_created_log(
        FACTORY,
        Address::repeat_byte(0x01),
        Address::repeat_byte(0x02),
        3_000,
        60,
        new_pool,
        95,
        1,
    ));
    let stub = StubNode::spawn(state);
    let (fixture, _s) = FixtureDb::open_for_writes(&path).unwrap();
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
        &[(1, pool_address())],
    )
    .unwrap();
    let through = BlockCoordinate::new(100, block_hash(100).parse().unwrap());
    let creation = |adapter: &mut V3PoolAdapter<'_>| {
        adapter
            .scan_events(90, through)
            .unwrap()
            .into_events()
            .into_iter()
            .find(|event| matches!(event.payload(), V3EventPayload::Creation(_)))
            .expect("the scan names the creation")
    };

    let first = creation(&mut adapter);
    {
        let mut guard = fixture.lock();
        let transaction = guard.transaction().unwrap();
        adapter
            .apply_event(&first, Some(&*transaction))
            .expect("the creation write succeeds inside the transaction");
        // Dropped without a commit: the row rolls back.
    }
    assert_eq!(
        pool_row_count(&path),
        2,
        "the creation door named the base row at scan time"
    );
    assert_eq!(
        v3_detail_count(&path, 2),
        0,
        "the rolled-back chunk wrote no detail row"
    );

    let retry = creation(&mut adapter);
    {
        let mut guard = fixture.lock();
        let transaction = guard.transaction().unwrap();
        adapter
            .apply_event(&retry, Some(&*transaction))
            .expect("the retry writes the row");
        transaction.commit().unwrap();
    }
    assert_eq!(
        v3_detail_count(&path, 2),
        1,
        "the retry wrote the detail row for the id the door named"
    );
}

/// A creation delivered twice names ONE subject, so the coordinator collapses
/// the copies and exactly one pool row exists afterwards.
#[test]
fn a_repeated_v3_pool_created_creates_one_pool() {
    let (_dir, path, exchange_id, stub) = pinned("uniswap_v3");
    let new_pool = Address::repeat_byte(0xa2);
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
        for _ in 0..2 {
            state.logs.push(v3_pool_created_log(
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
    }
    let (_outcome, trace) = drive_trace(&path, &stub, exchange_id, "uniswap_v3");
    let discovered: Vec<i64> = trace
        .iter()
        .filter_map(|entry| match entry {
            CoordinatorTrace::PoolDiscovered { subject } => Some(subject.id()),
            _ => None,
        })
        .collect();
    assert_eq!(discovered, vec![2], "one discovery, not two: {trace:?}");
    assert_eq!(
        pool_row_count(&path),
        2,
        "exactly one row for the one new pool"
    );
}

/// The commit-time fence covers the V3 family door: a concurrent replacement
/// between the scan and the apply is refused, not overwritten.
#[test]
fn a_concurrent_v3_family_write_between_the_scan_and_the_apply_is_refused() {
    let (_dir, path, exchange_id, stub) = pinned("uniswap_v3");
    {
        let mut state = stub.state();
        state.latest = 100;
        state.finalized = 98;
        state.logs.push(v3_mint_log(
            pool_address(),
            Address::repeat_byte(0x11),
            -60,
            60,
            500,
            95,
            1,
        ));
    }
    let (fixture, _s) = FixtureDb::open_for_writes(&path).unwrap();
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
        &[(1, pool_address())],
    )
    .unwrap();
    let through = BlockCoordinate::new(100, block_hash(100).parse().unwrap());
    let scanned = adapter.scan_events(90, through).unwrap().into_events();
    assert_eq!(scanned.len(), 1, "the scan names the movement");

    // A concurrent family write stamps a different marker and a different map.
    {
        let mut ticks: hashbrown::HashMap<i32, degenbot_db::ApplyLiquidityAtTick> =
            hashbrown::HashMap::new();
        ticks.insert(
            240,
            degenbot_db::ApplyLiquidityAtTick {
                liquidity_net: 11,
                liquidity_gross: alloy::primitives::U128::from(11_u64),
                block: 97,
            },
        );
        let guard = fixture.lock();
        degenbot_db::sync::pool_sync_family::replace_v3_liquidity_map(
            &guard,
            1,
            &ticks,
            degenbot_db::BlockLog {
                block: 97,
                log_index: 2,
            },
        )
        .expect("the concurrent replacement commits");
    }
    let error = {
        let mut guard = fixture.lock();
        let transaction = guard.transaction().unwrap();
        adapter
            .apply_event(&scanned[0], Some(&*transaction))
            .err()
            .expect("the fence refuses the stale base")
    };
    assert!(
        format!("{error}").contains("moved under the scan"),
        "the refusal names the divergence: {error}"
    );
    assert_eq!(tick_rows(&path), vec![240], "the concurrent map survives");
}

/// Two of the three shared refusals, exercised through the V3 adapter: a
/// matching log with no position, and a matching log that does not decode.
#[test]
fn a_positionless_and_an_undecodable_v3_movement_are_refused() {
    for (label, log, needle) in [
        (
            "positionless",
            serde_json::Value::Null,
            "no complete position",
        ),
        ("undecodable", serde_json::Value::Null, "does not decode"),
    ] {
        let (_dir, path, exchange_id, stub) = pinned("uniswap_v3");
        {
            let mut state = stub.state();
            state.latest = 100;
            state.finalized = 98;
            let mut entry = v3_mint_log(
                pool_address(),
                Address::repeat_byte(0x11),
                -60,
                60,
                500,
                95,
                1,
            );
            if label == "positionless" {
                entry["logIndex"] = serde_json::Value::Null;
            } else {
                // Same signature, truncated body.
                let topics = vec![
                    degenbot_decoders::v3_mint_burn_decoder::V3_MINT_TOPIC,
                    Address::repeat_byte(0x11).into_word(),
                    Address::repeat_byte(0x11).into_word(),
                    Address::repeat_byte(0x11).into_word(),
                ];
                entry = v4_log(pool_address(), topics, vec![0_u8; 32], 95, 1);
            }
            state.logs.push(entry);
        }
        let error = drive(&path, &stub, exchange_id, "uniswap_v3")
            .err()
            .expect("the log is refused");
        let text = format!("{error}");
        assert!(text.contains(needle), "{label}: {text}");
        assert_eq!(tick_rows(&path), vec![-120, 120], "{label}: nothing folded");
        let _ = log;
    }
}
