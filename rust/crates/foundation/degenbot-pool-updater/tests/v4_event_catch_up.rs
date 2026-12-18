//! The V4 event half's acceptance suite (ADR-119 D4/D5/D6/D7/D9): the shared
//! catch-up scan, the fold through the tick-map kernel, the creation carve-out,
//! and the derived readiness report — driven end to end over a stub node, the
//! production cursor store, and the production read half.
//!
//! Every arm builds its coordinator from the durable rows on each pass, so a
//! restart is the normal shape rather than a special case: state that only
//! existed in a dropped coordinator cannot make a test pass.
#![expect(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use alloy::primitives::{Address, B256, U256};
use common::bootstrap_node::{
    block_hash, mark_removed, v4_initialize_log, v4_log, v4_modify_liquidity_log, v4_swap_log,
    StubNode, StubState, StubV4Pool,
};
use degenbot_core::runtime::get_runtime;
use degenbot_db::fixture::FixtureDb;
use degenbot_db::sql_ledger::LedgerDb;
use degenbot_db::sync::{
    pool_sync_family, BlockCoordinate, EventPosition, PoolSubject, ReceiptVerdict,
};
use degenbot_db::{ApplyLiquidityAtTick, BlockLog, LiquidityWriteSet, PoolUpdaterDb};
use degenbot_pool_updater::coordinator::FoldOutcome;
use degenbot_pool_updater::{
    AdapterError, CoordinatorError, CoordinatorTrace, DbPoolSyncStore, PoolSyncCoordinator,
    PoolSyncEvent, PoolSyncStore, ResnapshotReason, ScanSpool, SpoolSubjectKey, StepOutcome,
    SyncReportView, V4ChainAdapter, V4EventHalf, V4EventPayload, V4PoolEvents, V4ReadIdentity,
    V4SnapshotReadPlan,
};
use degenbot_pools::{v4_pool_id, V4PoolKey};
use degenbot_rpc::provider::AlloyProvider;
use rusqlite::{params, Connection};
use tempfile::TempDir;

const CHAIN: i64 = 1;
const MANAGER: Address = Address::repeat_byte(0xcc);
const FEE_DENOMINATOR: i64 = 1_000_000;
const MAX_BLOCKS_PER_REQUEST: u64 = 10_000;

fn key(currency1: u8) -> V4PoolKey {
    V4PoolKey {
        currency0: Address::repeat_byte(0x01),
        currency1: Address::repeat_byte(currency1),
        fee: 3_000,
        tick_spacing: 60,
        hooks: Address::ZERO,
    }
}

fn subject(id: i64) -> PoolSubject {
    PoolSubject::ManagedPool { id }
}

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

/// A temp DB holding one `uniswap_v4` exchange, one `PoolManager`, and one
/// managed pool row (plus its faithful token + detail rows) per supplied key.
fn seeded(keys: &[(i64, V4PoolKey)]) -> (TempDir, PathBuf, i64) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("v4-event-catch-up.db");
    let exchange_id = {
        let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let exchange = db
            .upsert_exchange(CHAIN, "uniswap_v4", MANAGER, None)
            .unwrap();
        let conn = db.lock();
        conn.execute(
            "INSERT INTO pool_managers (id, address, chain, kind, exchange_id) \
             VALUES (1, ?1, ?2, 'uniswap_v4', ?3)",
            params![MANAGER.to_checksum(None), CHAIN, exchange.id],
        )
        .unwrap();
        for (id, key_value) in keys {
            let currency0 = token_id(&conn, key_value.currency0);
            let currency1 = token_id(&conn, key_value.currency1);
            conn.execute(
                "INSERT INTO managed_pools (id, kind, manager_id) VALUES (?1, 'uniswap_v4', 1)",
                params![id],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO uniswap_v4_pools (managed_pool_id, pool_hash, hooks, \
                 currency0_id, currency1_id, fee_currency0, fee_currency1, \
                 fee_denominator, tick_spacing) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6, ?7, ?8)",
                params![
                    id,
                    v4_pool_id(key_value).to_string(),
                    key_value.hooks.to_checksum(None),
                    currency0,
                    currency1,
                    key_value.fee,
                    FEE_DENOMINATOR,
                    key_value.tick_spacing
                ],
            )
            .unwrap();
        }
        exchange.id
    };
    (dir, path, exchange_id)
}

fn token_id(conn: &Connection, address: Address) -> i64 {
    let checksum = address.to_checksum(None);
    if let Ok(id) = conn.query_row(
        "SELECT id FROM erc20_tokens WHERE chain = ?1 AND address = ?2",
        params![CHAIN, checksum],
        |row| row.get::<_, i64>(0),
    ) {
        return id;
    }
    conn.execute(
        "INSERT INTO erc20_tokens (chain, address, name, symbol, decimals) \
         VALUES (?1, ?2, 'T', 'T', 18)",
        params![CHAIN, checksum],
    )
    .unwrap();
    conn.last_insert_rowid()
}

fn provider(stub: &StubNode) -> AlloyProvider {
    get_runtime()
        .block_on(AlloyProvider::new(&stub.url, 3))
        .unwrap()
}

/// One lane: the durable DB, the node, and the batch width every step runs at.
struct Lane {
    path: PathBuf,
    stub: StubNode,
    exchange_id: i64,
    keys: Vec<(i64, V4PoolKey)>,
    batch_limit: usize,
    known: Vec<PoolSubject>,
    retry_budget: Option<Duration>,
}

impl Lane {
    fn new(path: PathBuf, stub: StubNode, exchange_id: i64, keys: Vec<(i64, V4PoolKey)>) -> Self {
        let known = keys.iter().map(|(id, _)| subject(*id)).collect();
        Self {
            path,
            stub,
            exchange_id,
            keys,
            batch_limit: 1,
            known,
            retry_budget: None,
        }
    }

    fn batch(mut self, batch_limit: usize) -> Self {
        self.batch_limit = batch_limit;
        self
    }

    fn retry_budget(mut self, retry_budget: Option<Duration>) -> Self {
        self.retry_budget = retry_budget;
        self
    }

    fn register_only(mut self, known: Vec<PoolSubject>) -> Self {
        self.known = known;
        self
    }

    fn step(&self) -> (StepOutcome, Vec<CoordinatorTrace>) {
        self.try_step().expect("the step runs")
    }

    #[expect(clippy::result_large_err)]
    fn try_step(&self) -> Result<(StepOutcome, Vec<CoordinatorTrace>), CoordinatorError> {
        let (fixture, _state) = FixtureDb::open_for_writes(&self.path).unwrap();
        let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
        let provider = provider(&self.stub).with_retry_budget(self.retry_budget);
        let events = V4PoolEvents::new(
            &updater,
            Arc::new(provider.clone()),
            self.exchange_id,
            CHAIN,
            MANAGER,
            FEE_DENOMINATOR,
            MAX_BLOCKS_PER_REQUEST,
        )
        .unwrap();
        let identities: Vec<V4ReadIdentity> = self
            .keys
            .iter()
            .map(|(id, key_value)| {
                V4ReadIdentity::new(*id, MANAGER, key_value.clone(), v4_pool_id(key_value))
            })
            .collect();
        let adapter = V4ChainAdapter::new(
            provider,
            CHAIN as u64,
            V4SnapshotReadPlan::new(4, 1, 64, 8).unwrap(),
            identities,
            events,
        )
        .unwrap();
        let store = DbPoolSyncStore::new(&updater, self.exchange_id);
        let mut coordinator = PoolSyncCoordinator::new(
            adapter,
            store,
            self.exchange_id,
            self.batch_limit,
            &self.known,
        )
        .unwrap();
        let outcome = coordinator.step()?;
        Ok((outcome, coordinator.trace().to_vec()))
    }

    fn report(&self) -> SyncReportView {
        let (fixture, _state) = FixtureDb::open_for_writes(&self.path).unwrap();
        let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
        SyncReportView::from_db_report(&updater.pool_sync_report(self.exchange_id).unwrap())
    }
}

fn stub_state(head: u64, pools: Vec<StubV4Pool>) -> StubState {
    let mut state = StubState::new(CHAIN as u64, head - 2, Vec::new());
    state.honor_log_address_filter = true;
    state.v4_pools = pools;
    state
}

fn tick_rows(path: &Path, managed_pool_id: i64) -> Vec<i32> {
    let conn = Connection::open(path).unwrap();
    let mut statement = conn
        .prepare(
            "SELECT tick FROM managed_pool_liquidity_positions \
             WHERE managed_pool_id = ?1 ORDER BY tick",
        )
        .unwrap();
    statement
        .query_map(params![managed_pool_id], |row| row.get::<_, i32>(0))
        .unwrap()
        .map(|row| row.unwrap())
        .collect()
}

fn cursor_opt(path: &Path, managed_pool_id: i64) -> Option<(String, Option<i64>, Option<i64>)> {
    let conn = Connection::open(path).unwrap();
    conn.query_row(
        "SELECT state, snapshot_block, synced_through_block FROM pool_sync_cursors \
         WHERE subject_kind = 'managed_pool' AND subject_id = ?1",
        params![managed_pool_id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )
    .ok()
}

fn cursor(path: &Path, managed_pool_id: i64) -> (String, Option<i64>, Option<i64>) {
    cursor_opt(path, managed_pool_id).expect("the pool has a sync cursor")
}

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

fn receipts(path: &Path, managed_pool_id: i64) -> Vec<(i64, i64)> {
    let conn = Connection::open(path).unwrap();
    let mut statement = conn
        .prepare(
            "SELECT block_number, log_index FROM pool_sync_event_receipts \
             WHERE subject_kind = 'managed_pool' AND subject_id = ?1 \
             ORDER BY block_number, log_index",
        )
        .unwrap();
    statement
        .query_map(params![managed_pool_id], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
        })
        .unwrap()
        .map(|row| row.unwrap())
        .collect()
}

fn detail_row_count(path: &std::path::Path, managed_pool_id: i64) -> i64 {
    let conn = Connection::open(path).unwrap();
    conn.query_row(
        "SELECT COUNT(*) FROM uniswap_v4_pools WHERE managed_pool_id = ?1",
        params![managed_pool_id],
        |row| row.get(0),
    )
    .unwrap()
}

fn managed_pool_rows(path: &Path) -> Vec<i64> {
    let conn = Connection::open(path).unwrap();
    let mut statement = conn
        .prepare("SELECT id FROM managed_pools ORDER BY id")
        .unwrap();
    statement
        .query_map([], |row| row.get::<_, i64>(0))
        .unwrap()
        .map(|row| row.unwrap())
        .collect()
}

fn has(trace: &[CoordinatorTrace], wanted: &CoordinatorTrace) -> bool {
    trace.iter().any(|entry| entry == wanted)
}

/// The one-position position names of an applied trace entry.
fn applied(trace: &[CoordinatorTrace]) -> Vec<(i64, i64, i64)> {
    trace
        .iter()
        .filter_map(|entry| match entry {
            CoordinatorTrace::EventApplied {
                subject,
                block_number,
                log_index,
            } => Some((
                subject.id(),
                block_number.cast_signed(),
                log_index.cast_signed(),
            )),
            _ => None,
        })
        .collect()
}

// ── events around the pin ──────────────────────────────────────────────────

/// ADR-119 D4's first two rows: an event at or before the pool's snapshot pin is
/// already reflected in the committed map (never applied, never receipted), and
/// an event immediately after the pin applies exactly once. Depth of coverage
/// comes from a sibling pool pinned earlier: the shared scan starts at the
/// slowest pool's coverage, so a later-pinned pool IS offered its own covered
/// positions back.
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one scenario: two pins, four events, one report"
)]
fn events_immediately_before_and_after_a_pin_are_classified_by_the_cursor() {
    let keys = vec![(1_i64, key(0x02)), (2_i64, key(0x03))];
    let (_dir, path, exchange_id) = seeded(&keys);
    let state = stub_state(
        90,
        vec![
            stub_pool(key(0x02), vec![(-60, 100, -100), (60, 100, 100)]),
            stub_pool(key(0x03), vec![(-240, 100, -100), (240, 100, 100)]),
        ],
    );
    let stub = StubNode::spawn(state);
    let lane = Lane::new(path.clone(), stub, exchange_id, keys.clone());

    // Pin 1 at 90, then pin 2 at 100 (one pool per batch).
    assert!(matches!(
        lane.step().0,
        StepOutcome::Snapshotted { pin: committed, .. } if committed == pin(90)
    ));
    {
        let mut state = lane.stub.state();
        state.latest = 100;
        state.finalized = 98;
    }
    let (outcome, _trace) = lane.step();
    assert!(
        matches!(
            outcome,
            StepOutcome::CaughtUpOnly { .. } | StepOutcome::Snapshotted { .. }
        ),
        "{outcome:?}"
    );
    assert_eq!(
        cursor(&path, 1),
        (String::from("ready"), Some(90), Some(100)),
        "the earlier-pinned pool caught up to the new head"
    );
    assert_eq!(
        cursor(&path, 2),
        (String::from("catching_up"), Some(100), Some(100)),
        "a fresh snapshot states its pin; readiness needs the next catch-up"
    );

    // The node answers the next range with the previous range's logs as well
    // (the over-delivery the cursor's classifications exist to absorb): a
    // movement and a swap at or below pool 2's pin, a movement just after it,
    // and one for the earlier-pinned pool.
    {
        let mut state = lane.stub.state();
        state.latest = 110;
        state.finalized = 108;
        state.over_deliver_logs = true;
        state.logs.push(v4_modify_liquidity_log(
            MANAGER,
            v4_pool_id(&key(0x03)),
            -300,
            300,
            1_000,
            98,
            1,
        ));
        state.logs.push(v4_modify_liquidity_log(
            MANAGER,
            v4_pool_id(&key(0x03)),
            -120,
            120,
            50,
            101,
            1,
        ));
        state.logs.push(v4_modify_liquidity_log(
            MANAGER,
            v4_pool_id(&key(0x02)),
            -180,
            180,
            7,
            105,
            2,
        ));
        state.logs.push(v4_modify_liquidity_log(
            MANAGER,
            v4_pool_id(&key(0x03)),
            -60,
            60,
            25,
            100,
            4,
        ));
    }
    let (outcome, trace) = lane.step();
    assert_eq!(outcome, StepOutcome::CaughtUpOnly { head: pin(110) });

    // Pool 2: the pre-pin movement is already reflected and never applied; the
    // post-pin movement is applied exactly once; the movement at the pin block
    // is reflected too.
    assert!(has(
        &trace,
        &CoordinatorTrace::EventAlreadyReflected {
            subject: subject(2),
            block_number: 98,
            log_index: 1,
        }
    ));
    assert!(has(
        &trace,
        &CoordinatorTrace::EventAlreadyReflected {
            subject: subject(2),
            block_number: 100,
            log_index: 4,
        }
    ));
    assert_eq!(
        applied(&trace),
        vec![(2, 101, 1), (1, 105, 2)],
        "canonical order"
    );
    assert_eq!(
        tick_rows(&path, 2),
        vec![-240, -120, 120, 240],
        "the pin's map plus the movement after it, and nothing the pre-pin movement named"
    );
    assert_eq!(tick_rows(&path, 1), vec![-180, -60, 60, 180]);
    assert_eq!(receipts(&path, 2), vec![(101, 1)]);
    assert_eq!(receipts(&path, 1), vec![(105, 2)]);
    assert_eq!(marker(&path, 2), Some((101, 1)));
    assert_eq!(
        cursor(&path, 2),
        (String::from("ready"), Some(100), Some(110))
    );
    assert_eq!(
        cursor(&path, 1),
        (String::from("ready"), Some(90), Some(110))
    );
}

// ── duplicate and out-of-order delivery ────────────────────────────────────

/// One scan delivering the same position twice applies the transition once, and
/// a scan that delivers positions out of order folds them in canonical
/// `(block, log_index)` order: the committed map is the canonical fold, not the
/// delivery order.
#[test]
fn a_duplicate_and_a_reordered_delivery_apply_each_transition_once() {
    let keys = vec![(1_i64, key(0x02))];
    let (_dir, path, exchange_id) = seeded(&keys);
    let state = stub_state(
        90,
        vec![stub_pool(key(0x02), vec![(-60, 100, -100), (60, 100, 100)])],
    );
    let stub = StubNode::spawn(state);
    let lane = Lane::new(path.clone(), stub, exchange_id, keys.clone());
    assert!(matches!(lane.step().0, StepOutcome::Snapshotted { .. }));

    {
        let mut state = lane.stub.state();
        state.latest = 100;
        state.finalized = 98;
        // Out of order: 100 first, then the duplicate pair, then 92.
        state.logs.push(v4_modify_liquidity_log(
            MANAGER,
            v4_pool_id(&key(0x02)),
            -6_000,
            6_000,
            30,
            100,
            2,
        ));
        for log_index in [1, 1] {
            state.logs.push(v4_modify_liquidity_log(
                MANAGER,
                v4_pool_id(&key(0x02)),
                -120,
                120,
                50,
                95,
                log_index,
            ));
        }
        state.logs.push(v4_modify_liquidity_log(
            MANAGER,
            v4_pool_id(&key(0x02)),
            -180,
            180,
            25,
            92,
            3,
        ));
    }
    let (_outcome, trace) = lane.step();

    assert_eq!(
        applied(&trace),
        vec![(1, 92, 3), (1, 95, 1), (1, 100, 2)],
        "canonical order, one application per position"
    );
    assert!(
        has(
            &trace,
            &CoordinatorTrace::EventDuplicateSkipped {
                subject: subject(1),
                block_number: 95,
                log_index: 1,
            }
        ),
        "the repeated copy in one scan is a duplicate"
    );
    assert_eq!(
        tick_rows(&path, 1),
        vec![-6_000, -180, -120, -60, 60, 120, 180, 6_000]
    );
    assert_eq!(receipts(&path, 1), vec![(92, 3), (95, 1), (100, 2)]);
    assert_eq!(marker(&path, 1), Some((100, 2)));
    assert_eq!(
        cursor(&path, 1),
        (String::from("ready"), Some(90), Some(100))
    );
}

/// A node that over-delivers a range is D4's durability test (acceptance example
/// 11): the redelivered position already applied carries a receipt, so it is
/// skipped as a duplicate — the pool does not resnapshot and its map and coverage
/// are unchanged.
#[test]
fn a_redelivered_applied_position_is_a_duplicate_from_its_receipt() {
    let keys = vec![(1_i64, key(0x02))];
    let (_dir, path, exchange_id) = seeded(&keys);
    let state = stub_state(
        90,
        vec![stub_pool(key(0x02), vec![(-60, 100, -100), (60, 100, 100)])],
    );
    let stub = StubNode::spawn(state);
    let lane = Lane::new(path.clone(), stub, exchange_id, keys.clone());
    assert!(matches!(lane.step().0, StepOutcome::Snapshotted { .. }));
    {
        let mut state = lane.stub.state();
        state.latest = 100;
        state.finalized = 98;
        state.logs.push(v4_modify_liquidity_log(
            MANAGER,
            v4_pool_id(&key(0x02)),
            -120,
            120,
            50,
            95,
            1,
        ));
    }
    assert!(matches!(lane.step().0, StepOutcome::CaughtUpOnly { .. }));
    let after_first = tick_rows(&path, 1);

    // The node answers the next range with the previous range's log as well.
    {
        let mut state = lane.stub.state();
        state.latest = 104;
        state.finalized = 102;
        state.over_deliver_logs = true;
    }
    let (_outcome, trace) = lane.step();

    assert!(
        has(
            &trace,
            &CoordinatorTrace::EventDuplicateSkipped {
                subject: subject(1),
                block_number: 95,
                log_index: 1,
            }
        ),
        "the receipt classifies the redelivery: {trace:?}"
    );
    assert!(!trace.iter().any(|entry| matches!(
        entry,
        CoordinatorTrace::PoolsMarkedResnapshotRequired { .. }
    )));
    assert_eq!(tick_rows(&path, 1), after_first, "no state change");
    assert_eq!(receipts(&path, 1), vec![(95, 1)], "still one receipt");
    assert_eq!(
        cursor(&path, 1),
        (String::from("ready"), Some(90), Some(104))
    );
}

/// A position coverage has already passed with NO receipt is a late arrival
/// (D4/acceptance example 12): the pool resnapshots instead of applying it late,
/// and a fresh snapshot restores it to `Ready`.
#[test]
fn an_unreceipted_position_below_coverage_resnapshots_the_pool() {
    let keys = vec![(1_i64, key(0x02))];
    let (_dir, path, exchange_id) = seeded(&keys);
    let state = stub_state(
        90,
        vec![stub_pool(key(0x02), vec![(-60, 100, -100), (60, 100, 100)])],
    );
    let stub = StubNode::spawn(state);
    let lane = Lane::new(path.clone(), stub, exchange_id, keys.clone());
    assert!(matches!(lane.step().0, StepOutcome::Snapshotted { .. }));
    {
        let mut state = lane.stub.state();
        state.latest = 100;
        state.finalized = 98;
    }
    // No events in (90, 100]: coverage advances on the proof of absence.
    assert_eq!(lane.step().0, StepOutcome::CaughtUpOnly { head: pin(100) });
    assert_eq!(
        receipts(&path, 1),
        Vec::<(i64, i64)>::new(),
        "coverage advances on the proof of absence"
    );

    {
        let mut state = lane.stub.state();
        state.latest = 104;
        state.finalized = 102;
        state.over_deliver_logs = true;
        state.logs.push(v4_modify_liquidity_log(
            MANAGER,
            v4_pool_id(&key(0x02)),
            -120,
            120,
            50,
            95,
            7,
        ));
    }
    let (outcome, trace) = lane.step();

    assert!(
        has(
            &trace,
            &CoordinatorTrace::PoolsMarkedResnapshotRequired {
                subjects: vec![subject(1)],
                reason: ResnapshotReason::LateEventArrival,
            }
        ),
        "an unreceipted position below coverage is a late arrival: {trace:?}"
    );
    assert!(
        matches!(outcome, StepOutcome::Snapshotted { .. }),
        "the same step restores it through a fresh snapshot: {outcome:?}"
    );
    assert_eq!(
        cursor(&path, 1),
        (String::from("catching_up"), Some(104), Some(104)),
        "the resnapshot restates the pin; the next catch-up readies it"
    );
    assert!(matches!(lane.step().0, StepOutcome::CaughtUpOnly { .. }));
    assert_eq!(
        cursor(&path, 1),
        (String::from("ready"), Some(104), Some(104))
    );
}

// ── pools no event touched ─────────────────────────────────────────────────

/// D3: a pool the scan did not touch still advances its coverage to the head,
/// and its map and receipt set are untouched by the pass.
#[test]
fn a_pool_no_event_touched_still_advances_coverage() {
    let keys = vec![(1_i64, key(0x02)), (2_i64, key(0x03))];
    let (_dir, path, exchange_id) = seeded(&keys);
    let state = stub_state(
        90,
        vec![
            stub_pool(key(0x02), vec![(-60, 100, -100), (60, 100, 100)]),
            stub_pool(key(0x03), vec![(-240, 100, -100), (240, 100, 100)]),
        ],
    );
    let stub = StubNode::spawn(state);
    let lane = Lane::new(path.clone(), stub, exchange_id, keys.clone()).batch(2);
    assert!(matches!(lane.step().0, StepOutcome::Snapshotted { .. }));
    assert_eq!(
        cursor(&path, 2),
        (String::from("catching_up"), Some(90), Some(90))
    );

    {
        let mut state = lane.stub.state();
        state.latest = 120;
        state.finalized = 118;
        state.logs.push(v4_modify_liquidity_log(
            MANAGER,
            v4_pool_id(&key(0x02)),
            -120,
            120,
            50,
            95,
            1,
        ));
    }
    let (outcome, _trace) = lane.step();
    assert_eq!(outcome, StepOutcome::CaughtUpOnly { head: pin(120) });

    assert_eq!(
        cursor(&path, 2),
        (String::from("ready"), Some(90), Some(120))
    );
    assert_eq!(tick_rows(&path, 2), vec![-240, 240], "untouched map");
    assert!(receipts(&path, 2).is_empty(), "no receipt for no events");
    assert_eq!(tick_rows(&path, 1), vec![-120, -60, 60, 120]);
    assert_eq!(receipts(&path, 1), vec![(95, 1)]);
    let report = lane.report();
    assert_eq!((report.total(), report.ready()), (2, 2));
    assert_eq!(report.min_synced_through(), Some(pin(120)));
    assert!(report.is_complete_for(pin(120)));
}

// ── crash recovery ─────────────────────────────────────────────────────────

/// ADR-119 acceptance example 5: a crash after the snapshot commits but before
/// catch-up resumes from the per-pool cursor — the range's events apply exactly
/// once, and a second restart applies nothing again.
#[test]
fn a_crash_after_the_snapshot_applies_each_event_once_on_restart() {
    let keys = vec![(1_i64, key(0x02))];
    let (_dir, path, exchange_id) = seeded(&keys);
    let state = stub_state(
        90,
        vec![stub_pool(key(0x02), vec![(-60, 100, -100), (60, 100, 100)])],
    );
    let stub = StubNode::spawn(state);
    let lane = Lane::new(path.clone(), stub, exchange_id, keys.clone());
    assert!(matches!(lane.step().0, StepOutcome::Snapshotted { .. }));

    {
        let mut state = lane.stub.state();
        state.latest = 100;
        state.finalized = 98;
        state.logs.push(v4_modify_liquidity_log(
            MANAGER,
            v4_pool_id(&key(0x02)),
            -120,
            120,
            50,
            95,
            1,
        ));
    }

    // Restart 1 catches up; each call rebuilds the coordinator from the rows.
    let (_outcome, trace) = lane.step();
    assert_eq!(applied(&trace), vec![(1, 95, 1)]);
    assert_eq!(tick_rows(&path, 1), vec![-120, -60, 60, 120]);
    assert_eq!(receipts(&path, 1), vec![(95, 1)]);
    assert_eq!(
        cursor(&path, 1),
        (String::from("ready"), Some(90), Some(100))
    );

    // Restart 2 re-runs the pass with an over-delivering node: nothing applies.
    {
        let mut state = lane.stub.state();
        state.over_deliver_logs = true;
    }
    let (_outcome, trace) = lane.step();
    assert!(
        applied(&trace).is_empty(),
        "nothing applies twice: {trace:?}"
    );
    assert_eq!(tick_rows(&path, 1), vec![-120, -60, 60, 120]);
    assert_eq!(receipts(&path, 1), vec![(95, 1)]);
}

// ── reorg ──────────────────────────────────────────────────────────────────

/// ADR-119 acceptance example 6: a coverage coordinate whose hash is no longer
/// canonical marks the pool `ResnapshotRequired`, applies no orphaned-branch
/// event, and a fresh snapshot restores it to `Ready`.
#[test]
fn a_reorg_of_the_coverage_coordinate_resnapshots_and_drops_orphaned_events() {
    let keys = vec![(1_i64, key(0x02))];
    let (_dir, path, exchange_id) = seeded(&keys);
    let state = stub_state(
        90,
        vec![stub_pool(key(0x02), vec![(-60, 100, -100), (60, 100, 100)])],
    );
    let stub = StubNode::spawn(state);
    let lane = Lane::new(path.clone(), stub, exchange_id, keys.clone());
    assert!(matches!(lane.step().0, StepOutcome::Snapshotted { .. }));
    {
        let mut state = lane.stub.state();
        state.latest = 100;
        state.finalized = 98;
    }
    assert_eq!(lane.step().0, StepOutcome::CaughtUpOnly { head: pin(100) });

    // The canonical hash at the coverage block changes, and the orphaned branch
    // had a movement the canonical branch does not.
    {
        let mut state = lane.stub.state();
        state.latest = 104;
        state.finalized = 102;
        state.hash_overrides.push((100, B256::repeat_byte(0xEE)));
        state.over_deliver_logs = true;
        state.logs.push(v4_modify_liquidity_log(
            MANAGER,
            v4_pool_id(&key(0x02)),
            -120,
            120,
            999,
            95,
            1,
        ));
    }
    let (outcome, trace) = lane.step();

    assert!(
        has(
            &trace,
            &CoordinatorTrace::PoolsMarkedResnapshotRequired {
                subjects: vec![subject(1)],
                reason: ResnapshotReason::OrphanedHash,
            }
        ),
        "the noncanonical coverage hash marks the pool: {trace:?}"
    );
    assert!(applied(&trace).is_empty(), "no orphaned event is applied");
    assert!(
        matches!(outcome, StepOutcome::Snapshotted { .. }),
        "the same step resnapshots at the fresh head: {outcome:?}"
    );
    assert_eq!(
        cursor(&path, 1),
        (String::from("catching_up"), Some(104), Some(104))
    );
    assert!(matches!(lane.step().0, StepOutcome::CaughtUpOnly { .. }));
    assert_eq!(
        cursor(&path, 1),
        (String::from("ready"), Some(104), Some(104))
    );
    assert_eq!(
        tick_rows(&path, 1),
        vec![-60, 60],
        "the map is the fresh read, not the orphaned delta"
    );
    assert!(
        receipts(&path, 1).is_empty(),
        "the marking cleared receipts"
    );
}

// ── pending-pool events ────────────────────────────────────────────────────

/// D6: an event naming a pool the coordinator has not snapshotted is discarded,
/// retained nowhere, and raises the pin guard — so the snapshot taken after the
/// discard already includes the transition.
#[test]
fn an_event_for_a_pending_pool_is_discarded_and_the_snapshot_includes_it() {
    let keys = vec![(1_i64, key(0x02)), (2_i64, key(0x03))];
    let (_dir, path, exchange_id) = seeded(&keys);
    // Pool 2's chain state at the coming pin already includes the movement.
    let state = stub_state(
        90,
        vec![
            stub_pool(key(0x02), vec![(-60, 100, -100), (60, 100, 100)]),
            stub_pool(
                key(0x03),
                vec![-120, -60, 60, 120]
                    .into_iter()
                    .map(|tick| (tick, 100, 0))
                    .collect(),
            ),
        ],
    );
    let stub = StubNode::spawn(state);
    let lane = Lane::new(path.clone(), stub, exchange_id, keys.clone());
    assert!(matches!(
        lane.step().0,
        StepOutcome::Snapshotted { pin: committed, .. } if committed == pin(90)
    ));
    assert_eq!(
        cursor(&path, 2),
        (String::from("pending"), None, None),
        "pool 2 is still pending"
    );

    {
        let mut state = lane.stub.state();
        state.latest = 100;
        state.finalized = 98;
        state.logs.push(v4_modify_liquidity_log(
            MANAGER,
            v4_pool_id(&key(0x03)),
            -120,
            120,
            100,
            95,
            1,
        ));
    }
    let (outcome, trace) = lane.step();

    assert!(
        has(
            &trace,
            &CoordinatorTrace::EventDiscardedForPending {
                subject: subject(2),
                block_number: 95,
                log_index: 1,
            }
        ),
        "a pending pool's event is discarded, not retained: {trace:?}"
    );
    assert!(
        receipts(&path, 2).is_empty(),
        "a discard records no receipt"
    );
    assert!(
        matches!(outcome, StepOutcome::Snapshotted { pin: committed, .. } if committed == pin(100)),
        "the snapshot follows the discard in the same step: {outcome:?}"
    );
    assert_eq!(
        cursor(&path, 2),
        (String::from("catching_up"), Some(100), Some(100))
    );
    assert_eq!(
        tick_rows(&path, 2),
        vec![-120, -60, 60, 120],
        "the snapshot at 100 already includes the discarded event's effect"
    );
}

// ── new pool discovery ─────────────────────────────────────────────────────

/// D6's creation carve-out: an `Initialize` for a pool this exchange does not
/// know creates its family row, its `Discovered` cursor and its receipt in ONE
/// commit; the pool then enters `Discovered`, keeps readiness false until a later
/// batch snapshots it, and that later batch readies it.
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one scenario: two discoveries, a bounded batch, and the readiness ladder"
)]
fn an_initialize_during_bootstrap_registers_the_pool_and_a_later_batch_snapshots_it() {
    let keys = vec![(1_i64, key(0x02))];
    let (_dir, path, exchange_id) = seeded(&keys);
    let first_new = key(0x07);
    let second_new = key(0x08);
    let state = stub_state(
        90,
        vec![
            stub_pool(key(0x02), vec![(-60, 100, -100), (60, 100, 100)]),
            stub_pool(first_new.clone(), vec![(-300, 100, -100), (300, 100, 100)]),
            stub_pool(second_new.clone(), vec![(-420, 100, -100), (420, 100, 100)]),
        ],
    );
    let stub = StubNode::spawn(state);
    let lane = Lane::new(path.clone(), stub, exchange_id, keys.clone());
    assert!(matches!(lane.step().0, StepOutcome::Snapshotted { .. }));
    assert_eq!(managed_pool_rows(&path), vec![1]);

    {
        let mut state = lane.stub.state();
        state.latest = 100;
        state.finalized = 98;
        state.logs.push(v4_initialize_log(
            MANAGER,
            &first_new,
            U256::from(1_u8) << 96,
            0,
            95,
            1,
        ));
        state.logs.push(v4_initialize_log(
            MANAGER,
            &second_new,
            U256::from(1_u8) << 96,
            0,
            96,
            1,
        ));
    }
    let (_outcome, trace) = lane.step();

    assert!(
        has(
            &trace,
            &CoordinatorTrace::PoolDiscovered {
                subject: subject(2)
            }
        ),
        "the creation registers the discovered pool: {trace:?}"
    );
    assert!(
        has(
            &trace,
            &CoordinatorTrace::PoolDiscovered {
                subject: subject(3)
            }
        ),
        "each creation registers its own pool: {trace:?}"
    );
    assert_eq!(applied(&trace), vec![(2, 95, 1), (3, 96, 1)]);
    assert_eq!(
        managed_pool_rows(&path),
        vec![1, 2, 3],
        "each creation writes the row its cursor names"
    );
    assert!(
        receipts(&path, 2).is_empty(),
        "the snapshot that follows the creation clears the receipts its pin already covers"
    );
    assert_eq!(
        receipts(&path, 3),
        vec![(96, 1)],
        "the still-pending discovery keeps its receipt as coverage evidence"
    );
    assert_eq!(
        cursor(&path, 2),
        (String::from("catching_up"), Some(100), Some(100)),
        "the bounded batch after the discovery snapshots the first new pool"
    );
    assert_eq!(
        cursor(&path, 3),
        (String::from("pending"), None, None),
        "the second new pool enters Pending and waits for a later batch"
    );
    let report = lane.report();
    assert_eq!((report.total(), report.pending()), (3, 1));
    assert!(
        !report.is_complete_for(pin(100)),
        "a discovered pool makes completeness false"
    );

    {
        let mut state = lane.stub.state();
        state.latest = 110;
        state.finalized = 108;
    }
    assert!(matches!(lane.step().0, StepOutcome::Snapshotted { .. }));
    assert_eq!(
        cursor(&path, 3),
        (String::from("catching_up"), Some(110), Some(110)),
        "the later batch snapshots the discovered pool at a fresh pin"
    );
    assert_eq!(tick_rows(&path, 3), vec![-420, 420]);
    let report = lane.report();
    assert_eq!((report.total(), report.ready()), (3, 2));
    assert!(!report.is_complete_for(pin(110)));

    assert_eq!(lane.step().0, StepOutcome::CaughtUpOnly { head: pin(110) });
    let report = lane.report();
    assert_eq!(report.incomplete_count(), 0);
    assert!(report.is_complete_for(pin(110)));
    assert_eq!(
        cursor(&path, 2),
        (String::from("ready"), Some(100), Some(110)),
        "mixed snapshot heights, one converged coverage"
    );
}

/// D6's other discovery shape: the family row is already committed (an earlier
/// enumeration wrote it) but the coordinator has never registered the pool. The
/// creation apply writes nothing — the row is behind the registration already —
/// and the cursor and receipt still commit in that one transaction.
#[test]
fn an_initialize_for_a_committed_row_registers_its_cursor_without_rewriting_it() {
    let keys = vec![(1_i64, key(0x02)), (2_i64, key(0x03))];
    let (_dir, path, exchange_id) = seeded(&keys);
    let state = stub_state(
        90,
        vec![
            stub_pool(key(0x02), vec![(-60, 100, -100), (60, 100, 100)]),
            stub_pool(key(0x03), vec![(-240, 100, -100), (240, 100, 100)]),
        ],
    );
    let stub = StubNode::spawn(state);
    let lane =
        Lane::new(path.clone(), stub, exchange_id, keys.clone()).register_only(vec![subject(1)]);
    assert!(matches!(lane.step().0, StepOutcome::Snapshotted { .. }));
    assert_eq!(managed_pool_rows(&path), vec![1, 2]);
    assert_eq!(
        cursor_opt(&path, 2),
        None,
        "a committed row with no cursor is unregistered"
    );

    {
        let mut state = lane.stub.state();
        state.latest = 100;
        state.finalized = 98;
        state.logs.push(v4_initialize_log(
            MANAGER,
            &key(0x03),
            U256::from(1_u8) << 96,
            0,
            95,
            1,
        ));
    }
    let (_outcome, trace) = lane.step();

    assert!(
        has(
            &trace,
            &CoordinatorTrace::PoolDiscovered {
                subject: subject(2)
            }
        ),
        "the Initialize registers the pool the coordinator had not seen: {trace:?}"
    );
    assert_eq!(
        managed_pool_rows(&path),
        vec![1, 2],
        "the committed row is not written a second time"
    );
    assert_eq!(
        cursor(&path, 2),
        (String::from("catching_up"), Some(100), Some(100)),
        "the cursor commits with the discovery"
    );
    assert_eq!(tick_rows(&path, 2), vec![-240, 240]);
}

/// Cross-pass: a pool's `Initialize` can arrive in a later pass than
/// the one that advanced coverage past its creation block. A scan bounded only
/// by coverage (starting after block 90) would never fetch a creation at 85;
/// the explicit lookback below coverage still names it.
#[test]
fn a_creation_below_coverage_arriving_in_a_later_pass_is_still_named() {
    let keys = vec![(1_i64, key(0x02))];
    let (_dir, path, exchange_id) = seeded(&keys);
    let new_key = key(0x07);
    let state = stub_state(
        90,
        vec![
            stub_pool(key(0x02), vec![(-60, 100, -100), (60, 100, 100)]),
            stub_pool(new_key.clone(), vec![(-300, 100, -100), (300, 100, 100)]),
        ],
    );
    let stub = StubNode::spawn(state);
    let lane = Lane::new(path.clone(), stub, exchange_id, keys.clone());
    assert!(matches!(lane.step().0, StepOutcome::Snapshotted { .. }));
    assert_eq!(
        cursor(&path, 1),
        (String::from("catching_up"), Some(90), Some(90)),
        "the first pass advanced coverage to block 90"
    );

    {
        let mut state = lane.stub.state();
        state.latest = 100;
        state.finalized = 98;
        state.logs.push(v4_initialize_log(
            MANAGER,
            &new_key,
            U256::from(1_u8) << 96,
            0,
            85,
            1,
        ));
    }
    let (_outcome, trace) = lane.step();

    assert!(
        has(
            &trace,
            &CoordinatorTrace::PoolDiscovered {
                subject: subject(2)
            }
        ),
        "an Initialize below coverage is still discovered: {trace:?}"
    );
    assert_eq!(
        managed_pool_rows(&path),
        vec![1, 2],
        "the cross-pass creation names the pool"
    );
}

// ── readiness ─────────────────────────────────────────────────────────────

/// D8: readiness is derived from per-pool rows only. Mixed snapshot heights are
/// complete once both pools' coverage reaches the target, and a pending pool
/// keeps the same registry incomplete.
#[test]
fn readiness_is_derived_only_after_pending_is_zero_and_coverage_reaches_target() {
    let keys = vec![(1_i64, key(0x02)), (2_i64, key(0x03))];
    let (_dir, path, exchange_id) = seeded(&keys);
    let state = stub_state(
        90,
        vec![
            stub_pool(key(0x02), vec![(-60, 100, -100), (60, 100, 100)]),
            stub_pool(key(0x03), vec![(-240, 100, -100), (240, 100, 100)]),
        ],
    );
    let stub = StubNode::spawn(state);
    let lane = Lane::new(path.clone(), stub, exchange_id, keys.clone());
    assert!(matches!(lane.step().0, StepOutcome::Snapshotted { .. }));

    // One pool snapshotted, one pending: no coverage reaches the target yet.
    let report = lane.report();
    assert_eq!(
        (report.total(), report.ready(), report.pending()),
        (2, 0, 1)
    );
    assert_eq!(report.catching_up(), 1, "a fresh snapshot is not yet ready");
    assert_eq!(report.min_synced_through(), None);
    assert!(!report.is_complete_for(pin(90)));

    // The next batch snapshots the second pool at the newer head; the first
    // pool is caught up to it in the same step, so coverage converges while the
    // snapshot heights stay mixed.
    {
        let mut state = lane.stub.state();
        state.latest = 100;
        state.finalized = 98;
    }
    assert!(matches!(lane.step().0, StepOutcome::Snapshotted { .. }));
    let report = lane.report();
    assert_eq!(
        report.incomplete_count(),
        1,
        "the fresh snapshot awaits its pass"
    );
    assert_eq!(lane.step().0, StepOutcome::CaughtUpOnly { head: pin(100) });
    let report = lane.report();
    assert_eq!(report.incomplete_count(), 0);
    assert_eq!(report.min_synced_through(), Some(pin(100)));
    assert!(report.is_complete_for(pin(100)));
    assert_eq!(cursor(&path, 1).1, Some(90), "mixed snapshot heights");
    assert_eq!(cursor(&path, 2).1, Some(100));
}

// ── fix wave 1 ────────────────────────────────────────────────────────────

/// B3-C3 (blocker): a log the node marks `removed` came from an abandoned
/// branch, so the scanned range is refused as `EventRangeUnavailable` — the
/// pools it served resnapshot, no coverage advances, and the orphaned movement
/// never reaches the tick map. Dropping it instead would certify cover for a
/// movement that was refused.
#[test]
fn a_removed_log_refuses_the_range_and_resnapshots_instead_of_folding_it() {
    let keys = vec![(1_i64, key(0x02))];
    let (_dir, path, exchange_id) = seeded(&keys);
    let state = stub_state(
        90,
        vec![stub_pool(key(0x02), vec![(-60, 100, -100), (60, 100, 100)])],
    );
    let stub = StubNode::spawn(state);
    let lane = Lane::new(path.clone(), stub, exchange_id, keys.clone());
    assert!(matches!(lane.step().0, StepOutcome::Snapshotted { .. }));

    {
        let mut state = lane.stub.state();
        state.latest = 100;
        state.finalized = 98;
        state.logs.push(mark_removed(v4_modify_liquidity_log(
            MANAGER,
            v4_pool_id(&key(0x02)),
            -120,
            120,
            50,
            95,
            1,
        )));
    }
    let (outcome, trace) = lane.step();

    assert!(
        has(
            &trace,
            &CoordinatorTrace::PoolsMarkedResnapshotRequired {
                subjects: vec![subject(1)],
                reason: ResnapshotReason::EventRangeUnavailable,
            }
        ),
        "the removed log refuses the range: {trace:?}"
    );
    assert!(
        has(
            &trace,
            &CoordinatorTrace::DiscoveryRangeUnavailable { head: pin(100) }
        ),
        "the refused live scan also emits the discovery-refusal signal: {trace:?}"
    );
    assert!(
        applied(&trace).is_empty(),
        "an orphaned movement is never applied: {trace:?}"
    );
    assert!(
        matches!(outcome, StepOutcome::Snapshotted { pin: committed, .. } if committed == pin(100)),
        "the refused pool is restored by a fresh snapshot: {outcome:?}"
    );
    assert_eq!(
        tick_rows(&path, 1),
        vec![-60, 60],
        "the orphaned movement's ticks never land"
    );
    assert_eq!(
        receipts(&path, 1),
        Vec::<(i64, i64)>::new(),
        "a refused range records no receipt"
    );
    assert_eq!(
        cursor(&path, 1),
        (String::from("catching_up"), Some(100), Some(100)),
        "coverage restarts at the fresh pin, never at the refused range's head"
    );
}

/// A refused scan cannot seed `scanned_from`: only a scan whose fetch and
/// decode completed records the interval, and a later failure preserves the
/// minimum from earlier successful scans.
#[test]
fn a_refused_v4_scan_never_records_a_scanned_interval() {
    let keys = vec![(1_i64, key(0x02))];
    let (_dir, path, exchange_id) = seeded(&keys);
    let mut state = stub_state(
        90,
        vec![stub_pool(key(0x02), vec![(-60, 100, -100), (60, 100, 100)])],
    );
    state.log_range_unavailable = true;
    let stub = StubNode::spawn(state);
    let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
    let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
    let mut events = V4PoolEvents::new(
        &updater,
        Arc::new(provider(&stub)),
        exchange_id,
        CHAIN,
        MANAGER,
        FEE_DENOMINATOR,
        MAX_BLOCKS_PER_REQUEST,
    )
    .unwrap();
    let through = pin(90);

    assert!(matches!(
        events.scan_events(0, through),
        Err(AdapterError::EventRangeUnavailable)
    ));
    assert_eq!(
        events.scanned_from(),
        None,
        "a refused scan records no interval"
    );
    stub.state().log_range_unavailable = false;
    let receipt = events.scan_events(0, through).unwrap();
    assert_eq!(
        receipt.scanned_from(),
        Some(0),
        "a successful scan's receipt states its actual lower bound"
    );
    assert_eq!(
        events.scanned_from(),
        Some(0),
        "a successful scan records it"
    );
    stub.state().log_range_unavailable = true;
    assert!(matches!(
        events.scan_events(80, through),
        Err(AdapterError::EventRangeUnavailable)
    ));
    assert_eq!(
        events.scanned_from(),
        Some(0),
        "a later refusal preserves the prior minimum"
    );
}

#[expect(clippy::doc_markdown)]
/// B14-C1: HTTP 503 is an ordinary scan failure, never the historical
/// EventRangeUnavailable refusal; a live cursor and its receipt survive.
#[test]
fn http_503_scan_failure_does_not_resnapshot_or_delete_receipts() {
    let keys = vec![(1_i64, key(0x02))];
    let (_dir, path, exchange_id) = seeded(&keys);
    let state = stub_state(
        90,
        vec![stub_pool(key(0x02), vec![(-60, 100, -100), (60, 100, 100)])],
    );
    let stub = StubNode::spawn(state);
    let lane = Lane::new(path.clone(), stub, exchange_id, keys.clone());
    assert!(matches!(lane.step().0, StepOutcome::Snapshotted { .. }));

    {
        let mut state = lane.stub.state();
        state.latest = 100;
        state.finalized = 98;
        state.logs.push(v4_modify_liquidity_log(
            MANAGER,
            v4_pool_id(&key(0x02)),
            -60,
            60,
            10,
            95,
            1,
        ));
    }
    assert_eq!(lane.step().0, StepOutcome::CaughtUpOnly { head: pin(100) });
    assert_eq!(receipts(&path, 1), vec![(95, 1)]);
    assert_eq!(
        cursor(&path, 1),
        (String::from("ready"), Some(90), Some(100))
    );

    {
        let mut state = lane.stub.state();
        state.latest = 105;
        state.finalized = 103;
        state.log_http_503 = true;
    }
    let error = lane
        .try_step()
        .expect_err("HTTP 503 propagates as a scan failure");
    assert!(
        matches!(error, CoordinatorError::Adapter(AdapterError::Other(_))),
        "HTTP 503 must not classify EventRangeUnavailable: {error:?}"
    );
    assert_eq!(receipts(&path, 1), vec![(95, 1)]);
    assert_eq!(
        cursor(&path, 1),
        (String::from("ready"), Some(90), Some(100))
    );
}

/// B14-C1: a retry budget exhausted by HTTP 503 is likewise an ordinary scan
/// failure; the durable cursor and receipt stay exactly where they were.
#[test]
fn retry_budget_exhaustion_does_not_resnapshot_or_delete_receipts() {
    let keys = vec![(1_i64, key(0x02))];
    let (_dir, path, exchange_id) = seeded(&keys);
    let state = stub_state(
        90,
        vec![stub_pool(key(0x02), vec![(-60, 100, -100), (60, 100, 100)])],
    );
    let stub = StubNode::spawn(state);
    let lane = Lane::new(path.clone(), stub, exchange_id, keys.clone());
    assert!(matches!(lane.step().0, StepOutcome::Snapshotted { .. }));

    {
        let mut state = lane.stub.state();
        state.latest = 100;
        state.finalized = 98;
        state.logs.push(v4_modify_liquidity_log(
            MANAGER,
            v4_pool_id(&key(0x02)),
            -60,
            60,
            10,
            95,
            1,
        ));
    }
    assert_eq!(lane.step().0, StepOutcome::CaughtUpOnly { head: pin(100) });
    assert_eq!(receipts(&path, 1), vec![(95, 1)]);
    assert_eq!(
        cursor(&path, 1),
        (String::from("ready"), Some(90), Some(100))
    );

    let lane = lane.retry_budget(Some(Duration::ZERO));
    {
        let mut state = lane.stub.state();
        state.latest = 105;
        state.finalized = 103;
        state.log_http_503 = true;
    }
    let error = lane.try_step().expect_err("retry exhaustion propagates");
    assert!(
        matches!(error, CoordinatorError::Adapter(AdapterError::Other(_))),
        "retry exhaustion must not classify EventRangeUnavailable: {error:?}"
    );
    assert_eq!(receipts(&path, 1), vec![(95, 1)]);
    assert_eq!(
        cursor(&path, 1),
        (String::from("ready"), Some(90), Some(100))
    );
}

#[expect(clippy::doc_markdown)]
/// Only Initialize (cold discovery) and Initialize + ModifyLiquidity (live
/// catch-up) are requested; a served Swap log is ignored and leaves no receipt
/// or tick row.
#[test]
fn v4_scan_topics_exclude_swap_and_served_swaps_are_ignored() {
    let keys = vec![(1_i64, key(0x02))];
    let (_dir, path, exchange_id) = seeded(&keys);
    let state = stub_state(
        90,
        vec![stub_pool(key(0x02), vec![(-60, 100, -100), (60, 100, 100)])],
    );
    let stub = StubNode::spawn(state);
    let lane = Lane::new(path.clone(), stub, exchange_id, keys);
    let (outcome, _trace) = lane.step();
    assert!(matches!(outcome, StepOutcome::Snapshotted { .. }));
    {
        let mut state = lane.stub.state();
        state.latest = 100;
        state.finalized = 98;
        state
            .logs
            .push(v4_swap_log(MANAGER, v4_pool_id(&key(0x02)), 0, 100, 95, 1));
    }
    let (outcome, _trace) = lane.step();
    assert_eq!(outcome, StepOutcome::CaughtUpOnly { head: pin(100) });
    assert_eq!(
        receipts(&path, 1),
        Vec::<(i64, i64)>::new(),
        "a Swap is neither fetched nor receipted"
    );
    assert_eq!(
        tick_rows(&path, 1),
        vec![-60, 60],
        "a Swap moves no tick row"
    );
    let initialize = degenbot_decoders::pool_created_decoder::V4_INITIALIZE_TOPIC.to_string();
    let modify =
        degenbot_decoders::v4_modify_liquidity_decoder::V4_MODIFY_LIQUIDITY_TOPIC.to_string();
    let swap = degenbot_decoders::v4_swap_decoder::V4_SWAP_TOPIC.to_string();
    let mut saw_live_modify = false;
    for params in lane.stub.state().get_logs.clone() {
        let topics = params[0]["topics"].to_string();
        assert!(!topics.contains(&swap), "V4 never requests Swap: {params}");
        assert!(
            topics.contains(&initialize),
            "every V4 scan asks Initialize: {params}"
        );
        if topics.contains(&modify) {
            saw_live_modify = true;
        }
    }
    assert!(
        saw_live_modify,
        "the live catch-up asks for ModifyLiquidity"
    );
}

/// B3-C4: a log whose signature matches but whose body does not decode is
/// malformed evidence, not a non-event. Both matched kinds refuse the chunk
/// with the position and the kind named, and nothing is written or advanced.
#[test]
fn a_malformed_log_after_a_signature_match_refuses_the_chunk() {
    let pool_id = v4_pool_id(&key(0x02));
    let cases: Vec<(&str, B256, Vec<B256>, Vec<u8>)> = vec![
        (
            "Initialize",
            degenbot_decoders::pool_created_decoder::V4_INITIALIZE_TOPIC,
            vec![
                degenbot_decoders::pool_created_decoder::V4_INITIALIZE_TOPIC,
                pool_id,
                Address::repeat_byte(0x01).into_word(),
                Address::repeat_byte(0x02).into_word(),
            ],
            vec![0_u8; 32],
        ),
        (
            "ModifyLiquidity",
            degenbot_decoders::v4_modify_liquidity_decoder::V4_MODIFY_LIQUIDITY_TOPIC,
            vec![
                degenbot_decoders::v4_modify_liquidity_decoder::V4_MODIFY_LIQUIDITY_TOPIC,
                pool_id,
                Address::repeat_byte(0x11).into_word(),
            ],
            vec![0_u8; 32],
        ),
    ];
    for (kind, _topic, topics, data) in cases {
        let keys = vec![(1_i64, key(0x02))];
        let (_dir, path, exchange_id) = seeded(&keys);
        let state = stub_state(
            90,
            vec![stub_pool(key(0x02), vec![(-60, 100, -100), (60, 100, 100)])],
        );
        let stub = StubNode::spawn(state);
        let lane = Lane::new(path.clone(), stub, exchange_id, keys.clone());
        assert!(matches!(lane.step().0, StepOutcome::Snapshotted { .. }));
        {
            let mut state = lane.stub.state();
            state.latest = 100;
            state.finalized = 98;
            state.logs.push(v4_log(MANAGER, topics, data, 95, 1));
        }

        let error = lane
            .try_step()
            .expect_err("a malformed matched log refuses the chunk");
        let CoordinatorError::Adapter(AdapterError::Other(message)) = error else {
            unreachable!("expected an adapter refusal for {kind}, got {error:?}");
        };
        assert!(
            message.contains(kind) && message.contains("(95, 1)"),
            "the refusal names the kind and the position: {message}"
        );
        assert!(
            message.contains("does not decode"),
            "the refusal states the decode failure: {message}"
        );
        assert_eq!(
            tick_rows(&path, 1),
            vec![-60, 60],
            "{kind}: no movement was folded"
        );
        assert_eq!(
            receipts(&path, 1),
            Vec::<(i64, i64)>::new(),
            "{kind}: no receipt was recorded"
        );
        assert_eq!(
            cursor(&path, 1),
            (String::from("catching_up"), Some(90), Some(90)),
            "{kind}: coverage never advanced over the dropped log"
        );
    }
}

/// KTAQGL: the manager's committed V4 rows load once at startup, repeated
/// scans and single-row identity lookups never re-read the full committed
/// registry, and a creation candidate is promoted only after its committed
/// detail row is found by the indexed per-pool lookup.
#[test]
#[expect(clippy::too_many_lines)]
fn v4_live_scale_registry_loads_once_and_scans_stay_incremental() {
    let keys: Vec<(i64, V4PoolKey)> = (1_i64..=128)
        .map(|id| (id, key(u8::try_from(id + 1).unwrap())))
        .collect();
    let (_dir, path, exchange_id) = seeded(&keys);
    let stub = StubNode::spawn(stub_state(100, Vec::new()));
    let (ledger, _state) = LedgerDb::open_for_writes(&path).unwrap();
    let updater = PoolUpdaterDb::borrow_fixture(ledger.db());
    let mut events = V4PoolEvents::new(
        &updater,
        Arc::new(provider(&stub)),
        exchange_id,
        CHAIN,
        MANAGER,
        FEE_DENOMINATOR,
        MAX_BLOCKS_PER_REQUEST,
    )
    .unwrap();
    let bootstrap_reads = |ledger: &LedgerDb| -> Vec<String> {
        ledger
            .records()
            .unwrap()
            .into_iter()
            .map(|record| record.normalized_sql)
            .filter(|sql| {
                sql.contains("FROM uniswap_v4_pools v4")
                    && sql.contains("JOIN managed_pools managed")
                    && sql.contains("JOIN pool_managers manager")
            })
            .collect()
    };

    let startup = bootstrap_reads(&ledger);
    assert_eq!(
        startup.len(),
        1,
        "startup performs exactly one manager-scoped committed-row load: {startup:?}"
    );
    assert!(
        startup[0].contains("manager.address = ?"),
        "the startup load is scoped to this exchange's manager: {}",
        startup[0]
    );
    assert!(
        !startup[0].contains("managed.id = ?"),
        "the startup load is not a single-row lookup: {}",
        startup[0]
    );

    events.scan_events(0, pin(100)).unwrap();
    events.scan_events(100, pin(110)).unwrap();
    assert_eq!(
        bootstrap_reads(&ledger).len(),
        1,
        "repeated scans never reload the committed registry"
    );

    let existing = events.identity_for(1).expect("existing pool identity");
    assert_eq!(existing.managed_pool_id(), 1);
    let reads = bootstrap_reads(&ledger);
    assert_eq!(reads.len(), 2);
    assert!(
        reads[1].contains("managed.id = ?"),
        "identity_for uses the indexed single-row lookup: {}",
        reads[1]
    );

    let new_key = key(0xF0);
    {
        let mut state = stub.state();
        state.logs.push(v4_initialize_log(
            MANAGER,
            &new_key,
            U256::from(1_u8) << 96,
            0,
            95,
            1,
        ));
    }
    let mut spool = ScanSpool::acquire_with_budget(exchange_id, 8);
    let scanned = events
        .scan_window(90, pin(100), None, &mut spool)
        .unwrap()
        .expect("the production V4 scan writes its window spool");
    assert_eq!(scanned, 90);
    assert_eq!(spool.subject_count(), 1);
    let candidate_key = spool
        .subjects_ordered()
        .into_iter()
        .find(|key| matches!(key, SpoolSubjectKey::V4Candidate { .. }))
        .expect("the fresh creation is a spooled candidate");
    let first_record = spool
        .take_subject_records(&candidate_key)
        .unwrap()
        .into_iter()
        .next()
        .expect("one spooled Initialize");
    let V4EventPayload::Creation(first_creation) = &first_record.payload else {
        unreachable!("a candidate Initialize carries a creation payload");
    };
    assert!(
        !first_creation.row_exists(),
        "a fresh creation has no committed row"
    );
    assert_eq!(
        bootstrap_reads(&ledger)
            .iter()
            .filter(|sql| !sql.contains("managed.id = ?"))
            .count(),
        1,
        "spooling a candidate never triggers another full registry load"
    );
    let rows_before_fold = managed_pool_rows(&path);
    assert_eq!(
        rows_before_fold,
        (1..=128).collect::<Vec<i64>>(),
        "the scan writes no main-DB pool identity before the fold"
    );

    let mut store = DbPoolSyncStore::new(&updater, exchange_id);
    let payload = first_record.payload.clone();
    let outcome = store
        .fold_atomically(&mut |tx| {
            let subject = events.fold_discovery(&candidate_key, &payload, tx)?;
            let event = PoolSyncEvent::new(subject, 95, 1, payload.clone()).with_discovery(subject);
            events.fold_subject_events(subject, &[event], None, tx)?;
            tx.register(&[subject])
                .map_err(|error| AdapterError::Other(format!("register failed: {error}")))?;
            Ok(FoldOutcome {
                traces: Vec::new(),
                discoveries: vec![subject],
                advancing: Vec::new(),
                late: Vec::new(),
                applied: 1,
            })
        })
        .expect("the commit fold names the candidate inside one transaction");
    events.fold_committed();
    assert_eq!(
        outcome.discoveries,
        vec![subject(129)],
        "the fold allocates the next managed-pool id"
    );
    assert_eq!(managed_pool_rows(&path), (1..=129).collect::<Vec<i64>>());
    assert_eq!(detail_row_count(&path, 129), 1);

    let mut second_spool = ScanSpool::acquire_with_budget(exchange_id, 8);
    events
        .scan_window(90, pin(100), None, &mut second_spool)
        .unwrap()
        .expect("the second scan still uses the spooled path");
    let second_key = second_spool
        .subjects_ordered()
        .into_iter()
        .find(|key| matches!(key, SpoolSubjectKey::ManagedPool { .. }))
        .expect("the committed row is named by a known subject key");
    assert_eq!(second_key, SpoolSubjectKey::ManagedPool { id: 129 });
    let second_record = second_spool
        .take_subject_records(&second_key)
        .unwrap()
        .into_iter()
        .next()
        .expect("the duplicate Initialize is still decoded");
    let V4EventPayload::Creation(second_creation) = &second_record.payload else {
        unreachable!("a duplicate Initialize carries a creation payload");
    };
    assert!(
        second_creation.row_exists(),
        "the committed row answers the duplicate Initialize"
    );
    assert_eq!(
        events
            .identity_for(129)
            .map(|identity| identity.managed_pool_id()),
        Some(129)
    );
    let reads = bootstrap_reads(&ledger);
    assert_eq!(
        reads
            .iter()
            .filter(|sql| !sql.contains("managed.id = ?"))
            .count(),
        1,
        "only the startup load reads the manager's committed rows"
    );
}

/// A scan writes no main-DB pool rows (ADR-119); many new
/// `Initialize` creations are spooled as candidates and named inside ONE
/// commit-fold transaction rather than opening a write transaction per pool.
#[test]
#[expect(clippy::too_many_lines)]
fn multiple_new_creations_are_named_in_one_commit_fold() {
    let keys = vec![(1_i64, key(0x02))];
    let (_dir, path, exchange_id) = seeded(&keys);
    let state = stub_state(
        90,
        vec![stub_pool(key(0x02), vec![(-60, 100, -100), (60, 100, 100)])],
    );
    let stub = StubNode::spawn(state);
    {
        let mut state = stub.state();
        state.latest = 100;
        state.finalized = 98;
        state.logs.push(v4_initialize_log(
            MANAGER,
            &key(0x07),
            U256::from(1_u8) << 96,
            0,
            95,
            1,
        ));
        state.logs.push(v4_initialize_log(
            MANAGER,
            &key(0x08),
            U256::from(1_u8) << 96,
            0,
            95,
            2,
        ));
    }
    let (ledger, _state) = LedgerDb::open_for_writes(&path).unwrap();
    let updater = PoolUpdaterDb::borrow_fixture(ledger.db());
    let mut events = V4PoolEvents::new(
        &updater,
        Arc::new(provider(&stub)),
        exchange_id,
        CHAIN,
        MANAGER,
        FEE_DENOMINATOR,
        MAX_BLOCKS_PER_REQUEST,
    )
    .unwrap();
    let baseline = ledger.records().unwrap().len();

    let mut spool = ScanSpool::acquire_with_budget(exchange_id, 8);
    assert_eq!(
        events
            .scan_window(0, pin(100), None, &mut spool)
            .unwrap()
            .expect("the production V4 scan writes its window spool"),
        0
    );
    let records = ledger.records().unwrap();
    let scan_captured = &records[baseline..];
    assert!(
        scan_captured
            .iter()
            .all(|record| !record.normalized_sql.starts_with("BEGIN")
                && !record.normalized_sql.contains("INSERT INTO managed_pools")
                && !record
                    .normalized_sql
                    .contains("INSERT INTO uniswap_v4_pools")),
        "a scan performs no main-DB discovery writes: {scan_captured:?}"
    );
    assert_eq!(
        managed_pool_rows(&path),
        vec![1],
        "the scan names no new pool row"
    );
    let keys = spool.subjects_ordered();
    assert_eq!(keys.len(), 2, "both new pools are spooled candidates");
    assert!(keys
        .iter()
        .all(|key| matches!(key, SpoolSubjectKey::V4Candidate { .. })));
    let mut prepared = Vec::new();
    for key in keys {
        let mut subject_records = spool.take_subject_records(&key).unwrap();
        assert_eq!(subject_records.len(), 1);
        let record = subject_records.remove(0);
        prepared.push((key, record.payload, record.block_number, record.log_index));
    }
    let mut store = DbPoolSyncStore::new(&updater, exchange_id);
    let fold_baseline = ledger.records().unwrap().len();
    let outcome = store
        .fold_atomically(&mut |tx| {
            let mut discoveries = Vec::new();
            for (key, payload, block, log_index) in &prepared {
                let subject = events.fold_discovery(key, payload, tx)?;
                let event = PoolSyncEvent::new(subject, *block, *log_index, payload.clone())
                    .with_discovery(subject);
                events.fold_subject_events(subject, &[event], None, tx)?;
                tx.register(&[subject])
                    .map_err(|error| AdapterError::Other(format!("register failed: {error}")))?;
                discoveries.push(subject);
            }
            Ok(FoldOutcome {
                traces: Vec::new(),
                discoveries,
                advancing: Vec::new(),
                late: Vec::new(),
                applied: 2,
            })
        })
        .expect("both discoveries commit in one fold transaction");
    assert_eq!(outcome.discoveries.len(), 2);
    assert_ne!(
        outcome.discoveries[0], outcome.discoveries[1],
        "distinct new pools get distinct named subjects"
    );
    assert_eq!(managed_pool_rows(&path), vec![1, 2, 3]);
    let records = ledger.records().unwrap();
    let fold_captured = &records[fold_baseline..];
    let begins = fold_captured
        .iter()
        .filter(|record| record.normalized_sql.starts_with("BEGIN"))
        .count();
    assert_eq!(
        begins, 1,
        "two new creations share one commit-fold transaction: {fold_captured:?}"
    );
}

/// Receipt duplicate checks for a scan load exchange evidence once
/// instead of issuing a point query per event (millions of events at live
/// scale).
#[test]
fn receipt_verdict_cache_loads_once_for_a_scan_of_many_positions() {
    let keys = vec![(1_i64, key(0x02))];
    let (_dir, path, exchange_id) = seeded(&keys);
    {
        let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
        updater
            .register_pool_sync_subjects(exchange_id, &[subject(1)])
            .unwrap();
        updater
            .begin_pool_snapshot_batch(exchange_id, &[subject(1)])
            .unwrap();
        updater
            .commit_pool_snapshot_batch(exchange_id, pin(100), &[subject(1)])
            .unwrap();
    }
    let (ledger, _state) = LedgerDb::open_for_writes(&path).unwrap();
    let updater = PoolUpdaterDb::borrow_fixture(ledger.db());
    let store = DbPoolSyncStore::new(&updater, exchange_id);
    let baseline = ledger.records().unwrap().len();

    for log_index in 0..200 {
        let verdict = store
            .receipt_verdict(subject(1), EventPosition::new(101, log_index), pin(100))
            .unwrap();
        assert_eq!(verdict, ReceiptVerdict::Absent);
    }

    let records = ledger.records().unwrap();
    let captured = &records[baseline..];
    assert!(
        captured.len() <= 4,
        "200 receipt checks cost a bounded load, not 200 point queries: {captured:?}"
    );
    assert!(
        captured.iter().all(|record| {
            !(record.normalized_sql.starts_with("SELECT")
                && record
                    .normalized_sql
                    .contains("FROM pool_sync_event_receipts")
                && record.normalized_sql.contains("subject_id = ?"))
        }),
        "the receipt cache never falls back to per-event point SELECTs: {captured:?}"
    );
}

/// B3-C2: a creation write that rolls back must leave the instance exactly as
/// the database is — no speculative identity — so the SAME instance's retry
/// writes the row instead of skipping it and failing the registration.
#[test]
#[expect(clippy::too_many_lines)]
fn a_rolled_back_creation_is_retried_by_the_same_instance() {
    let keys = vec![(1_i64, key(0x02))];
    let (_dir, path, exchange_id) = seeded(&keys);
    let new_key = key(0x07);
    let state = stub_state(
        90,
        vec![
            stub_pool(key(0x02), vec![(-60, 100, -100), (60, 100, 100)]),
            stub_pool(new_key.clone(), vec![(-300, 100, -100), (300, 100, 100)]),
        ],
    );
    let stub = StubNode::spawn(state);
    let lane = Lane::new(path.clone(), stub, exchange_id, keys.clone());
    assert!(matches!(lane.step().0, StepOutcome::Snapshotted { .. }));
    {
        let mut state = lane.stub.state();
        state.latest = 100;
        state.finalized = 98;
        state.logs.push(v4_initialize_log(
            MANAGER,
            &new_key,
            U256::from(1_u8) << 96,
            0,
            95,
            1,
        ));
    }

    let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
    let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
    let mut events = V4PoolEvents::new(
        &updater,
        Arc::new(provider(&lane.stub)),
        exchange_id,
        CHAIN,
        MANAGER,
        FEE_DENOMINATOR,
        MAX_BLOCKS_PER_REQUEST,
    )
    .unwrap();
    let scan_creation = |events: &mut V4PoolEvents<'_>, exchange_id: i64| {
        let mut spool = ScanSpool::acquire_with_budget(exchange_id, 8);
        assert_eq!(
            events
                .scan_window(90, pin(100), None, &mut spool)
                .unwrap()
                .expect("the production V4 scan writes its window spool"),
            90
        );
        let key = spool
            .subjects_ordered()
            .into_iter()
            .find(|key| matches!(key, SpoolSubjectKey::V4Candidate { .. }))
            .expect("the unregistered Initialize is a spooled candidate");
        let mut records = spool.take_subject_records(&key).unwrap();
        assert_eq!(records.len(), 1);
        assert!(records[0].is_discovery);
        let record = records.remove(0);
        (key, record.payload, record.block_number, record.log_index)
    };
    let mut store = DbPoolSyncStore::new(&updater, exchange_id);
    let (first_key, first_payload, first_block, first_log) =
        scan_creation(&mut events, exchange_id);
    assert_eq!(
        managed_pool_rows(&path),
        vec![1],
        "the scan writes no main-DB pool row"
    );
    let rolled_back = store.fold_atomically(&mut |tx| {
        let subject = events.fold_discovery(&first_key, &first_payload, tx)?;
        let event = PoolSyncEvent::new(subject, first_block, first_log, first_payload.clone())
            .with_discovery(subject);
        events.fold_subject_events(subject, &[event], None, tx)?;
        tx.register(&[subject])
            .map_err(|error| AdapterError::Other(format!("register failed: {error}")))?;
        Err::<FoldOutcome, AdapterError>(AdapterError::Other(String::from(
            "simulated crash mid-window",
        )))
    });
    assert!(rolled_back.is_err(), "the simulated crash aborts the fold");
    // ADR-119 W8: a crash or failure mid-window leaves zero managed-pool,
    // base, detail, cursor or receipt rows from the uncommitted creation.
    assert_eq!(
        managed_pool_rows(&path),
        vec![1],
        "the rolled-back fold leaves zero pool_manager rows"
    );
    assert_eq!(
        detail_row_count(&path, 2),
        0,
        "the rolled-back fold wrote no detail row"
    );
    assert_eq!(cursor_opt(&path, 2), None, "and no cursor");

    // The same instance retries: the aborted fold promoted no speculative
    // identity, so the pool is still a creation and the retry names id 2.
    let (retry_key, retry_payload, retry_block, retry_log) =
        scan_creation(&mut events, exchange_id);
    let outcome = store
        .fold_atomically(&mut |tx| {
            let subject = events.fold_discovery(&retry_key, &retry_payload, tx)?;
            let event = PoolSyncEvent::new(subject, retry_block, retry_log, retry_payload.clone())
                .with_discovery(subject);
            events.fold_subject_events(subject, &[event], None, tx)?;
            tx.register(&[subject])
                .map_err(|error| AdapterError::Other(format!("register failed: {error}")))?;
            Ok(FoldOutcome {
                traces: Vec::new(),
                discoveries: vec![subject],
                advancing: Vec::new(),
                late: Vec::new(),
                applied: 1,
            })
        })
        .expect("the retry commits the discovery atomically");
    assert_eq!(outcome.discoveries, vec![subject(2)]);
    events.fold_committed();
    assert_eq!(managed_pool_rows(&path), vec![1, 2]);
    assert_eq!(
        detail_row_count(&path, 2),
        1,
        "the retry wrote the detail row for the id the door named"
    );
    assert!(
        events.identity_for(2).is_some(),
        "the committed row answers the read half's identity lookup"
    );
}

/// B3-C1: two deliveries of one new pool's `Initialize` must name ONE subject, so
/// the coordinator's position dedupe collapses them into a single creation — one
/// row, one cursor, one snapshot, and no split identity.
#[test]
fn a_repeated_new_initialize_creates_one_pool() {
    let keys = vec![(1_i64, key(0x02))];
    let (_dir, path, exchange_id) = seeded(&keys);
    let new_key = key(0x07);
    let state = stub_state(
        90,
        vec![
            stub_pool(key(0x02), vec![(-60, 100, -100), (60, 100, 100)]),
            stub_pool(new_key.clone(), vec![(-300, 100, -100), (300, 100, 100)]),
        ],
    );
    let stub = StubNode::spawn(state);
    let lane = Lane::new(path.clone(), stub, exchange_id, keys.clone());
    assert!(matches!(lane.step().0, StepOutcome::Snapshotted { .. }));

    {
        let mut state = lane.stub.state();
        state.latest = 100;
        state.finalized = 98;
        for _ in 0..2 {
            state.logs.push(v4_initialize_log(
                MANAGER,
                &new_key,
                U256::from(1_u8) << 96,
                0,
                95,
                1,
            ));
        }
    }
    let (_outcome, trace) = lane.step();

    assert_eq!(
        applied(&trace),
        vec![(2, 95, 1)],
        "one creation, not two discoveries: {trace:?}"
    );
    assert!(
        has(
            &trace,
            &CoordinatorTrace::EventDuplicateSkipped {
                subject: subject(2),
                block_number: 95,
                log_index: 1,
            }
        ),
        "the second copy is a duplicate of the same subject: {trace:?}"
    );
    assert_eq!(
        managed_pool_rows(&path),
        vec![1, 2],
        "exactly one row for the one new pool"
    );
    assert_eq!(
        cursor(&path, 2),
        (String::from("catching_up"), Some(100), Some(100))
    );

    {
        let mut state = lane.stub.state();
        state.latest = 110;
        state.finalized = 108;
    }
    assert_eq!(lane.step().0, StepOutcome::CaughtUpOnly { head: pin(110) });
    assert_eq!(
        cursor(&path, 2),
        (String::from("ready"), Some(100), Some(110))
    );
    assert_eq!(tick_rows(&path, 2), vec![-300, 300]);
    assert!(lane.report().is_complete_for(pin(110)));
}

/// ADR-119 W7: the fold reads the base map through the transaction connection
/// and re-reads the family marker inside the same transaction, so a committed
/// family write between scan and fold is part of the base the movement folds
/// onto instead of being overwritten by a stale scan-time map cache.
#[test]
fn a_concurrent_family_write_between_the_scan_and_the_apply_is_folded_on() {
    let keys = vec![(1_i64, key(0x02))];
    let (_dir, path, exchange_id) = seeded(&keys);
    let state = stub_state(
        90,
        vec![stub_pool(key(0x02), vec![(-60, 100, -100), (60, 100, 100)])],
    );
    let stub = StubNode::spawn(state);
    let lane = Lane::new(path.clone(), stub, exchange_id, keys.clone());
    assert!(matches!(lane.step().0, StepOutcome::Snapshotted { .. }));
    {
        let mut state = lane.stub.state();
        state.latest = 100;
        state.finalized = 98;
        state.logs.push(v4_modify_liquidity_log(
            MANAGER,
            v4_pool_id(&key(0x02)),
            -120,
            120,
            50,
            95,
            1,
        ));
    }

    let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
    let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
    let mut events = V4PoolEvents::new(
        &updater,
        Arc::new(provider(&lane.stub)),
        exchange_id,
        CHAIN,
        MANAGER,
        FEE_DENOMINATOR,
        MAX_BLOCKS_PER_REQUEST,
    )
    .unwrap();
    let scanned = events.scan_events(90, pin(100)).unwrap().into_events();
    assert_eq!(scanned.len(), 1, "the scan names the movement");

    // A concurrent family writer stamps a different position and a different tick.
    {
        let mut ticks: hashbrown::HashMap<i32, ApplyLiquidityAtTick> = hashbrown::HashMap::new();
        ticks.insert(
            180,
            ApplyLiquidityAtTick {
                liquidity_net: 77,
                liquidity_gross: alloy::primitives::U128::from(77_u64),
                block: 97,
            },
        );
        let concurrent = LiquidityWriteSet {
            pool_id: 1,
            tick_spacing: 60,
            tick_data: ticks,
            drained_ticks: Vec::new(),
            drained_pool: false,
            last_event: Some(BlockLog {
                block: 97,
                log_index: 4,
            }),
        };
        let guard = fixture.lock();
        pool_sync_family::apply_v4_liquidity_delta(&guard, &concurrent)
            .expect("the concurrent writer commits");
    }
    assert!(tick_rows(&path, 1).contains(&180));

    let mut store = DbPoolSyncStore::new(&updater, exchange_id);
    let event = scanned[0].clone();
    store
        .fold_atomically(&mut |tx| {
            events.fold_subject_events(
                event.subject(),
                std::slice::from_ref(&event),
                Some(90),
                tx,
            )?;
            Ok(FoldOutcome {
                traces: Vec::new(),
                discoveries: Vec::new(),
                advancing: Vec::new(),
                late: Vec::new(),
                applied: 1,
            })
        })
        .expect("the transaction-connection fold applies to the current base");
    assert!(
        tick_rows(&path, 1).contains(&180),
        "the concurrent writer's row survives in the folded base"
    );
    assert!(
        tick_rows(&path, 1).contains(&-120) && tick_rows(&path, 1).contains(&120),
        "the movement folded onto that current base"
    );
    assert_eq!(
        marker(&path, 1),
        Some((95, 1)),
        "the movement stamped its own marker after the in-transaction fence"
    );
}

/// B3-C7: a log of a SCANNED kind that states no complete position is refused
/// rather than dropped, because the coordinator sequences by
/// `(block_number, log_index)` and dropping it would certify coverage over a
/// movement that was never sequenced. A log of an UNRELATED kind without a
/// position is still skipped: it makes no claim this family certifies.
#[test]
fn a_matching_log_without_its_position_refuses_the_chunk() {
    let cases: Vec<(&str, serde_json::Value, &str)> = vec![
        (
            "ModifyLiquidity",
            v4_modify_liquidity_log(MANAGER, v4_pool_id(&key(0x02)), -120, 120, 50, 95, 1),
            "blockNumber",
        ),
        (
            "ModifyLiquidity",
            v4_modify_liquidity_log(MANAGER, v4_pool_id(&key(0x02)), -120, 120, 50, 95, 1),
            "logIndex",
        ),
        (
            "Initialize",
            v4_initialize_log(MANAGER, &key(0x07), U256::from(1_u8) << 96, 0, 95, 1),
            "logIndex",
        ),
    ];
    for (kind, log, field) in cases {
        let keys = vec![(1_i64, key(0x02))];
        let (_dir, path, exchange_id) = seeded(&keys);
        let state = stub_state(
            90,
            vec![stub_pool(key(0x02), vec![(-60, 100, -100), (60, 100, 100)])],
        );
        let stub = StubNode::spawn(state);
        let lane = Lane::new(path.clone(), stub, exchange_id, keys.clone());
        assert!(matches!(lane.step().0, StepOutcome::Snapshotted { .. }));
        {
            let mut state = lane.stub.state();
            state.latest = 100;
            state.finalized = 98;
            let mut log = log;
            log[field] = serde_json::Value::Null;
            state.logs.push(log);
        }

        let error = lane
            .try_step()
            .expect_err("a positionless matching log refuses the chunk");
        let CoordinatorError::Adapter(AdapterError::Other(message)) = error else {
            unreachable!("expected an adapter refusal for {kind}, got {error:?}");
        };
        assert!(
            message.contains(kind) && message.contains("no complete position"),
            "the refusal names the kind and the missing position: {message}"
        );
        assert!(
            message.contains(field),
            "the refusal states which half of the position is missing: {message}"
        );
        assert_eq!(
            tick_rows(&path, 1),
            vec![-60, 60],
            "{kind}: nothing was folded"
        );
        assert_eq!(
            receipts(&path, 1),
            Vec::<(i64, i64)>::new(),
            "{kind}: no receipt was recorded"
        );
        assert_eq!(
            cursor(&path, 1),
            (String::from("catching_up"), Some(90), Some(90)),
            "{kind}: coverage never advanced over the dropped log"
        );
    }
}

/// B3-C6 (consumer half) under ADR-119 W7: a concurrent snapshot-style
/// replacement between scan and fold is read inside the fold transaction and
/// re-stamped by the movement rather than being overwritten by a stale cache.
#[test]
fn a_concurrent_snapshot_replacement_between_the_scan_and_the_apply_is_folded_on() {
    let keys = vec![(1_i64, key(0x02))];
    let (_dir, path, exchange_id) = seeded(&keys);
    let state = stub_state(
        90,
        vec![stub_pool(key(0x02), vec![(-60, 100, -100), (60, 100, 100)])],
    );
    let stub = StubNode::spawn(state);
    let lane = Lane::new(path.clone(), stub, exchange_id, keys.clone());
    assert!(matches!(lane.step().0, StepOutcome::Snapshotted { .. }));
    {
        let mut state = lane.stub.state();
        state.latest = 100;
        state.finalized = 98;
        state.logs.push(v4_modify_liquidity_log(
            MANAGER,
            v4_pool_id(&key(0x02)),
            -120,
            120,
            50,
            95,
            1,
        ));
    }

    let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
    let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
    let mut events = V4PoolEvents::new(
        &updater,
        Arc::new(provider(&lane.stub)),
        exchange_id,
        CHAIN,
        MANAGER,
        FEE_DENOMINATOR,
        MAX_BLOCKS_PER_REQUEST,
    )
    .unwrap();
    let scanned = events.scan_events(90, pin(100)).unwrap().into_events();
    assert_eq!(scanned.len(), 1, "the scan names the movement");

    // A concurrent SNAPSHOT-style replacement: a different map, a moved marker.
    {
        let mut ticks: hashbrown::HashMap<i32, ApplyLiquidityAtTick> = hashbrown::HashMap::new();
        ticks.insert(
            240,
            ApplyLiquidityAtTick {
                liquidity_net: 11,
                liquidity_gross: alloy::primitives::U128::from(11_u64),
                block: 97,
            },
        );
        let guard = fixture.lock();
        pool_sync_family::replace_v4_liquidity_map(
            &guard,
            1,
            &ticks,
            BlockLog {
                block: 97,
                log_index: 2,
            },
        )
        .expect("the concurrent replacement commits");
    }
    assert_eq!(
        tick_rows(&path, 1),
        vec![240],
        "the replacement replaced the map"
    );

    let mut store = DbPoolSyncStore::new(&updater, exchange_id);
    let event = scanned[0].clone();
    store
        .fold_atomically(&mut |tx| {
            events.fold_subject_events(
                event.subject(),
                std::slice::from_ref(&event),
                Some(90),
                tx,
            )?;
            Ok(FoldOutcome {
                traces: Vec::new(),
                discoveries: Vec::new(),
                advancing: Vec::new(),
                late: Vec::new(),
                applied: 1,
            })
        })
        .expect("the transaction-connection fold applies on the replaced map");
    assert!(
        tick_rows(&path, 1).contains(&240),
        "the concurrent replacement survives in the folded base"
    );
    assert_eq!(
        marker(&path, 1),
        Some((95, 1)),
        "the movement stamped its own marker after the in-transaction fence"
    );
}
