//! The V4 chain-READ half against a stub node (ADR-119 D2/D7/D9): one
//! explicit pin per batch, every subcall provably stated at that pin, canonical
//! hash evidence verified before anything commits, a bounded pin-age budget,
//! and a pruning retry scoped to the in-flight batch.
//!
//! Every arm drives the PRODUCTION adapter over a real JSON-RPC stub, so the
//! snapshot pays its own head read, its own pinned `eth_call` waves through the
//! repository's V4 reader, its own hash verification, and the coordinator's
//! atomic commit against a real `SQLite` file.
#![expect(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use alloy::primitives::{keccak256, Address, B256, U128, U256};
use common::bootstrap_node::{block_hash, StubNode, StubState, StubV4Pool};
use degenbot_core::runtime::get_runtime;
use degenbot_db::fixture::FixtureDb;
use degenbot_db::sync::{BlockCoordinate, PoolSubject};
use degenbot_db::{ApplyLiquidityAtTick, BlockLog, LiquidityWriteSet, PoolUpdaterDb};
use degenbot_pool_updater::{
    apply_v4_delta, AdapterError, CoordinatorError, DbPoolSyncStore, PinnedLane, PoolSyncAdapter,
    PoolSyncCoordinator, PoolSyncEvent, PoolSyncStore, ReadPlanRefusal, ScanReceipt, StepOutcome,
    V4ChainAdapter, V4EventHalf, V4ReadIdentity, V4SnapshotReadPlan, DEFAULT_PIN_AGE_BUDGET_BLOCKS,
};
use degenbot_pools::{v4_pool_id, V4PoolKey};
use degenbot_rpc::abi::ContractRead;
use degenbot_rpc::provider::AlloyProvider;
use hashbrown::HashMap;
use rusqlite::{params, Connection};
use tempfile::TempDir;

const CHAIN: i64 = 1;
const MANAGER: Address = Address::repeat_byte(0xcc);
const MANAGED_ONE: PoolSubject = PoolSubject::ManagedPool { id: 1 };
const MANAGED_TWO: PoolSubject = PoolSubject::ManagedPool { id: 2 };

fn key(currency1: u8) -> V4PoolKey {
    V4PoolKey {
        currency0: Address::repeat_byte(0x01),
        currency1: Address::repeat_byte(currency1),
        fee: 3_000,
        tick_spacing: 60,
        hooks: Address::ZERO,
    }
}

/// The coordinate the stub states at `block`: its own `block_hash` function, so
/// a pin this suite hands the adapter is canonical by construction.
fn pin(block: u64) -> BlockCoordinate {
    BlockCoordinate::new(block, block_hash(block).parse().unwrap())
}

fn stub_pool(key_value: V4PoolKey, ticks: Vec<(i32, u128, i128)>) -> StubV4Pool {
    let mut pool = StubV4Pool::new(MANAGER, key_value);
    pool.ticks = ticks;
    pool.sqrt_price_x96 = U256::from(1_u8) << 96;
    pool.liquidity = 1_000_000;
    pool
}

/// A temp DB with one `uniswap_v4` exchange, one `PoolManager`, and a managed
/// pool row (plus its `uniswap_v4_pools` row) per supplied key.
fn seeded(keys: &[(i64, V4PoolKey)]) -> (TempDir, PathBuf, i64) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("v4-pinned-read.db");
    let exchange_id = {
        let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let exchange = db
            .upsert_exchange(CHAIN, "uniswap_v4", Address::repeat_byte(0xf1), None)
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
        for (id, key_value) in keys {
            conn.execute(
                "INSERT INTO managed_pools (id, kind, manager_id) VALUES (?1, 'uniswap_v4', 1)",
                params![id],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO uniswap_v4_pools (managed_pool_id, pool_hash, hooks, \
                 currency0_id, currency1_id, fee_currency0, fee_currency1, \
                 fee_denominator, tick_spacing) \
                 VALUES (?1, ?2, ?3, 1, 2, 0, 0, 1_000_000, ?4)",
                params![
                    id,
                    v4_pool_id(key_value).to_string(),
                    key_value.hooks.to_checksum(None),
                    key_value.tick_spacing
                ],
            )
            .unwrap();
        }
        exchange.id
    };
    (dir, path, exchange_id)
}

fn provider(stub: &StubNode) -> AlloyProvider {
    get_runtime()
        .block_on(AlloyProvider::new(&stub.url, 3))
        .unwrap()
}

fn identities(keys: &[(i64, V4PoolKey)]) -> Vec<V4ReadIdentity> {
    keys.iter()
        .map(|(id, key_value)| {
            V4ReadIdentity::new(*id, MANAGER, key_value.clone(), v4_pool_id(key_value))
        })
        .collect()
}

/// The V4 event half a snapshot suite needs: the scan reports the events it is
/// handed and the apply writes one decoded delta through the coordinator's
/// transaction connection.
#[derive(Default)]
struct ScriptedEvents {
    events: Vec<PoolSyncEvent<ScriptedDelta>>,
    applied: Vec<(i64, u64, u64)>,
    scanned_from: Option<u64>,
    identity_lookups: Arc<AtomicUsize>,
    fallback_identities: HashMap<i64, V4ReadIdentity>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ScriptedDelta {
    pool_id: i64,
    tick: i32,
    block: u64,
    log_index: u64,
}

impl degenbot_pool_updater::ScanSpoolCodec for ScriptedDelta {
    fn encode(&self) -> Vec<u8> {
        let mut out = degenbot_pool_updater::SpoolEncoder::new();
        out.i64(self.pool_id);
        out.i32(self.tick);
        out.u64(self.block);
        out.u64(self.log_index);
        out.finish()
    }

    fn decode(bytes: &[u8]) -> Result<Self, String> {
        let mut input = degenbot_pool_updater::SpoolDecoder::new(bytes);
        let decoded = Self {
            pool_id: input.i64()?,
            tick: input.i32()?,
            block: input.u64()?,
            log_index: input.u64()?,
        };
        input.finish()?;
        Ok(decoded)
    }
}

impl V4EventHalf for ScriptedEvents {
    type Event = ScriptedDelta;

    fn scanned_from(&self) -> Option<u64> {
        self.scanned_from
    }

    fn identity_for(&self, managed_pool_id: i64) -> Option<V4ReadIdentity> {
        self.identity_lookups.fetch_add(1, Ordering::Relaxed);
        self.fallback_identities.get(&managed_pool_id).cloned()
    }

    fn scan_events(
        &mut self,
        after_block: u64,
        through: BlockCoordinate,
    ) -> Result<ScanReceipt<ScriptedDelta>, AdapterError> {
        let events = self
            .events
            .iter()
            .filter(|event| {
                event.block_number() > after_block && event.block_number() <= through.block_number()
            })
            .cloned()
            .collect();
        self.scanned_from = Some(
            self.scanned_from
                .map_or(after_block, |lowest| lowest.min(after_block)),
        );
        Ok(ScanReceipt::new(events, Some(after_block)))
    }

    fn apply_event(
        &mut self,
        event: &PoolSyncEvent<ScriptedDelta>,
        family: Option<&Connection>,
    ) -> Result<(), AdapterError> {
        let payload = event.payload();
        self.applied
            .push((payload.pool_id, payload.block, payload.log_index));
        let mut ticks: HashMap<i32, ApplyLiquidityAtTick> = HashMap::new();
        ticks.insert(
            payload.tick,
            ApplyLiquidityAtTick {
                liquidity_net: 100i128,
                liquidity_gross: U128::from(100u64),
                block: payload.block,
            },
        );
        let delta = LiquidityWriteSet {
            pool_id: payload.pool_id,
            tick_spacing: 60,
            tick_data: ticks,
            drained_ticks: Vec::new(),
            drained_pool: false,
            last_event: Some(BlockLog {
                block: payload.block,
                log_index: payload.log_index,
            }),
        };
        apply_v4_delta(&delta, family)
    }
}

fn plan(batch_size: usize, budget: u64) -> V4SnapshotReadPlan {
    V4SnapshotReadPlan::new(batch_size, 1, budget, 8).unwrap()
}

fn adapter(
    stub: &StubNode,
    keys: &[(i64, V4PoolKey)],
    plan_value: V4SnapshotReadPlan,
    events: ScriptedEvents,
) -> V4ChainAdapter<ScriptedEvents> {
    V4ChainAdapter::new(
        provider(stub),
        CHAIN as u64,
        plan_value,
        identities(keys),
        events,
    )
    .unwrap()
}

fn tick_rows(path: &Path, managed_pool_id: i64) -> Vec<i64> {
    let conn = Connection::open(path).unwrap();
    let mut statement = conn
        .prepare(
            "SELECT tick FROM managed_pool_liquidity_positions \
             WHERE managed_pool_id = ?1 ORDER BY tick",
        )
        .unwrap();
    statement
        .query_map(params![managed_pool_id], |row| row.get::<_, i64>(0))
        .unwrap()
        .map(|row| row.unwrap())
        .collect()
}

/// `(state, snapshot_block, synced_through_block)` for one managed pool.
fn cursor(path: &Path, managed_pool_id: i64) -> (String, Option<i64>, Option<i64>) {
    let conn = Connection::open(path).unwrap();
    conn.query_row(
        "SELECT state, snapshot_block, synced_through_block FROM pool_sync_cursors \
         WHERE subject_kind = 'managed_pool' AND subject_id = ?1",
        params![managed_pool_id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )
    .unwrap()
}

/// The `(block, log_index)` marker the family rows are stamped with.
fn marker(path: &Path, managed_pool_id: i64) -> Option<(i64, i64)> {
    let conn = Connection::open(path).unwrap();
    conn.query_row(
        "SELECT liquidity_update_block, liquidity_update_log_index FROM uniswap_v4_pools \
         WHERE managed_pool_id = ?1",
        params![managed_pool_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .ok()
}

fn receipt_count(path: &Path) -> i64 {
    let conn = Connection::open(path).unwrap();
    conn.query_row("SELECT COUNT(*) FROM pool_sync_event_receipts", [], |row| {
        row.get(0)
    })
    .unwrap()
}

/// `extsload(bytes32[])` calldata, as the production reader issues it. The
/// crate's own encoder is not public, so a lane test builds the envelope the
/// stub decodes (offset, length, then one word per slot).
fn extsload_calldata(slots: &[B256]) -> Vec<u8> {
    let selector = keccak256(b"extsload(bytes32[])");
    let mut out = selector[..4].to_vec();
    out.extend_from_slice(&U256::from(32_u8).to_be_bytes::<32>());
    out.extend_from_slice(&U256::from(slots.len()).to_be_bytes::<32>());
    for slot in slots {
        out.extend_from_slice(slot.as_slice());
    }
    out
}

// ── the plan: configurable width/cadence inside a bounded pin age ──────────

/// A schedule whose gap between pins outlives the pin itself cannot be
/// honoured, so it is refused at construction rather than discovered later.
#[test]
fn a_cadence_longer_than_the_pin_age_budget_is_refused() {
    assert_eq!(
        V4SnapshotReadPlan::new(4, 200, 100, 8).unwrap_err(),
        ReadPlanRefusal::CadenceExceedsPinAgeBudget {
            cadence: 200,
            budget: 100
        }
    );
    assert_eq!(
        V4SnapshotReadPlan::new(0, 1, 100, 8).unwrap_err(),
        ReadPlanRefusal::EmptyBatch
    );
    assert_eq!(
        V4SnapshotReadPlan::new(4, 0, 100, 8).unwrap_err(),
        ReadPlanRefusal::ZeroCadence
    );
    assert_eq!(
        V4SnapshotReadPlan::new(4, 1, 0, 8).unwrap_err(),
        ReadPlanRefusal::ZeroPinAgeBudget
    );
    assert_eq!(
        V4SnapshotReadPlan::new(4, 1, 100, 0).unwrap_err(),
        ReadPlanRefusal::ZeroInFlight
    );
    let bounded = V4SnapshotReadPlan::bounded(4, 8).unwrap();
    assert_eq!(
        bounded.pin_age_budget_blocks(),
        DEFAULT_PIN_AGE_BUDGET_BLOCKS
    );
    assert_eq!(bounded.cadence_blocks(), 1);
    assert_eq!(bounded.max_in_flight().get(), 8);
    assert!(bounded.pin_within_budget(pin(90), pin(90)));
    assert!(bounded.pin_within_budget(pin(0), pin(DEFAULT_PIN_AGE_BUDGET_BLOCKS)));
    assert!(!bounded.pin_within_budget(pin(0), pin(DEFAULT_PIN_AGE_BUDGET_BLOCKS + 1)));
}

// ── the pin: every subcall states it, and nothing else is served ───────────

/// The acceptance half "every subcall in a batch provably used the same pin":
/// a committed batch states its pin in the storage reads the stub answered, its
/// cursor, and its family marker, and it never asks the node for `latest`.
#[test]
fn every_snapshot_subcall_states_the_batch_pin() {
    let keys = [(1_i64, key(0x02))];
    let (_dir, path, exchange_id) = seeded(&keys);
    let mut state = StubState::new(CHAIN as u64, 88, Vec::new());
    state.v4_pools = vec![stub_pool(key(0x02), vec![(-120, 20, -20), (120, 20, 20)])];
    let stub = StubNode::spawn(state);

    {
        let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let updater_db = PoolUpdaterDb::borrow_fixture(fixture.handle());
        let store = DbPoolSyncStore::new(&updater_db, exchange_id);
        let mut coordinator = PoolSyncCoordinator::new(
            adapter(&stub, &keys, plan(4, 64), ScriptedEvents::default()),
            store,
            exchange_id,
            4,
            &[MANAGED_ONE],
        )
        .unwrap();

        let outcome = coordinator.step().unwrap();
        assert_eq!(
            outcome,
            StepOutcome::Snapshotted {
                pin: pin(90),
                subjects: vec![MANAGED_ONE]
            }
        );
    }

    let stub_state = stub.state();
    assert!(
        stub_state.v4_extsload_calls > 0,
        "the batch read V4 storage"
    );
    assert!(
        stub_state
            .v4_extsload_reads
            .iter()
            .all(|read| *read == (MANAGER, Some(90))),
        "every subcall stated the batch pin: {:?}",
        stub_state.v4_extsload_reads
    );
    assert!(
        stub_state.block_tags.iter().all(|tag| tag != "latest"),
        "no snapshot read named the latest tag: {:?}",
        stub_state.block_tags
    );
    drop(stub_state);

    assert_eq!(tick_rows(&path, 1), vec![-120, 120]);
    assert_eq!(
        cursor(&path, 1),
        (String::from("catching_up"), Some(90), Some(90))
    );
    assert_eq!(marker(&path, 1), Some((90, 0)));
}

/// Mixed-height refusal at the enforcement seam (ADR-119 D2/D10): a subcall
/// that states another height, or no height at all, is refused BEFORE the
/// transport is asked — so no batch can assemble state from two heights.
#[test]
fn a_subcall_on_another_height_or_the_latest_lane_is_refused() {
    let keys = [(1_i64, key(0x02))];
    let (_dir, _path, _exchange_id) = seeded(&keys);
    let mut state = StubState::new(CHAIN as u64, 88, Vec::new());
    state.v4_pools = vec![stub_pool(key(0x02), vec![(120, 20, 20)])];
    let stub = StubNode::spawn(state);
    let provider = provider(&stub);
    let state_slot = degenbot_pools::v4_pool_state_base_slot(v4_pool_id(&key(0x02)));
    let slot0 = degenbot_pools::v4_slot0_slot(state_slot);
    let calldata =
        alloy::primitives::Bytes::from(extsload_calldata(&[B256::from(slot0.to_be_bytes::<32>())]));
    let lane = PinnedLane::new(&provider, pin(90));

    let other_height = get_runtime().block_on(lane.call(MANAGER, calldata.clone(), Some(91)));
    let error = other_height.unwrap_err().to_string();
    assert!(
        error.contains("not the batch pin"),
        "another height is refused: {error}"
    );

    let latest_lane = get_runtime().block_on(lane.call(MANAGER, calldata.clone(), None));
    let error = latest_lane.unwrap_err().to_string();
    assert!(
        error.contains("blockless latest lane"),
        "the latest lane is refused: {error}"
    );

    let at_pin = get_runtime().block_on(lane.call(MANAGER, calldata, Some(90)));
    assert!(at_pin.is_ok(), "the batch pin is served: {at_pin:?}");
    assert_eq!(
        lane.stated_heights(),
        vec![Some(91), None, Some(90)],
        "the lane records every height it was asked for"
    );
    assert_eq!(
        stub.state().eth_calls,
        1,
        "only the pinned read reached the node"
    );
}

/// A pin whose hash is no longer the canonical hash at its height is refused
/// before any read is returned (D7), so the coordinator never sees a snapshot
/// taken at a block that the canonical branch has left.
#[test]
fn a_pin_whose_hash_is_no_longer_canonical_is_refused() {
    let keys = [(1_i64, key(0x02))];
    let (_dir, _path, _exchange_id) = seeded(&keys);
    let mut state = StubState::new(CHAIN as u64, 88, Vec::new());
    state.v4_pools = vec![stub_pool(key(0x02), vec![(120, 20, 20)])];
    let stub = StubNode::spawn(state);
    let mut adapter = adapter(&stub, &keys, plan(4, 64), ScriptedEvents::default());
    stub.state()
        .hash_overrides
        .push((90, B256::repeat_byte(0xEE)));

    let error = adapter
        .read_snapshot(pin(90), &[MANAGED_ONE])
        .expect_err("the moved pin hash is refused");
    let text = format!("{error}");
    assert!(
        text.contains("no longer canonical"),
        "the refusal names the moved hash: {text}"
    );
}

/// A pin outside the plan's budget is refused BEFORE a single subcall, and a
/// batch wider than the plan's width is refused outright: the batch size and
/// cadence are configured, and the age they may reach is bounded.
#[test]
fn a_pin_outside_the_budget_and_an_oversized_batch_are_refused() {
    let keys = [(1_i64, key(0x02)), (2_i64, key(0x03))];
    let (_dir, _path, _exchange_id) = seeded(&keys);
    let mut state = StubState::new(CHAIN as u64, 198, Vec::new());
    state.v4_pools = vec![
        stub_pool(key(0x02), vec![(120, 20, 20)]),
        stub_pool(key(0x03), vec![(60, 10, 10)]),
    ];
    let stub = StubNode::spawn(state);
    let mut adapter = adapter(&stub, &keys, plan(1, 16), ScriptedEvents::default());

    let error = adapter
        .read_snapshot(pin(100), &[MANAGED_ONE])
        .expect_err("a stale pin is refused");
    assert!(
        format!("{error}").contains("pin-age budget"),
        "the refusal names the budget: {error}"
    );
    assert_eq!(stub.state().eth_calls, 0, "no state read was issued");

    let error = adapter
        .read_snapshot(pin(200), &[MANAGED_ONE, MANAGED_TWO])
        .expect_err("a batch wider than the plan is refused");
    assert!(
        format!("{error}").contains("exceeds this adapter's plan"),
        "the refusal names the plan width: {error}"
    );
    assert_eq!(stub.state().eth_calls, 0, "still no state read");
}

// ── the commit: one transaction, both halves, or nothing ───────────────────

/// Atomic commit: one pinned batch of two pools lands both maps AND both
/// cursors in one commit, each cursor naming the pin its rows were read at.
#[test]
fn a_two_pool_batch_commits_both_maps_and_cursors_at_one_pin() {
    let keys = [(1_i64, key(0x02)), (2_i64, key(0x03))];
    let (_dir, path, exchange_id) = seeded(&keys);
    let mut state = StubState::new(CHAIN as u64, 88, Vec::new());
    state.v4_pools = vec![
        stub_pool(key(0x02), vec![(-120, 20, -20), (120, 20, 20)]),
        stub_pool(key(0x03), vec![(-60, 30, -30), (60, 30, 30)]),
    ];
    let stub = StubNode::spawn(state);

    {
        let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let updater_db = PoolUpdaterDb::borrow_fixture(fixture.handle());
        let store = DbPoolSyncStore::new(&updater_db, exchange_id);
        let mut coordinator = PoolSyncCoordinator::new(
            adapter(&stub, &keys, plan(4, 64), ScriptedEvents::default()),
            store,
            exchange_id,
            4,
            &[MANAGED_ONE, MANAGED_TWO],
        )
        .unwrap();
        let outcome = coordinator.step().unwrap();
        assert!(
            matches!(outcome, StepOutcome::Snapshotted { pin: committed, .. } if committed == pin(90))
        );
    }

    assert_eq!(tick_rows(&path, 1), vec![-120, 120]);
    assert_eq!(tick_rows(&path, 2), vec![-60, 60]);
    for id in [1_i64, 2] {
        assert_eq!(
            cursor(&path, id),
            (String::from("catching_up"), Some(90), Some(90)),
            "managed pool {id} commits its cursor with its map"
        );
        assert_eq!(marker(&path, id), Some((90, 0)));
    }
}

/// The reader's identity check is reused, not re-derived: an identity whose
/// claimed pool id is not the hash of its key refuses the whole batch before a
/// subcall, so no pool of it lands a row or a cursor coordinate.
#[test]
fn an_identity_that_disagrees_with_its_key_refuses_the_whole_batch() {
    let keys = [(1_i64, key(0x02)), (2_i64, key(0x03))];
    let (_dir, path, exchange_id) = seeded(&keys);
    let mut state = StubState::new(CHAIN as u64, 88, Vec::new());
    state.v4_pools = vec![
        stub_pool(key(0x02), vec![(-120, 20, -20), (120, 20, 20)]),
        stub_pool(key(0x03), vec![(-60, 30, -30), (60, 30, 30)]),
    ];
    let stub = StubNode::spawn(state);

    {
        let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let updater_db = PoolUpdaterDb::borrow_fixture(fixture.handle());
        let store = DbPoolSyncStore::new(&updater_db, exchange_id);
        let mut identities = identities(&keys);
        identities[1] = V4ReadIdentity::new(2, MANAGER, key(0x03), B256::repeat_byte(0x99));
        let adapter = V4ChainAdapter::new(
            provider(&stub),
            CHAIN as u64,
            plan(4, 64),
            identities,
            ScriptedEvents::default(),
        )
        .unwrap();
        let mut coordinator =
            PoolSyncCoordinator::new(adapter, store, exchange_id, 4, &[MANAGED_ONE, MANAGED_TWO])
                .unwrap();
        let error = coordinator
            .step()
            .expect_err("the identity refusal surfaces");
        assert!(matches!(error, CoordinatorError::Adapter(_)), "{error:?}");
    }

    assert!(tick_rows(&path, 1).is_empty(), "no map row for pool 1");
    assert!(tick_rows(&path, 2).is_empty(), "no map row for pool 2");
    for id in [1_i64, 2] {
        let (state, snapshot, _) = cursor(&path, id);
        assert_eq!(state, "resnapshot_required", "{state}");
        assert_eq!(snapshot, None, "no cursor coordinate is certified");
    }
    assert_eq!(stub.state().eth_calls, 0, "no state read was issued");
}

// ── pruning: retry the in-flight batch only, at a fresh head ───────────────

/// ADR-119 D9 and the acceptance "a V4 batch can be retried at a newer head
/// without changing or rescanning previously committed pools": a pruned pin
/// aborts only its own batch (nothing written, nothing invalidated), the
/// committed pool is byte-identical afterwards, and the retry at the fresh head
/// re-reads nothing but the aborted batch.
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one scenario: commit, prune, abort, inspect, retry, inspect again"
)]
fn a_pruned_pin_aborts_its_batch_and_retries_at_a_fresh_head() {
    let keys = [(1_i64, key(0x02)), (2_i64, key(0x03))];
    let (_dir, path, exchange_id) = seeded(&keys);
    let mut state = StubState::new(CHAIN as u64, 78, Vec::new());
    state.v4_pools = vec![
        stub_pool(key(0x02), vec![(-120, 20, -20), (120, 20, 20)]),
        stub_pool(key(0x03), vec![(-60, 30, -30), (60, 30, 30)]),
    ];
    let stub = StubNode::spawn(state);

    // Batch 1: pool 1 commits at pin 80.
    {
        let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let updater_db = PoolUpdaterDb::borrow_fixture(fixture.handle());
        let store = DbPoolSyncStore::new(&updater_db, exchange_id);
        let mut coordinator = PoolSyncCoordinator::new(
            adapter(&stub, &keys, plan(1, 64), ScriptedEvents::default()),
            store,
            exchange_id,
            1,
            &[MANAGED_ONE, MANAGED_TWO],
        )
        .unwrap();
        assert!(matches!(
            coordinator.step().unwrap(),
            StepOutcome::Snapshotted { pin: committed, .. } if committed == pin(80)
        ));
    }
    assert_eq!(tick_rows(&path, 1), vec![-120, 120]);
    assert_eq!(
        cursor(&path, 1),
        (String::from("catching_up"), Some(80), Some(80))
    );

    // The node advances and prunes everything at or below the new head, so
    // batch 2's pin is unreadable.
    {
        let mut state = stub.state();
        state.latest = 200;
        state.finalized = 198;
        state.pruned_state_below = Some(200);
        state.v4_extsload_reads.clear();
    }
    {
        let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let updater_db = PoolUpdaterDb::borrow_fixture(fixture.handle());
        let store = DbPoolSyncStore::new(&updater_db, exchange_id);
        let mut coordinator = PoolSyncCoordinator::new(
            adapter(&stub, &keys, plan(1, 64), ScriptedEvents::default()),
            store,
            exchange_id,
            1,
            &[MANAGED_ONE, MANAGED_TWO],
        )
        .unwrap();
        let outcome = coordinator.step().unwrap();
        assert!(
            matches!(
                outcome,
                StepOutcome::SnapshotAborted {
                    pin: aborted,
                    reason: degenbot_pool_updater::AbortReason::PrunedState,
                } if aborted == pin(200)
            ),
            "the pruned pin aborts its own batch: {outcome:?}"
        );
        assert!(
            !coordinator.trace().iter().any(|entry| matches!(
                entry,
                degenbot_pool_updater::CoordinatorTrace::SnapshotCommitted { .. }
            )),
            "nothing commits on a pruned pin"
        );
    }

    // The committed batch is untouched: same rows, same snapshot pin. The
    // catch-up it ran before the aborted batch advanced ONLY its coverage.
    assert_eq!(tick_rows(&path, 1), vec![-120, 120]);
    assert_eq!(
        cursor(&path, 1),
        (String::from("ready"), Some(80), Some(200))
    );
    assert!(
        tick_rows(&path, 2).is_empty(),
        "the aborted batch landed no row"
    );
    let (state, snapshot, _) = cursor(&path, 2);
    assert_eq!(state, "resnapshot_required");
    assert_eq!(snapshot, None);
    assert_eq!(receipt_count(&path), 0, "no receipt landed either");

    // The retry runs at a fresh head, past the pruning ceiling.
    {
        let mut state = stub.state();
        state.latest = 210;
        state.finalized = 208;
    }
    {
        let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let updater_db = PoolUpdaterDb::borrow_fixture(fixture.handle());
        let store = DbPoolSyncStore::new(&updater_db, exchange_id);
        let mut coordinator = PoolSyncCoordinator::new(
            adapter(&stub, &keys, plan(1, 64), ScriptedEvents::default()),
            store,
            exchange_id,
            1,
            &[MANAGED_ONE, MANAGED_TWO],
        )
        .unwrap();
        assert!(matches!(
            coordinator.step().unwrap(),
            StepOutcome::Snapshotted { pin: committed, .. } if committed == pin(210)
        ));
    }
    assert_eq!(
        tick_rows(&path, 2),
        vec![-60, 60],
        "the retry commits pool 2"
    );
    assert_eq!(
        cursor(&path, 2),
        (String::from("catching_up"), Some(210), Some(210))
    );
    assert_eq!(
        tick_rows(&path, 1),
        vec![-120, 120],
        "the committed batch is never rescanned"
    );
    assert_eq!(
        cursor(&path, 1),
        (String::from("ready"), Some(80), Some(210)),
        "the committed snapshot pin is never restated"
    );
    let reads = stub.state().v4_extsload_reads.clone();
    assert!(
        reads.iter().all(|read| *read == (MANAGER, Some(210))),
        "the retry reads only the retried batch: {reads:?}"
    );
}

// ── duplicate delivery ────────────────────────────────────────────────────

/// The same snapshot delivered twice into one commit lands ONE row set: the map
/// is replaced, never appended to, and its marker and cursor still name the one
/// pin it was read at.
#[test]
fn a_duplicate_snapshot_delivery_lands_one_row_set() {
    let keys = [(1_i64, key(0x02))];
    let (_dir, path, exchange_id) = seeded(&keys);
    let mut state = StubState::new(CHAIN as u64, 88, Vec::new());
    state.v4_pools = vec![stub_pool(key(0x02), vec![(-120, 20, -20), (120, 20, 20)])];
    let stub = StubNode::spawn(state);
    let mut adapter = adapter(&stub, &keys, plan(4, 64), ScriptedEvents::default());
    let reads = adapter.read_snapshot(pin(90), &[MANAGED_ONE]).unwrap();

    {
        let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let updater_db = PoolUpdaterDb::borrow_fixture(fixture.handle());
        let mut store = DbPoolSyncStore::new(&updater_db, exchange_id);
        store.register(&[MANAGED_ONE]).unwrap();
        store.begin_snapshot(&[MANAGED_ONE]).unwrap();
        let mut persist = |family: Option<&Connection>| -> Result<(), AdapterError> {
            adapter.persist_snapshot(pin(90), &reads, family)?;
            adapter.persist_snapshot(pin(90), &reads, family)
        };
        store
            .commit_snapshot_atomically(pin(90), &[MANAGED_ONE], &mut persist)
            .expect("the double delivery commits");
    }

    assert_eq!(
        tick_rows(&path, 1),
        vec![-120, 120],
        "a duplicate delivery appends no row"
    );
    assert_eq!(marker(&path, 1), Some((90, 0)));
    assert_eq!(
        cursor(&path, 1),
        (String::from("catching_up"), Some(90), Some(90))
    );
}

// ── cancellation before and after the commit ──────────────────────────────

/// A cancellation before the commit lands nothing and the batch returns to
/// pending (the store has no `Snapshotting -> Discovered` edge, so recovery
/// routes it through `ResnapshotRequired`); a cancellation after the commit
/// resumes from the committed cursor at the newer head without re-reading the
/// pool's snapshot.
#[test]
fn cancellation_before_the_commit_lands_nothing_and_after_it_resumes_at_a_newer_head() {
    let keys = [(1_i64, key(0x02))];
    let (_dir, path, exchange_id) = seeded(&keys);
    let mut state = StubState::new(CHAIN as u64, 88, Vec::new());
    state.v4_pools = vec![stub_pool(key(0x02), vec![(-120, 20, -20), (120, 20, 20)])];
    let stub = StubNode::spawn(state);

    // Cancelled mid-batch: the batch is in flight, no read has committed.
    {
        let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let updater_db = PoolUpdaterDb::borrow_fixture(fixture.handle());
        let mut coordinator = PoolSyncCoordinator::new(
            adapter(&stub, &keys, plan(4, 64), ScriptedEvents::default()),
            DbPoolSyncStore::new(&updater_db, exchange_id),
            exchange_id,
            4,
            &[MANAGED_ONE],
        )
        .unwrap();
        coordinator
            .store_mut()
            .begin_snapshot(&[MANAGED_ONE])
            .unwrap();
        // The coordinator is dropped here: the in-flight batch is abandoned.
    }
    assert!(tick_rows(&path, 1).is_empty(), "no map row survives");
    let (state_after_cancel, snapshot, _) = cursor(&path, 1);
    assert_eq!(state_after_cancel, "snapshotting");
    assert_eq!(snapshot, None);
    assert_eq!(
        stub.state().eth_calls,
        0,
        "the cancelled batch issued no state read"
    );

    // Restart: the stale in-flight batch returns to pending and the fresh pin
    // commits it.
    {
        let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let updater_db = PoolUpdaterDb::borrow_fixture(fixture.handle());
        let mut coordinator = PoolSyncCoordinator::new(
            adapter(&stub, &keys, plan(4, 64), ScriptedEvents::default()),
            DbPoolSyncStore::new(&updater_db, exchange_id),
            exchange_id,
            4,
            &[MANAGED_ONE],
        )
        .unwrap();
        assert_eq!(coordinator.recover_stale_snapshotting().unwrap(), 1);
        assert!(matches!(
            coordinator.step().unwrap(),
            StepOutcome::Snapshotted { pin: committed, .. } if committed == pin(90)
        ));
    }
    assert_eq!(tick_rows(&path, 1), vec![-120, 120]);
    assert_eq!(
        cursor(&path, 1),
        (String::from("catching_up"), Some(90), Some(90))
    );

    // Cancelled after the commit, before catch-up: the new head only advances
    // coverage; the committed snapshot is neither re-read nor restated.
    {
        let mut state = stub.state();
        state.latest = 100;
        state.finalized = 98;
        state.v4_extsload_reads.clear();
    }
    {
        let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let updater_db = PoolUpdaterDb::borrow_fixture(fixture.handle());
        let mut coordinator = PoolSyncCoordinator::new(
            adapter(&stub, &keys, plan(4, 64), ScriptedEvents::default()),
            DbPoolSyncStore::new(&updater_db, exchange_id),
            exchange_id,
            4,
            &[MANAGED_ONE],
        )
        .unwrap();
        let outcome = coordinator.step().unwrap();
        assert_eq!(outcome, StepOutcome::CaughtUpOnly { head: pin(100) });
    }
    assert_eq!(
        cursor(&path, 1),
        (String::from("ready"), Some(90), Some(100)),
        "coverage advances to the new head, the snapshot coordinate does not"
    );
    assert_eq!(tick_rows(&path, 1), vec![-120, 120]);
    assert!(
        stub.state().v4_extsload_reads.is_empty(),
        "the committed snapshot is not re-read at the newer head"
    );
}

/// The adapter delegates its scanned interval to the event half, and a half
/// reports the minimum lower bound across successful scans.
#[test]
fn a_custom_event_halves_scanned_interval_flows_through_the_adapter() {
    let keys = [(1_i64, key(0x02))];
    let state = StubState::new(CHAIN as u64, 88, Vec::new());
    let stub = StubNode::spawn(state);
    let mut adapter = adapter(&stub, &keys, plan(4, 64), ScriptedEvents::default());

    assert_eq!(
        adapter.scanned_from(),
        None,
        "a half that never scanned states no interval"
    );
    let receipt = adapter.scan_events(90, pin(100)).unwrap();
    assert_eq!(
        receipt.scanned_from(),
        Some(90),
        "the custom half's scanned lower bound flows through V4ChainAdapter"
    );
    assert_eq!(
        adapter.scanned_from(),
        Some(90),
        "the adapter's cumulative record matches its first scan"
    );
    let receipt = adapter.scan_events(70, pin(100)).unwrap();
    assert_eq!(receipt.scanned_from(), Some(70));
    assert_eq!(
        adapter.scanned_from(),
        Some(70),
        "the adapter reports the minimum successful scan lower bound"
    );
}

#[expect(clippy::doc_markdown)]
/// KTAQGL: a newly discovered pool's identity is resolved through the event
/// half once and then cached in V4ChainAdapter, so repeated snapshot batches
/// never re-query the database for the same managed-pool id.
#[test]
fn v4_chain_adapter_caches_a_resolved_new_pool_identity() {
    let keys = [(1_i64, key(0x02))];
    let mut state = StubState::new(CHAIN as u64, 88, Vec::new());
    state.v4_pools = vec![stub_pool(key(0x02), vec![(-120, 20, -20), (120, 20, 20)])];
    let stub = StubNode::spawn(state);
    let ids = identities(&keys);
    let mut events = ScriptedEvents::default();
    for identity in &ids {
        events
            .fallback_identities
            .insert(identity.managed_pool_id(), identity.clone());
    }
    let lookups = Arc::clone(&events.identity_lookups);
    let mut adapter = V4ChainAdapter::new(
        provider(&stub),
        CHAIN as u64,
        plan(4, 64),
        Vec::new(),
        events,
    )
    .unwrap();

    let first = adapter.read_snapshot(pin(90), &[MANAGED_ONE]).unwrap();
    assert_eq!(first.len(), 1);
    assert_eq!(
        lookups.load(Ordering::Relaxed),
        1,
        "the first batch resolves the new identity through the event half"
    );
    let second = adapter.read_snapshot(pin(90), &[MANAGED_ONE]).unwrap();
    assert_eq!(second.len(), 1);
    assert_eq!(
        lookups.load(Ordering::Relaxed),
        1,
        "the second batch uses the adapter's cached identity"
    );
}
