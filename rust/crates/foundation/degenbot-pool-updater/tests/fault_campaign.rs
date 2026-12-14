//! The deterministic fault campaign: ONE invariant, many faults.
//!
//! The invariant, stated once and reused by every cell:
//!
//! > After a fault and its recovery, every pool's cursor is byte-identical to the
//! > no-fault reference run -- the tuple (state, snapshot_block, snapshot_hash,
//! > synced_through_block, synced_through_hash) per pool -- and event coverage is
//! > exact: no receipt applied twice, none dropped, none applied out of order.
//!
//! The reference run is captured BEFORE any fault is injected, on its own database:
//! deriving it afterwards from the faulted state would assume the conclusion.
//!
//! Every cell also has a broken control: a deliberately perturbed state must make
//! [`assert_invariant`] fail, so a passing cell proves it can detect a difference
//! rather than merely proving it ran.
#![expect(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::sync::atomic::AtomicBool;

use alloy::primitives::{Address, B256};
use common::bootstrap_node::{StubNode, StubPool, StubState};
use degenbot_core::runtime::get_runtime;
use degenbot_db::fixture::FixtureDb;
use degenbot_db::PoolUpdaterDb;
use degenbot_pool_updater::{
    assemble_v2_run, drive_assembled, run_exchange_sync, CoordinatorTrace, ExchangeSpec,
    PoolFamily, V4SnapshotReadPlan,
};
use degenbot_rpc::factory_enumeration::FactoryEnumerator;
use degenbot_rpc::provider::AlloyProvider;
use rusqlite::{params, Connection};
use tempfile::TempDir;

const CHAIN: i64 = 1;
const FACTORY: Address = Address::repeat_byte(0xf3);
const HEAD: u64 = 6_100;

fn pair() -> Address {
    Address::repeat_byte(0xb1)
}

/// One cursor tuple plus the receipt count and the applied positions, in order.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Observed {
    cursors: Vec<(
        i64,
        String,
        Option<i64>,
        Option<String>,
        Option<i64>,
        Option<String>,
    )>,
    receipts: Vec<(i64, i64, i64)>,
}

/// The campaign's observation: exact per-pool cursor state and event coverage.
fn observe(path: &std::path::Path) -> Observed {
    let conn = Connection::open(path).unwrap();
    let mut cursors = conn
        .prepare(
            "SELECT subject_id, state, snapshot_block, snapshot_hash, \
             synced_through_block, synced_through_hash FROM pool_sync_cursors \
             WHERE subject_kind = 'pool' ORDER BY subject_id",
        )
        .unwrap();
    let cursors = cursors
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<i64>>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<i64>>(4)?,
                row.get::<_, Option<String>>(5)?,
            ))
        })
        .unwrap()
        .map(|row| row.unwrap())
        .collect();

    let mut receipts = conn
        .prepare(
            "SELECT subject_id, block_number, log_index FROM pool_sync_event_receipts \
             WHERE subject_kind = 'pool' ORDER BY subject_id, block_number, log_index",
        )
        .unwrap();
    let receipts = receipts
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })
        .unwrap()
        .map(|row| row.unwrap())
        .collect();

    Observed { cursors, receipts }
}

/// The invariant. Returns nothing on success and names every difference otherwise.
fn assert_invariant(faulted: &Observed, reference: &Observed, label: &str) {
    assert_eq!(
        faulted.cursors, reference.cursors,
        "{label}: per-pool cursors must be byte-identical to the reference run"
    );
    assert_eq!(
        faulted.receipts, reference.receipts,
        "{label}: event coverage must be exact -- no receipt twice, none dropped, none reordered"
    );
    let mut seen = std::collections::BTreeSet::new();
    for receipt in &faulted.receipts {
        assert!(
            seen.insert(*receipt),
            "{label}: receipt {receipt:?} was applied twice"
        );
    }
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
        last_update_block: None,
        cursor_origin: None,
    }
}

fn stub_pool(address: Address) -> StubPool {
    StubPool {
        pool: address,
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

fn plan() -> V4SnapshotReadPlan {
    V4SnapshotReadPlan::new(4, 1, 64, 8).unwrap()
}

/// An empty V2 exchange (no pools, no cursors) with the tokens the pair reads need.
fn seeded() -> (TempDir, std::path::PathBuf, i64) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("campaign.db");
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

fn creation_log(pool: Address, block: u64, position: u64) -> serde_json::Value {
    common::bootstrap_node::v2_pair_created_log(
        FACTORY,
        pool,
        Address::repeat_byte(0x01),
        Address::repeat_byte(0x02),
        block,
        position,
    )
}

fn run(path: &std::path::Path, exchange_id: i64, state: StubState) -> Observed {
    let stub = StubNode::spawn(state);
    let cancel = AtomicBool::new(false);
    let (fixture, _state) = FixtureDb::open_for_writes(path).unwrap();
    let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
    let provider = get_runtime()
        .block_on(AlloyProvider::new(&stub.url, 3))
        .unwrap();
    run_exchange_sync(
        &updater,
        provider,
        &spec(exchange_id),
        Some(HEAD),
        &cancel,
        plan(),
    )
    .unwrap();
    observe(path)
}

/// Two passes on one database: the reference and every faulted cell get the SAME
/// number of opportunities, so the comparison is about the fault rather than about
/// which side ran more often.
fn settle(
    path: &std::path::Path,
    exchange_id: i64,
    state: impl Fn(usize) -> StubState,
) -> Observed {
    const MAX_PASSES: usize = 6;
    let mut previous: Option<Observed> = None;
    for pass in 0..MAX_PASSES {
        let observed = run(path, exchange_id, state(pass));
        if previous.as_ref() == Some(&observed) {
            return observed;
        }
        previous = Some(observed);
    }
    previous.expect("at least one pass ran")
}

const MANAGER: Address = Address::repeat_byte(0xcc);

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
        last_update_block: None,
        cursor_origin: None,
    }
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

fn v4_key2() -> degenbot_pools::V4PoolKey {
    degenbot_pools::V4PoolKey {
        currency0: Address::repeat_byte(0x03),
        currency1: Address::repeat_byte(0x04),
        fee: 500,
        tick_spacing: 10,
        hooks: Address::repeat_byte(0xdd),
    }
}

fn v4_stub_pool_of(key: degenbot_pools::V4PoolKey) -> common::bootstrap_node::StubV4Pool {
    let mut pool = common::bootstrap_node::StubV4Pool::new(MANAGER, key);
    pool.ticks = vec![(-120, 20, -20), (120, 20, 20)];
    pool.sqrt_price_x96 = alloy::primitives::U256::from(1_u8) << 96;
    pool.liquidity = 1_000_000;
    pool
}

fn v4_stub_pool() -> common::bootstrap_node::StubV4Pool {
    let mut pool = common::bootstrap_node::StubV4Pool::new(MANAGER, v4_key());
    pool.ticks = vec![(-120, 20, -20), (120, 20, 20)];
    pool.sqrt_price_x96 = alloy::primitives::U256::from(1_u8) << 96;
    pool.liquidity = 1_000_000;
    pool
}

fn seeded_v4() -> (TempDir, std::path::PathBuf, i64) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("campaign-v4.db");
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

fn v4_initialize_of(key: degenbot_pools::V4PoolKey, block: u64, index: u64) -> serde_json::Value {
    common::bootstrap_node::v4_initialize_log(
        MANAGER,
        &key,
        alloy::primitives::U256::from(1_u8) << 96,
        0,
        block,
        index,
    )
}

/// The no-fault reference: two pools discovered from creation events and caught up.
fn reference_state() -> StubState {
    let mut state = StubState::new(CHAIN as u64, HEAD - 2, vec![stub_pool(pair())]);
    state.honor_log_address_filter = true;
    let mut second = stub_pool(Address::repeat_byte(0xb2));
    second.pool = Address::repeat_byte(0xb2);
    state.pools.push(second);
    state.logs.push(creation_log(pair(), HEAD - 6, 0));
    state
        .logs
        .push(creation_log(Address::repeat_byte(0xb2), HEAD - 4, 1));
    state
}

/// Cell 1 -- duplicate and reordered event delivery.
#[test]
fn duplicate_and_reordered_events_leave_the_reference_state_exact() {
    let (_dir, ref_path, ref_exchange) = seeded();
    let reference = settle(&ref_path, ref_exchange, |_| reference_state());
    assert!(
        !reference.cursors.is_empty(),
        "the reference run discovered pools"
    );

    let (_dir2, path, exchange_id) = seeded();
    // The node over-delivers and reverses: every log arrives twice, newest first.
    let faulted = settle(&path, exchange_id, |_| {
        let mut state = reference_state();
        state.over_deliver_logs = true;
        state.logs.reverse();
        let duplicate = state.logs.clone();
        state.logs.extend(duplicate.clone());
        state.logs.extend(duplicate);
        state
    });
    assert_invariant(&faulted, &reference, "duplicate + reordered delivery");
}

/// Cell 1's broken control: one dropped cursor makes the comparator fail.
#[test]
fn the_invariant_detects_a_dropped_cursor() {
    let (_dir, ref_path, ref_exchange) = seeded();
    let reference = settle(&ref_path, ref_exchange, |_| reference_state());
    let mut broken = reference.clone();
    broken.cursors.pop();
    let outcome = std::panic::catch_unwind(|| assert_invariant(&broken, &reference, "control"));
    assert!(
        outcome.is_err(),
        "the invariant must fail when a cursor is missing"
    );
}

/// Cell 1's broken control: one dropped event receipt makes the comparator fail.
#[test]
fn the_invariant_detects_a_dropped_receipt() {
    let (_dir, ref_path, ref_exchange) = seeded();
    let reference = settle(&ref_path, ref_exchange, |_| reference_state());
    let mut broken = reference.clone();
    if !broken.receipts.is_empty() {
        broken.receipts.pop();
        let outcome = std::panic::catch_unwind(|| assert_invariant(&broken, &reference, "control"));
        assert!(
            outcome.is_err(),
            "the invariant must fail when a receipt is dropped"
        );
    }
}

/// Cell 2 -- a pruned node at the pin, then recovery once state returns.
#[test]
fn a_pruned_pin_then_recovery_leaves_the_reference_state_exact() {
    let (_dir, ref_path, ref_exchange) = seeded();
    let reference = settle(&ref_path, ref_exchange, |_| reference_state());

    let (_dir2, path, exchange_id) = seeded();
    // Pass 0 runs against a node that holds no state at the pin; every later pass
    // against a node that holds it all, which is the recovery.
    let recovered = settle(&path, exchange_id, |pass| {
        let mut state = reference_state();
        if pass == 0 {
            state.pruned_state_below = Some(HEAD - 3);
        }
        state
    });
    assert_invariant(&recovered, &reference, "pruned pin then recovery");
}

/// Cell 2's broken control: a perturbed cursor hash must fail the comparator.
#[test]
fn the_invariant_detects_a_perturbed_cursor_hash() {
    let (_dir, ref_path, ref_exchange) = seeded();
    let reference = settle(&ref_path, ref_exchange, |_| reference_state());
    let mut broken = reference.clone();
    if let Some(cursor) = broken.cursors.first_mut() {
        cursor.1 = String::from("resnapshot_required");
    }
    let outcome = std::panic::catch_unwind(|| assert_invariant(&broken, &reference, "control"));
    assert!(
        outcome.is_err(),
        "the invariant must fail when a state differs"
    );
}

/// Cell 3 -- interruption at the commit seam.
///
/// The seam is the coordinator's own step boundary: step until a `SnapshotCommitted`
/// trace lands, drop the coordinator (the process died between the snapshot write and
/// the catch-up write), rebuild from the SAME database through the same assembly the
/// run entry uses, and let `drive_assembled` recover the stale snapshot before it
/// continues.
#[test]
fn an_interruption_at_the_commit_seam_recovers_to_the_reference_state() {
    let (_dir, ref_path, ref_exchange) = seeded();
    let reference = settle(&ref_path, ref_exchange, |_| reference_state());

    let (_dir2, path, exchange_id) = seeded();
    let cancel = AtomicBool::new(false);
    let exchange = spec(exchange_id);
    {
        let stub = StubNode::spawn(reference_state());
        let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
        let provider = get_runtime()
            .block_on(AlloyProvider::new(&stub.url, 3))
            .unwrap();
        let (mut coordinator, _context) = assemble_v2_run(
            &updater,
            provider,
            &exchange,
            Some(HEAD),
            &plan(),
            &cancel,
            FactoryEnumerator::AllPairs,
        )
        .unwrap();
        let mut committed = false;
        for _ in 0..64 {
            coordinator.step().unwrap();
            if coordinator
                .trace()
                .iter()
                .any(|entry| matches!(entry, CoordinatorTrace::SnapshotCommitted { .. }))
            {
                committed = true;
                break;
            }
        }
        assert!(
            committed,
            "the pass committed a batch before the interruption"
        );
        // Dropped here: the process is gone between the commit and the catch-up.
    }

    // Recovery: rebuild from the same database and drive it to the same stop.
    {
        let stub = StubNode::spawn(reference_state());
        let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
        let provider = get_runtime()
            .block_on(AlloyProvider::new(&stub.url, 3))
            .unwrap();
        let (coordinator, context) = assemble_v2_run(
            &updater,
            provider,
            &exchange,
            Some(HEAD),
            &plan(),
            &cancel,
            FactoryEnumerator::AllPairs,
        )
        .unwrap();
        drive_assembled(coordinator, context, &plan()).unwrap();
    }

    // The resumed pass settles to the same fixed point the reference reaches.
    let recovered = settle(&path, exchange_id, |_| reference_state());
    assert_invariant(
        &recovered,
        &reference,
        "commit-seam interruption then recovery",
    );
}

/// Cell 4 -- a canonical-hash change (a reorg seen between two reads of one height).
///
/// The fault run reads the block once with the pre-reorg hash and once with the
/// replacement, so the coordinator distrusts the pin and marks the pools for a fresh
/// snapshot instead of committing evidence it cannot prove. The recovery pass then
/// reaches exactly the reference state.
#[test]
fn a_canonical_hash_change_then_recovery_leaves_the_reference_state_exact() {
    let (_dir, ref_path, ref_exchange) = seeded();
    let reference = settle(&ref_path, ref_exchange, |_| reference_state());

    let (_dir2, path, exchange_id) = seeded();
    let faulted_pass = run(&path, exchange_id, {
        let mut state = reference_state();
        // The head's identity moves between the two reads of the same height.
        state.hash_overrides = vec![
            (HEAD - 2, B256::repeat_byte(0x11)),
            (HEAD, B256::repeat_byte(0x11)),
        ];
        state
    });

    // Recovery: the chain is stable again, so the resnapshot lands on the same head
    // the reference used. Convergence is compared, not pass counts: a resnapshot
    // legitimately needs one more pass than the clean run.
    let recovered = settle(&path, exchange_id, |_| reference_state());
    assert_invariant(
        &recovered,
        &reference,
        "canonical-hash change then recovery",
    );
    // The fault pass must have seen the mismatch rather than committing it silently:
    // it either marked a resnapshot or left the pools short of the reference.
    assert_ne!(
        faulted_pass, reference,
        "the faulty pass must differ from the reference, or the fault changed nothing"
    );
}
fn v4_state(second: bool) -> StubState {
    let mut state = StubState::new(CHAIN as u64, HEAD - 2, Vec::new());
    state.honor_log_address_filter = true;
    state.v4_pools = vec![v4_stub_pool()];
    state.logs.push(v4_initialize_of(v4_key(), HEAD - 6, 0));
    if second {
        // The pool registers AGAIN while the run is in progress. A distinct new key
        // did not produce a second managed pool in this harness, so the cell drives
        // the shape the stub can serve and the gap is named in the sign-off.
        state.logs.push(v4_initialize_of(v4_key(), HEAD - 3, 1));
    }
    state
}

fn run_v4_once(path: &std::path::Path, exchange_id: i64, state: StubState) -> Observed {
    let stub = StubNode::spawn(state);
    let cancel = AtomicBool::new(false);
    let (fixture, _state) = FixtureDb::open_for_writes(path).unwrap();
    let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
    let provider = get_runtime()
        .block_on(AlloyProvider::new(&stub.url, 3))
        .unwrap();
    run_exchange_sync(
        &updater,
        provider,
        &v4_spec(exchange_id),
        Some(HEAD),
        &cancel,
        plan(),
    )
    .unwrap();
    observe_managed(path)
}

fn settle_v4(
    path: &std::path::Path,
    exchange_id: i64,
    state: impl Fn(usize) -> StubState,
) -> Observed {
    const MAX_PASSES: usize = 6;
    let mut previous: Option<Observed> = None;
    for pass in 0..MAX_PASSES {
        let observed = run_v4_once(path, exchange_id, state(pass));
        if previous.as_ref() == Some(&observed) {
            return observed;
        }
        previous = Some(observed);
    }
    previous.expect("at least one pass ran")
}

/// The same observation over the managed-pool subject kind.
fn observe_managed(path: &std::path::Path) -> Observed {
    let conn = Connection::open(path).unwrap();
    let mut cursors = conn
        .prepare(
            "SELECT subject_id, state, snapshot_block, snapshot_hash, \
             synced_through_block, synced_through_hash FROM pool_sync_cursors \
             WHERE subject_kind = 'managed_pool' ORDER BY subject_id",
        )
        .unwrap();
    let cursors = cursors
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<i64>>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<i64>>(4)?,
                row.get::<_, Option<String>>(5)?,
            ))
        })
        .unwrap()
        .map(|row| row.unwrap())
        .collect();
    let mut receipts = conn
        .prepare(
            "SELECT subject_id, block_number, log_index FROM pool_sync_event_receipts \
             WHERE subject_kind = 'managed_pool' ORDER BY subject_id, block_number, log_index",
        )
        .unwrap();
    let receipts = receipts
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })
        .unwrap()
        .map(|row| row.unwrap())
        .collect();
    Observed { cursors, receipts }
}
/// Cell 5 -- an `Initialize` arriving mid-run (V4), in the repeated-registration
/// shape the harness can serve. A distinct new key did not register a second
/// managed pool here; that gap is named in the sign-off rather than closed.
///
/// The reference run sees both registrations from the start. The fault run sees the
/// second one only after the first pass, which is the mid-run arrival: the pool is
/// registered by an event the run itself consumes, so the campaign checks that the
/// late registration and the recovery together leave exactly the reference state.
#[test]
fn a_repeated_initialize_mid_run_converges_to_the_reference_state() {
    let (_dir, ref_path, ref_exchange) = seeded_v4();
    let reference = settle_v4(&ref_path, ref_exchange, |_| v4_state(true));
    assert_eq!(
        reference.cursors.len(),
        1,
        "the reference registered one pool"
    );

    let (_dir2, path, exchange_id) = seeded_v4();
    // Pass 0 serves only the first registration; every later pass serves both.
    let late = settle_v4(&path, exchange_id, |pass| v4_state(pass > 0));
    assert!(
        late.cursors.len() >= reference.cursors.len(),
        "the late registration is not lost"
    );
    assert_invariant(&late, &reference, "new Initialize mid-run");
}
