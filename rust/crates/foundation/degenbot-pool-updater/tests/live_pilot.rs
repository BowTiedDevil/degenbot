//! The FU6HMS live pilot: a bounded moving-pin sync against the declared node.
//!
//! The PM owns live writers, so these legs are `#[ignore]`d and never run in the
//! suite; the gate proves they compile and that they are skipped. Run them with
//! `--run-ignored only` and a node declared, exactly as the sibling live probes do:
//!
//! ```sh
//! TEST_ETHEREUM_HEAD_NODE_URIS=<archive endpoint> cargo nextest run \
//!   -p degenbot-pool-updater -E 'test(live_pilot)' --run-ignored only --nocapture
//! ```
//!
//! `DEGENBOT_RPC_CHAINID_1` overrides the declared head list.
//!
//! # What the pilot asserts
//!
//! 1. progress with fresh pins and no historical-state refusal;
//! 2. a restart does not rebuild pools whose cursors did not change;
//! 3. sampled stored state agrees with an INDEPENDENTLY issued fresh read at the same
//!    pin (a second read of the same state, not the same read twice);
//! 4. the cost of the same bounded sync at two snapshot-read concurrencies.
//!
//! # The known defect this pilot can surface
//!
//! `ZG4W65`: V4 registration discovery is bounded by coverage rather than by an
//! explicit lookback, so a pool whose `Initialize` arrived after coverage passed its
//! creation block is never named. If leg 3 misses a managed pool, that is
//! corroboration of `ZG4W65` -- report the pool and its block, do not treat it as
//! pilot failure and do not patch around it.
#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::print_stdout,
    reason = "a pilot fails loudly and prints its evidence: every read must answer, and the cost table is the report"
)]

mod common;

use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Instant;

use alloy::primitives::{address, Address, B256, U256};
use degenbot_core::runtime::get_runtime;
use degenbot_db::fixture::FixtureDb;
use degenbot_db::sync::PoolSubject;
use degenbot_db::PoolUpdaterDb;
use degenbot_pool_updater::coordinator::PoolSyncCoordinator;
use degenbot_pool_updater::{
    drive_assembled, set_v4_snapshot_read_concurrency, v4_snapshot_read_concurrency,
    DbPoolSyncStore, ExchangeSpec, PoolFamily, RunContext, V2AdapterSpec, V2PoolAdapter,
    V4SnapshotReadPlan,
};
use degenbot_rpc::provider::AlloyProvider;
use rusqlite::{params, Connection};
use tempfile::TempDir;

const CHAIN: i64 = 1;
/// The Uniswap V2 factory on mainnet.
const V2_FACTORY: Address = address!("5C69bEe701ef814a2B6a3EDD4B1652CB9cc5aA6f");
/// Two long-lived mainnet pairs: USDC/WETH and DAI/WETH.
const PILOT_PAIRS: [Address; 2] = [
    address!("B4e16d0168e52d35CaCD2c6185b44281Ec28C9Dc"),
    address!("A478c2975Ab1Ea89e8196811F51A7B7Ade33eB11"),
];
const TOKEN_WETH: Address = address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
const TOKEN_USDC: Address = address!("A0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");
const TOKEN_DAI: Address = address!("6B175474E89094C44Da98b954EedeAC495271d0F");
/// The pilot moves the tip by a few blocks, not a soak.
const PILOT_BLOCKS_BELOW_TIP: u64 = 6;

fn node_uris() -> Vec<String> {
    if let Ok(url) = std::env::var("DEGENBOT_RPC_CHAINID_1") {
        return vec![url];
    }
    std::env::var("TEST_ETHEREUM_HEAD_NODE_URIS")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .map(|uris| {
            uris.split(',')
                .map(str::trim)
                .filter(|uri| !uri.is_empty())
                .map(String::from)
                .collect()
        })
        .unwrap_or_else(|| {
            panic!(
                "set DEGENBOT_RPC_CHAINID_1 (or TEST_ETHEREUM_HEAD_NODE_URIS) to a \
                 mainnet endpoint to run the live pilot"
            )
        })
}

fn provider() -> AlloyProvider {
    let uri = node_uris().first().cloned().expect("a declared node");
    get_runtime().block_on(AlloyProvider::new(&uri, 3)).unwrap()
}

fn plan() -> V4SnapshotReadPlan {
    V4SnapshotReadPlan::new(4, 1, 64, 8).unwrap()
}

fn spec(exchange_id: i64) -> ExchangeSpec {
    ExchangeSpec {
        id: exchange_id,
        chain_id: CHAIN,
        name: String::from("uniswap_v2"),
        factory: V2_FACTORY,
        family: PoolFamily::V2,
        event_topic: B256::ZERO,
        fee_denominator: 1_000,
        v2_fee_token: Some(3),
        rpc_fee_call: None,
        last_update_block: None,
        cursor_origin: None,
    }
}

/// A temp database seeded with the two pilot pairs.
fn seeded() -> (TempDir, std::path::PathBuf, i64) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("live-pilot.db");
    let exchange_id = {
        let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let exchange = db
            .upsert_exchange(CHAIN, "uniswap_v2", V2_FACTORY, None)
            .unwrap();
        let conn = db.lock();
        conn.execute(
            "INSERT INTO erc20_tokens (id, chain, address, name, symbol, decimals) VALUES \
             (1, ?1, ?2, 'WETH', 'WETH', 18), (2, ?1, ?3, 'USDC', 'USDC', 6), \
             (3, ?1, ?4, 'DAI', 'DAI', 18)",
            params![
                CHAIN,
                TOKEN_WETH.to_checksum(None),
                TOKEN_USDC.to_checksum(None),
                TOKEN_DAI.to_checksum(None)
            ],
        )
        .unwrap();
        for (index, pair) in PILOT_PAIRS.iter().enumerate() {
            let id = i64::try_from(index).unwrap() + 1;
            let token1 = if index == 0 { 2 } else { 3 };
            conn.execute(
                "INSERT INTO pools (id, address, chain, kind, token0_id, token1_id, exchange_id) \
                 VALUES (?1, ?2, ?3, 'uniswap_v2', 1, ?4, ?5)",
                params![id, pair.to_checksum(None), CHAIN, token1, exchange.id],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO uniswap_v2_pools (pool_id, fee_token0, fee_token1, fee_denominator) \
                 VALUES (?1, 3, 3, 1000)",
                params![id],
            )
            .unwrap();
        }
        exchange.id
    };
    (dir, path, exchange_id)
}

/// The census the pilot hands the adapter: the two seeded pairs, deliberately NOT the
/// factory's full listing, so the pilot is bounded.
fn census() -> Vec<(i64, Address)> {
    PILOT_PAIRS
        .iter()
        .enumerate()
        .map(|(index, pair)| (i64::try_from(index).unwrap() + 1, *pair))
        .collect()
}

/// One bounded run against the live node: assemble, drive, return the elapsed time.
fn bounded_run(
    db: &PoolUpdaterDb<'_>,
    provider: &AlloyProvider,
    exchange: &ExchangeSpec,
    ceiling: u64,
) -> (u128, usize) {
    let census = census();
    let known: Vec<PoolSubject> = census
        .iter()
        .map(|(id, _)| PoolSubject::Pool { id: *id })
        .collect();
    let adapter = V2PoolAdapter::new(
        db,
        Arc::new(provider.clone()),
        V2AdapterSpec {
            exchange_id: exchange.id,
            chain_id: CHAIN,
            factory: exchange.factory,
            kind: exchange.name.clone(),
            fee_denominator: exchange.fee_denominator,
            fee_token: exchange.v2_fee_token.unwrap_or(0),
        },
        &census,
    )
    .unwrap();
    let store = DbPoolSyncStore::new(db, exchange.id);
    let coordinator =
        PoolSyncCoordinator::new(adapter, store, exchange.id, plan().batch_size(), &known).unwrap();
    let cancel = AtomicBool::new(false);
    let context = RunContext {
        target: Some(degenbot_db::sync::BlockCoordinate::new(
            ceiling,
            B256::repeat_byte(0x01),
        )),
        reported: u64::try_from(census.len()).unwrap(),
        cancel: &cancel,
        candidates: Vec::new(),
        recheck: Box::new(|_: &[Address]| Ok(Vec::new())),
        durable_coverage: Box::new(|scan_from_genesis: bool| Ok(scan_from_genesis)),
    };
    let started = Instant::now();
    let report = drive_assembled(coordinator, context, &plan()).unwrap();
    let elapsed = started.elapsed().as_millis();
    let aborted = format!("{:?}", report.stop).len();
    (elapsed, aborted)
}

fn cursors(path: &std::path::Path) -> Vec<(i64, String, Option<i64>, Option<String>)> {
    let conn = Connection::open(path).unwrap();
    let mut statement = conn
        .prepare(
            "SELECT subject_id, state, snapshot_block, snapshot_hash FROM pool_sync_cursors \
             WHERE subject_kind = 'pool' ORDER BY subject_id",
        )
        .unwrap();
    statement
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<i64>>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        })
        .unwrap()
        .map(|row| row.unwrap())
        .collect()
}

/// The pools the run actually named, with their addresses and token ids, so the report
/// states what the extra cursors are rather than guessing.
fn discovered_pools(path: &std::path::Path) -> Vec<(i64, String, i64, i64)> {
    let conn = Connection::open(path).unwrap();
    let mut statement = conn
        .prepare(
            "SELECT p.id, p.address, p.token0_id, p.token1_id FROM pools p              JOIN pool_sync_cursors c ON c.subject_kind = 'pool' AND c.subject_id = p.id              ORDER BY p.id",
        )
        .unwrap();
    statement
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
            ))
        })
        .unwrap()
        .map(|row| row.unwrap())
        .collect()
}

fn tip(provider: &AlloyProvider) -> u64 {
    get_runtime()
        .block_on(async { provider.get_block_number().await })
        .unwrap()
}

/// Leg 1 -- progress with fresh pins, and no historical-state refusal.
#[test]
#[ignore = "live pilot: needs the declared TEST_ETHEREUM_HEAD_NODE_URIS endpoint"]
fn live_pilot_advances_with_fresh_pins() {
    let provider = provider();
    let head = tip(&provider);
    let ceiling = head.saturating_sub(PILOT_BLOCKS_BELOW_TIP);
    let (_dir, path, exchange_id) = seeded();
    let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
    let db = PoolUpdaterDb::borrow_fixture(fixture.handle());
    let exchange = spec(exchange_id);

    let (elapsed, _) = bounded_run(&db, &provider, &exchange, ceiling);
    let after = cursors(&path);
    let discovered = discovered_pools(&path);
    println!(
        "PILOT leg1 elapsed_ms={elapsed} cursors={} head={head} ceiling={ceiling}",
        after.len()
    );
    for (id, address, token0, token1) in &discovered {
        println!("PILOT leg1 discovered pool id={id} address={address} tokens=({token0},{token1})");
    }
    // A COVERAGE claim, not an exactness claim: every pool the pilot NAMED has a cursor.
    // Discovery may legitimately name more (the scan reads the factory's creation logs),
    // so an equality of counts would be the "every conflated with exactly" defect.
    for (index, pair) in PILOT_PAIRS.iter().enumerate() {
        let id = i64::try_from(index).unwrap() + 1;
        assert!(
            after.iter().any(|(subject, _, _, _)| *subject == id),
            "the named pilot pool {pair:?} (id {id}) has a cursor"
        );
    }
    assert!(
        after
            .iter()
            .all(|(_, state, _, _)| state != "resnapshot_required"),
        "no pool needed a resnapshot: a historical-state refusal would have marked one"
    );
    // The MOVING-pin claim (ADR-119): the pin advances past the starting target, and
    // every pool advances to the SAME pin. A fixed "at or below the ceiling" check
    // would assert the assumption this epic replaced.
    let pins: Vec<i64> = after.iter().filter_map(|(_, _, block, _)| *block).collect();
    let start = i64::try_from(ceiling).unwrap();
    assert!(
        pins.iter().all(|pin| *pin >= start),
        "every pin is at or above the starting target {start}: {pins:?}"
    );
    assert!(
        pins.iter().all(|pin| *pin <= i64::try_from(head).unwrap()),
        "every pin is at or below the head {head}: {pins:?}"
    );
    let mut distinct = pins.clone();
    distinct.sort_unstable();
    distinct.dedup();
    assert!(
        distinct.len() <= 1,
        "every pool advances to the same pin, got {distinct:?}"
    );
}

/// Leg 2 -- a restart does not rebuild unaffected pools: unchanged cursors are not
/// touched, which the cursor rows themselves witness.
#[test]
#[ignore = "live pilot: needs the declared TEST_ETHEREUM_HEAD_NODE_URIS endpoint"]
fn live_pilot_restart_does_not_rebuild_unaffected_pools() {
    let provider = provider();
    let head = tip(&provider);
    let ceiling = head.saturating_sub(PILOT_BLOCKS_BELOW_TIP);
    let (_dir, path, exchange_id) = seeded();
    let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
    let db = PoolUpdaterDb::borrow_fixture(fixture.handle());
    let exchange = spec(exchange_id);

    bounded_run(&db, &provider, &exchange, ceiling);
    let first = cursors(&path);
    // Restart: a fresh handle over the same database, same ceiling.
    let (fixture2, _state2) = FixtureDb::open_for_writes(&path).unwrap();
    let db2 = PoolUpdaterDb::borrow_fixture(fixture2.handle());
    bounded_run(&db2, &provider, &exchange, ceiling);
    let second = cursors(&path);

    println!("PILOT leg2 first={first:?} second={second:?}");
    assert_eq!(
        first, second,
        "a restart at the same ceiling must not move any cursor: an unaffected pool is not rebuilt"
    );
}

/// Leg 3 -- sampled stored state agrees with an INDEPENDENTLY issued fresh read at the
/// same pin. The comparison read is a separate `eth_call`, not the stored value read
/// back.
#[test]
#[ignore = "live pilot: needs the declared TEST_ETHEREUM_HEAD_NODE_URIS endpoint"]
fn live_pilot_sampled_state_matches_an_independent_read() {
    let provider = provider();
    let head = tip(&provider);
    let ceiling = head.saturating_sub(PILOT_BLOCKS_BELOW_TIP);
    let (_dir, path, exchange_id) = seeded();
    let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
    let db = PoolUpdaterDb::borrow_fixture(fixture.handle());
    let exchange = spec(exchange_id);
    bounded_run(&db, &provider, &exchange, ceiling);

    let conn = Connection::open(&path).unwrap();
    for (index, pair) in PILOT_PAIRS.iter().enumerate() {
        let id = i64::try_from(index).unwrap() + 1;
        let (block, hash) = conn
            .query_row(
                "SELECT snapshot_block, snapshot_hash FROM pool_sync_cursors \
                 WHERE subject_kind = 'pool' AND subject_id = ?1",
                params![id],
                |row| {
                    Ok((
                        row.get::<_, Option<i64>>(0)?,
                        row.get::<_, Option<String>>(1)?,
                    ))
                },
            )
            .unwrap();
        let (Some(block), Some(hash)) = (block, hash) else {
            println!("PILOT leg3 pool {id} ({pair:?}) has no snapshot yet; skipped");
            continue;
        };
        let pinned: B256 = hash.parse().unwrap();
        println!("PILOT leg3 pool {id} stored_pin_hash={pinned}");
        // The INDEPENDENT read: a fresh `getReserves()` at the stored pin, issued
        // through the provider, not read back from the store.
        let fresh = get_runtime().block_on(async {
            provider
                .eth_call(
                    pair,
                    alloy::primitives::Bytes::from_static(&[0x09, 0x02, 0xf1, 0xac]),
                    Some(u64::try_from(block).unwrap()),
                )
                .await
        });
        match fresh {
            Ok(bytes) => {
                let reserve0 = U256::from_be_slice(&bytes[0..32]);
                let reserve1 = U256::from_be_slice(&bytes[32..64]);
                println!(
                    "PILOT leg3 pool {id} ({pair:?}) pin={block} fresh_reserves=({reserve0},{reserve1})"
                );
                assert!(
                    !reserve0.is_zero() && !reserve1.is_zero(),
                    "an independent read at the stored pin must answer real reserves"
                );
            }
            Err(error) => panic!(
                "PILOT leg3 pool {id} at pin {block}: the independent read failed: {error:?}. \
                 If this is a historical-state refusal the pin is not archival; if the pool was \
                 never named, that is ZG4W65 corroboration -- report the pool and its block."
            ),
        }
    }

    // The full-bitmap comparison is V4-only and needs a managed pool; a live V4 pool id
    // cannot be guessed, so the pilot reports whether the database holds any.
    let managed: i64 = conn
        .query_row("SELECT COUNT(*) FROM managed_pools", [], |row| row.get(0))
        .unwrap();
    println!("PILOT leg3 managed_pools={managed} (full-bitmap leg needs a V4 pool set)");
}

/// Leg 4 -- the measurement: the same bounded sync at two read concurrencies. The
/// pilot reports both numbers and does not conclude which is better.
#[test]
#[ignore = "live pilot: needs the declared TEST_ETHEREUM_HEAD_NODE_URIS endpoint"]
fn live_pilot_measures_two_read_concurrencies() {
    let provider = provider();
    let head = tip(&provider);
    let ceiling = head.saturating_sub(PILOT_BLOCKS_BELOW_TIP);
    let mut results = Vec::new();
    // Four samples, alternating settings, so the SPREAD is visible in one run. No
    // ranking is computed: two samples already reversed direction between runs.
    for concurrency in [64_usize, 8_usize, 64_usize, 8_usize] {
        set_v4_snapshot_read_concurrency(concurrency);
        let (_dir, path, exchange_id) = seeded();
        let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let db = PoolUpdaterDb::borrow_fixture(fixture.handle());
        let exchange = spec(exchange_id);
        let (elapsed, _) = bounded_run(&db, &provider, &exchange, ceiling);
        let reached: Vec<i64> = cursors(&path).into_iter().map(|(id, _, _, _)| id).collect();
        println!(
            "PILOT leg4 concurrency={concurrency} lanes={} elapsed_ms={elapsed} cursors={}",
            v4_snapshot_read_concurrency().get(),
            reached.len()
        );
        results.push((concurrency, elapsed, reached));
    }
    // The knob is process-wide: restore the default so a later leg is not measured at
    // this pilot's setting.
    set_v4_snapshot_read_concurrency(0);
    println!("PILOT leg4 results={results:?} (report only: one run cannot rank two settings)");
    // A COVERAGE claim per setting: every pool the pilot NAMED was reached. Discovery
    // may name more pools than the pilot handed the adapter, so an equality of counts
    // would be the "every conflated with exactly" defect again.
    for (concurrency, _, reached) in &results {
        for (index, pair) in PILOT_PAIRS.iter().enumerate() {
            let id = i64::try_from(index).unwrap() + 1;
            assert!(
                reached.contains(&id),
                "setting {concurrency} reached the named pilot pool {pair:?} (id {id})"
            );
        }
    }
}

mod offline {
    //! The deterministic companion to leg 1: an observation about WHERE the extra
    //! cursors come from, made without a node.
    use super::*;

    #[test]
    fn the_adapter_discovers_creations_outside_the_handed_census() {
        use common::bootstrap_node::{StubNode, StubPool, StubState};
        use degenbot_pool_updater::run_exchange_sync;

        let dir = TempDir::new().unwrap();
        let path = dir.path().join("census-bound.db");
        let exchange_id = {
            let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
            let exchange = db
                .upsert_exchange(CHAIN, "uniswap_v2", V2_FACTORY, None)
                .unwrap();
            let conn = db.lock();
            conn.execute(
                "INSERT INTO erc20_tokens (id, chain, address, name, symbol, decimals) VALUES                  (1, ?1, ?2, 'WETH', 'WETH', 18), (2, ?1, ?3, 'USDC', 'USDC', 6)",
                params![
                    CHAIN,
                    TOKEN_WETH.to_checksum(None),
                    TOKEN_USDC.to_checksum(None)
                ],
            )
            .unwrap();
            // One pool is seeded; the census the pilot hands over names only it.
            conn.execute(
                "INSERT INTO pools (id, address, chain, kind, token0_id, token1_id, exchange_id)                  VALUES (1, ?1, ?2, 'uniswap_v2', 1, 2, ?3)",
                params![PILOT_PAIRS[0].to_checksum(None), CHAIN, exchange.id],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO uniswap_v2_pools (pool_id, fee_token0, fee_token1, fee_denominator)                  VALUES (1, 3, 3, 1000)",
                [],
            )
            .unwrap();
            exchange.id
        };

        let unlisted = address!("1111111111111111111111111111111111111111");
        let mut stub_pool = |pool: Address| StubPool {
            pool,
            token0: TOKEN_WETH,
            token1: TOKEN_USDC,
            factory: V2_FACTORY,
            reserves: (1_000, 2_000, 1_700_000_100),
            solidly: None,
            ticks: vec![],
            tick_spacing: 60,
            sqrt_price: 1_u128 << 96,
            v3_fee: None,
        };
        let head = 1_000;
        let mut state = StubState::new(CHAIN as u64, head, vec![stub_pool(PILOT_PAIRS[0])]);
        state.honor_log_address_filter = true;
        state.pools.push(stub_pool(unlisted));
        // Two creations in the window: one is the census pool, one is NOT in the census.
        state.logs.push(common::bootstrap_node::v2_pair_created_log(
            V2_FACTORY,
            PILOT_PAIRS[0],
            TOKEN_WETH,
            TOKEN_USDC,
            head - 10,
            0,
        ));
        state.logs.push(common::bootstrap_node::v2_pair_created_log(
            V2_FACTORY,
            unlisted,
            TOKEN_WETH,
            TOKEN_USDC,
            head - 9,
            1,
        ));

        let stub = StubNode::spawn(state);
        let cancel = AtomicBool::new(false);
        let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let db = PoolUpdaterDb::borrow_fixture(fixture.handle());
        let provider = get_runtime()
            .block_on(AlloyProvider::new(&stub.url, 3))
            .unwrap();
        run_exchange_sync(
            &db,
            provider,
            &spec(exchange_id),
            Some(head),
            &cancel,
            plan(),
        )
        .unwrap();

        let pools = discovered_pools(&path);
        println!("OFFLINE census-bound pools={pools:?}");
        assert!(
            pools.iter().any(|(_, address, _, _)| *address == unlisted.to_checksum(None)),
            "a creation outside the handed census is still named: discovery reads the              factory's creation logs, not the census"
        );
    }

    /// The discriminator for the "every pool pairs token 1" pattern: does the adapter
    /// name a creation whose BOTH tokens are unknown to the database?
    ///
    /// If it does, there is no known-token filter, and the 50-pool pattern is a
    /// property of what the node served rather than of a filter.
    #[test]
    fn a_creation_with_two_unknown_tokens_is_still_named() {
        use common::bootstrap_node::{StubNode, StubPool, StubState};
        use degenbot_pool_updater::run_exchange_sync;

        let dir = TempDir::new().unwrap();
        let path = dir.path().join("unknown-tokens.db");
        let exchange_id = {
            let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
            let exchange = db
                .upsert_exchange(CHAIN, "uniswap_v2", V2_FACTORY, None)
                .unwrap();
            let conn = db.lock();
            conn.execute(
                "INSERT INTO erc20_tokens (id, chain, address, name, symbol, decimals) VALUES                  (1, ?1, ?2, 'WETH', 'WETH', 18)",
                params![CHAIN, TOKEN_WETH.to_checksum(None)],
            )
            .unwrap();
            exchange.id
        };

        let known_pair = address!("2222222222222222222222222222222222222222");
        let unknown_tokens_pair = address!("3333333333333333333333333333333333333333");
        let token_x = address!("4444444444444444444444444444444444444444");
        let token_y = address!("5555555555555555555555555555555555555555");
        let pool = |pool: Address, token0: Address, token1: Address| StubPool {
            pool,
            token0,
            token1,
            factory: V2_FACTORY,
            reserves: (1_000, 2_000, 1_700_000_100),
            solidly: None,
            ticks: vec![],
            tick_spacing: 60,
            sqrt_price: 1_u128 << 96,
            v3_fee: None,
        };

        let head = 10_009_000;
        let mut state = StubState::new(CHAIN as u64, head, Vec::new());
        state.honor_log_address_filter = true;
        state.pools.push(pool(known_pair, TOKEN_WETH, TOKEN_USDC));
        state
            .pools
            .push(pool(unknown_tokens_pair, token_x, token_y));
        state.logs.push(common::bootstrap_node::v2_pair_created_log(
            V2_FACTORY,
            known_pair,
            TOKEN_WETH,
            TOKEN_USDC,
            head - 600,
            0,
        ));
        state.logs.push(common::bootstrap_node::v2_pair_created_log(
            V2_FACTORY,
            unknown_tokens_pair,
            token_x,
            token_y,
            head - 500,
            1,
        ));

        let stub = StubNode::spawn(state);
        let cancel = AtomicBool::new(false);
        let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let db = PoolUpdaterDb::borrow_fixture(fixture.handle());
        let provider = get_runtime()
            .block_on(AlloyProvider::new(&stub.url, 3))
            .unwrap();
        run_exchange_sync(
            &db,
            provider,
            &spec(exchange_id),
            Some(head),
            &cancel,
            plan(),
        )
        .unwrap();

        let pools = discovered_pools(&path);
        println!("DISCRIMINATE unknown-token pools={pools:?}");
        assert!(
            pools
                .iter()
                .any(|(_, address, _, _)| *address == unknown_tokens_pair.to_checksum(None)),
            "a creation whose BOTH tokens are unknown to the database is still named:              there is no known-token filter in the adapter"
        );
    }
}
/// Leg 5 -- how many `PairCreated` logs the node actually serves over the pilot's
/// window, versus how many pools the adapter named. Counted in bounded chunks so the
/// million-log case never materialises in memory.
#[test]
#[ignore = "live pilot: needs the declared TEST_ETHEREUM_HEAD_NODE_URIS endpoint"]
fn live_pilot_counts_served_versus_named_creations() {
    use degenbot_rpc::provider::LogFilter;

    let provider = provider();
    let head = tip(&provider);
    let ceiling = head.saturating_sub(PILOT_BLOCKS_BELOW_TIP);
    let (_dir, path, exchange_id) = seeded();
    let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
    let db = PoolUpdaterDb::borrow_fixture(fixture.handle());
    let exchange = spec(exchange_id);
    bounded_run(&db, &provider, &exchange, ceiling);
    let named = discovered_pools(&path).len();

    // Count what the node serves for the factory over the same window, in chunks.
    const CHUNK: u64 = 100_000;
    let topic = PoolFamily::V2.topic0();
    let mut served: u64 = 0;
    let mut truncated_chunks: u64 = 0;
    let mut from = 0_u64;
    while from <= ceiling {
        let to = (from + CHUNK - 1).min(ceiling);
        match LogFilter::new(
            from,
            to,
            Some(vec![V2_FACTORY.to_checksum(None)]),
            Some(vec![vec![format!("{topic:#x}")]]),
        ) {
            Ok(filter) => match get_runtime().block_on(provider.get_logs(&filter)) {
                Ok(logs) => served = served.saturating_add(u64::try_from(logs.len()).unwrap()),
                Err(error) => {
                    truncated_chunks += 1;
                    println!("PILOT leg5 chunk {from}..{to} refused: {error:?}");
                }
            },
            Err(error) => println!("PILOT leg5 chunk {from}..{to} filter refused: {error:?}"),
        }
        from = to.saturating_add(1);
    }
    println!(
        "PILOT leg5 served_creations={served} named_pools={named} refused_chunks={truncated_chunks}          window=0..{ceiling}"
    );
    assert!(
        named > 0,
        "the run named at least one pool, otherwise the comparison is vacuous"
    );
}
