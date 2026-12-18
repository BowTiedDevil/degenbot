//! ADR-119 W7/W8 contract fixtures: streaming windows, the ephemeral scan
//! spool, commit-time discovery naming, one-pool-at-a-time transaction folds,
//! bounded cursor writes, and subchunk/cross-window reorg continuity.
#![expect(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use alloy::primitives::{Address, B256, U256};
use common::bootstrap_node::{
    block_hash, v4_initialize_log, v4_modify_liquidity_log, StubNode, StubState, StubV4Pool,
};
use degenbot_core::runtime::get_runtime;
use degenbot_db::fixture::FixtureDb;
use degenbot_db::sql_ledger::LedgerDb;
use degenbot_db::sync::{BlockCoordinate, PoolSubject};
use degenbot_db::PoolUpdaterDb;
use degenbot_pool_updater::{
    AdapterError, AlloyLiquidityLogSource, CoordinatorError, CoordinatorTrace, DbPoolSyncStore,
    LiquidityLogSource, PoolSyncAdapter, PoolSyncCoordinator, ScanReceipt, ScanSpool,
    ScanSpoolCodec, SnapshotRead, SpoolRecord, SpoolSubjectKey, StepOutcome, V4ChainAdapter,
    V4EventHalf, V4EventPayload, V4PoolEvents, V4ReadIdentity, V4SnapshotReadPlan,
};
use degenbot_pools::{v4_pool_id, V4PoolKey};
use degenbot_rpc::provider::AlloyProvider;
use rusqlite::{params, Connection};
use tempfile::TempDir;

const CHAIN: i64 = 1;
const MANAGER: Address = Address::repeat_byte(0xcc);
const FEE_DENOMINATOR: i64 = 1_000_000;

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
    pool.sqrt_price_x96 = U256::from(1_u8) << 96;
    pool.liquidity = 100;
    pool.ticks = ticks;
    pool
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

fn seeded(keys: &[(i64, V4PoolKey)]) -> (TempDir, PathBuf, i64) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("streaming-spool.db");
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

fn provider(stub: &StubNode) -> AlloyProvider {
    get_runtime()
        .block_on(AlloyProvider::new(&stub.url, 3))
        .unwrap()
}

fn stub_state(head: u64, pools: Vec<StubV4Pool>) -> StubState {
    let mut state = StubState::new(CHAIN as u64, head - 2, Vec::new());
    state.honor_log_address_filter = true;
    state.v4_pools = pools;
    state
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

fn pool_cursor(path: &Path, pool_id: i64) -> Option<(String, Option<i64>, Option<i64>)> {
    let conn = Connection::open(path).unwrap();
    conn.query_row(
        "SELECT state, snapshot_block, synced_through_block FROM pool_sync_cursors \
         WHERE subject_kind = 'pool' AND subject_id = ?1",
        params![pool_id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )
    .ok()
}

fn cursor(path: &Path, managed_pool_id: i64) -> Option<(String, Option<i64>, Option<i64>)> {
    let conn = Connection::open(path).unwrap();
    conn.query_row(
        "SELECT state, snapshot_block, synced_through_block FROM pool_sync_cursors \
         WHERE subject_kind = 'managed_pool' AND subject_id = ?1",
        params![managed_pool_id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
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

fn detail_count(path: &Path, managed_pool_id: i64) -> i64 {
    let conn = Connection::open(path).unwrap();
    conn.query_row(
        "SELECT COUNT(*) FROM uniswap_v4_pools WHERE managed_pool_id = ?1",
        params![managed_pool_id],
        |row| row.get(0),
    )
    .unwrap()
}

struct StepConfig {
    batch_limit: usize,
    chunk_blocks: u64,
    spool_budget: usize,
    max_blocks_per_request: u64,
}

impl Default for StepConfig {
    fn default() -> Self {
        Self {
            batch_limit: 8,
            chunk_blocks: 100_000,
            spool_budget: 256,
            max_blocks_per_request: 10_000,
        }
    }
}

#[expect(clippy::result_large_err)]
fn step_with(
    path: &Path,
    stub: &StubNode,
    exchange_id: i64,
    keys: &[(i64, V4PoolKey)],
    config: &StepConfig,
) -> Result<(StepOutcome, Vec<CoordinatorTrace>), CoordinatorError> {
    let (fixture, _state) = FixtureDb::open_for_writes(path).unwrap();
    let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
    let provider = provider(stub);
    let events = V4PoolEvents::new(
        &updater,
        Arc::new(provider.clone()),
        exchange_id,
        CHAIN,
        MANAGER,
        FEE_DENOMINATOR,
        config.max_blocks_per_request,
    )
    .unwrap();
    let identities: Vec<V4ReadIdentity> = keys
        .iter()
        .map(|(id, key_value)| {
            V4ReadIdentity::new(*id, MANAGER, key_value.clone(), v4_pool_id(key_value))
        })
        .collect();
    let adapter = V4ChainAdapter::new(
        provider,
        CHAIN as u64,
        V4SnapshotReadPlan::new(8, 1, 64, 8).unwrap(),
        identities,
        events,
    )
    .unwrap();
    let store = DbPoolSyncStore::new(&updater, exchange_id);
    let known: Vec<PoolSubject> = keys.iter().map(|(id, _)| subject(*id)).collect();
    let mut coordinator =
        PoolSyncCoordinator::new(adapter, store, exchange_id, config.batch_limit, &known)
            .unwrap()
            .with_catch_up_chunk_blocks(config.chunk_blocks)
            .with_spool_memory_budget(config.spool_budget);
    let outcome = coordinator.step()?;
    Ok((outcome, coordinator.trace().to_vec()))
}

fn has_trace(trace: &[CoordinatorTrace], predicate: impl Fn(&CoordinatorTrace) -> bool) -> bool {
    trace.iter().any(predicate)
}

fn topics_of(params: &serde_json::Value) -> Vec<B256> {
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

/// V4 empty-live discovery requests only Initialize logs.
#[test]
fn v4_discovery_requests_only_initialize_logs() {
    let new_key = key(0x07);
    let (_dir, path, exchange_id) = seeded(&[]);
    let mut state = stub_state(
        90,
        vec![stub_pool(
            new_key.clone(),
            vec![(-60, 100, -100), (60, 100, 100)],
        )],
    );
    state.latest = 90;
    state.finalized = 88;
    state.logs.push(v4_initialize_log(
        MANAGER,
        &new_key,
        U256::from(1_u8) << 96,
        0,
        80,
        1,
    ));
    let stub = StubNode::spawn(state);
    let (outcome, _trace) =
        step_with(&path, &stub, exchange_id, &[], &StepConfig::default()).unwrap();
    assert!(matches!(outcome, StepOutcome::Snapshotted { .. }));
    let requests = stub.state().get_logs.clone();
    assert!(!requests.is_empty(), "the discovery scan issued a request");
    let initialize = degenbot_decoders::pool_created_decoder::V4_INITIALIZE_TOPIC;
    for params in &requests {
        assert_eq!(
            topics_of(params),
            vec![initialize],
            "empty-live discovery asks only for Initialize logs: {params}"
        );
    }
    assert_eq!(managed_pool_rows(&path), vec![1]);
}

#[expect(clippy::doc_markdown)]
/// Two V4 passes over a lookback window: pass 1 receipts the
/// ModifyLiquidity position; pass 2 re-offers it and skips it from the durable
/// receipt rather than marking the pool ResnapshotRequired.
#[test]
fn two_pass_v4_receipted_movement_lookback_keeps_receipts_and_does_not_resnapshot() {
    let keys = vec![(1_i64, key(0x02))];
    let (_dir, path, exchange_id) = seeded(&keys);
    let state = stub_state(
        90,
        vec![stub_pool(key(0x02), vec![(-60, 100, -100), (60, 100, 100)])],
    );
    let stub = StubNode::spawn(state);
    step_with(&path, &stub, exchange_id, &keys, &StepConfig::default()).unwrap();
    let pool_id = v4_pool_id(&key(0x02));
    {
        let mut state = stub.state();
        state.latest = 100;
        state.finalized = 98;
        state
            .logs
            .push(v4_modify_liquidity_log(MANAGER, pool_id, -60, 60, 1, 95, 1));
    }
    let (outcome, trace) =
        step_with(&path, &stub, exchange_id, &keys, &StepConfig::default()).unwrap();
    assert_eq!(outcome, StepOutcome::CaughtUpOnly { head: pin(100) });
    assert!(
        has_trace(&trace, |entry| matches!(
            entry,
            CoordinatorTrace::EventApplied {
                subject: PoolSubject::ManagedPool { id: 1 },
                block_number: 95,
                log_index: 1
            }
        )),
        "pass 1 sequences the movement: {trace:?}"
    );
    assert!(!has_trace(&trace, |entry| matches!(
        entry,
        CoordinatorTrace::PoolsMarkedResnapshotRequired { .. }
    )));
    assert_eq!(receipts(&path, 1), vec![(95, 1)]);

    {
        let mut state = stub.state();
        state.latest = 110;
        state.finalized = 108;
    }
    let (outcome, trace) =
        step_with(&path, &stub, exchange_id, &keys, &StepConfig::default()).unwrap();
    assert_eq!(outcome, StepOutcome::CaughtUpOnly { head: pin(110) });
    assert!(
        has_trace(&trace, |entry| matches!(
            entry,
            CoordinatorTrace::EventDuplicateSkipped {
                subject: PoolSubject::ManagedPool { id: 1 },
                block_number: 95,
                log_index: 1
            }
        )),
        "pass 2 sees the durable receipt for the movement: {trace:?}"
    );
    assert!(
        !has_trace(&trace, |entry| matches!(
            entry,
            CoordinatorTrace::PoolsMarkedResnapshotRequired { .. }
                | CoordinatorTrace::EventLateArrivalResnapshotRequired { .. }
        )),
        "the lookback rescan must not classify the receipted movement as late: {trace:?}"
    );
    assert_eq!(receipts(&path, 1), vec![(95, 1)]);
    assert_eq!(
        cursor(&path, 1),
        Some((String::from("ready"), Some(90), Some(110)))
    );
}

/// Bounded streaming: V4 large explicit range consumes multiple RPC chunks
/// into a spool whose in-memory batch stays fixed while records overflow to
/// temporary storage.
#[test]
fn v4_large_range_streams_bounded_chunks_into_spilling_spool() {
    let keys = vec![(1_i64, key(0x02))];
    let (_dir, path, exchange_id) = seeded(&keys);
    let state = stub_state(
        200,
        vec![stub_pool(key(0x02), vec![(-60, 100, -100), (60, 100, 100)])],
    );
    let stub = StubNode::spawn(state);
    // Snapshot once so the scan is live catch-up and the logs decode.
    step_with(&path, &stub, exchange_id, &keys, &StepConfig::default()).unwrap();
    {
        let mut state = stub.state();
        state.latest = 200;
        state.finalized = 198;
        for (i, block) in (101..=190).step_by(10).enumerate() {
            state.logs.push(v4_modify_liquidity_log(
                MANAGER,
                v4_pool_id(&key(0x02)),
                -60,
                60,
                1,
                block,
                i as u64 + 1,
            ));
        }
    }
    let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
    let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
    let mut events = V4PoolEvents::new(
        &updater,
        Arc::new(provider(&stub)),
        exchange_id,
        CHAIN,
        MANAGER,
        FEE_DENOMINATOR,
        5,
    )
    .unwrap();
    let mut spool = ScanSpool::acquire_with_budget(exchange_id, 2);
    let scanned = events
        .scan_window(100, pin(200), None, &mut spool)
        .unwrap()
        .expect("production spooled scan");
    assert_eq!(scanned, 100);
    assert!(
        spool.chunk_count() > 1,
        "the explicit range was consumed in bounded RPC chunks"
    );
    assert_eq!(spool.logs_seen(), 9);
    assert_eq!(spool.record_count(), 9);
    assert!(
        spool.overflowed(),
        "nine records overflowed a two-record batch"
    );
    assert!(spool.in_memory_records() <= 2);
    assert!(spool.peak_memory_records() <= 2);
    assert_eq!(spool.continuity().len(), spool.chunk_count());
    let keys = spool.subjects_ordered();
    let records = spool.take_subject_records(&keys[0]).unwrap();
    assert_eq!(records.len(), 9, "all spilled V4 records decode back");
    assert!(records
        .iter()
        .all(|record| matches!(&record.payload, V4EventPayload::Liquidity(_))));
}

/// A zero-delta V4 `ModifyLiquidity` moves no state and is skipped at decode:
/// no spool record, no receipt, and no apply trace, while coverage still
/// advances to the head.
#[test]
fn v4_zero_delta_modify_liquidity_is_not_spooled_or_receipted() {
    let keys = vec![(1_i64, key(0x02))];
    let (_dir, path, exchange_id) = seeded(&keys);
    let state = stub_state(
        90,
        vec![stub_pool(key(0x02), vec![(-60, 100, -100), (60, 100, 100)])],
    );
    let stub = StubNode::spawn(state);
    step_with(&path, &stub, exchange_id, &keys, &StepConfig::default()).unwrap();
    {
        let mut state = stub.state();
        state.latest = 100;
        state.finalized = 98;
        state.logs.push(v4_modify_liquidity_log(
            MANAGER,
            v4_pool_id(&key(0x02)),
            -60,
            60,
            0,
            95,
            1,
        ));
    }
    let (outcome, trace) =
        step_with(&path, &stub, exchange_id, &keys, &StepConfig::default()).unwrap();
    assert_eq!(outcome, StepOutcome::CaughtUpOnly { head: pin(100) });
    assert!(
        !has_trace(&trace, |entry| matches!(
            entry,
            CoordinatorTrace::EventApplied { .. }
        )),
        "the zero-delta movement is never sequenced: {trace:?}"
    );
    assert_eq!(receipts(&path, 1), Vec::<(i64, i64)>::new());
    assert_eq!(
        cursor(&path, 1),
        Some((String::from("ready"), Some(90), Some(100)))
    );
}

#[expect(clippy::doc_markdown)]
/// Per-pool V4 liquidity backfill filters server-side by the indexed pool id
/// (topic[1]), so the node never returns another pool's ModifyLiquidity events
/// for the caller to decode and discard.
#[test]
fn per_pool_v4_liquidity_fetch_filters_by_pool_id_topic() {
    let pool_id = v4_pool_id(&key(0x02));
    let other_id = v4_pool_id(&key(0x03));
    let mut state = stub_state(90, Vec::new());
    state
        .logs
        .push(v4_modify_liquidity_log(MANAGER, pool_id, -60, 60, 1, 95, 1));
    state.logs.push(v4_modify_liquidity_log(
        MANAGER, other_id, -60, 60, 2, 96, 1,
    ));
    let stub = StubNode::spawn(state);
    let source = AlloyLiquidityLogSource::new(Arc::new(provider(&stub)), 1_000);
    let events = source
        .fetch_v4_liquidity_events(MANAGER, pool_id, 90, 100)
        .unwrap();
    assert_eq!(
        events.len(),
        1,
        "only the requested pool's event survives the fetch/decode"
    );
    let requests = stub.state().get_logs.clone();
    assert_eq!(requests.len(), 1, "the range fits one chunked request");
    let topics = requests[0][0]["topics"].to_string();
    assert!(
        topics.contains(&pool_id.to_string()),
        "the request filters topic[1] to the pool id: {requests:?}"
    );
    assert!(
        topics.contains(
            &degenbot_decoders::v4_modify_liquidity_decoder::V4_MODIFY_LIQUIDITY_TOPIC.to_string()
        ),
        "the request filters topic[0] to ModifyLiquidity: {requests:?}"
    );
}

/// Dense V4 window: one touched pool's map is read on the transaction
/// connection at a time; marker reads and map reads all occur inside the one
/// fold transaction, with no nested store-handle lock.
#[test]
#[expect(clippy::too_many_lines)]
fn dense_window_folds_one_pool_map_at_a_time_inside_one_transaction() {
    let keys: Vec<(i64, V4PoolKey)> = (1_i64..=5)
        .map(|id| (id, key(u8::try_from(id + 1).unwrap())))
        .collect();
    let (_dir, path, exchange_id) = seeded(&keys);
    let pools: Vec<StubV4Pool> = keys
        .iter()
        .map(|(_, key_value)| stub_pool(key_value.clone(), vec![(-60, 100, -100), (60, 100, 100)]))
        .collect();
    let state = stub_state(90, pools);
    let stub = StubNode::spawn(state);
    step_with(
        &path,
        &stub,
        exchange_id,
        &keys,
        &StepConfig {
            batch_limit: 5,
            ..StepConfig::default()
        },
    )
    .unwrap();
    {
        let mut state = stub.state();
        state.latest = 100;
        state.finalized = 98;
        for (i, (_, key_value)) in keys.iter().enumerate() {
            state.logs.push(v4_modify_liquidity_log(
                MANAGER,
                v4_pool_id(key_value),
                -60,
                60,
                50,
                95,
                i as u64 + 1,
            ));
        }
    }
    let (ledger, _state) = LedgerDb::open_for_writes(&path).unwrap();
    let updater = PoolUpdaterDb::borrow_fixture(ledger.db());
    let provider = provider(&stub);
    let events = V4PoolEvents::new(
        &updater,
        Arc::new(provider.clone()),
        exchange_id,
        CHAIN,
        MANAGER,
        FEE_DENOMINATOR,
        10_000,
    )
    .unwrap();
    let identities: Vec<V4ReadIdentity> = keys
        .iter()
        .map(|(id, key_value)| {
            V4ReadIdentity::new(*id, MANAGER, key_value.clone(), v4_pool_id(key_value))
        })
        .collect();
    let adapter = V4ChainAdapter::new(
        provider,
        CHAIN as u64,
        V4SnapshotReadPlan::new(8, 1, 64, 8).unwrap(),
        identities,
        events,
    )
    .unwrap();
    let store = DbPoolSyncStore::new(&updater, exchange_id);
    let known: Vec<PoolSubject> = keys.iter().map(|(id, _)| subject(*id)).collect();
    let mut coordinator = PoolSyncCoordinator::new(adapter, store, exchange_id, 5, &known)
        .unwrap()
        .with_spool_memory_budget(2);
    let baseline = ledger.records().unwrap().len();
    let outcome = coordinator.step().unwrap();
    assert_eq!(outcome, StepOutcome::CaughtUpOnly { head: pin(100) });
    let records = ledger.records().unwrap();
    let captured = &records[baseline..];
    let begin = captured
        .iter()
        .position(|record| record.normalized_sql.starts_with("BEGIN"))
        .expect("one fold transaction began");
    let end = captured
        .iter()
        .rposition(|record| record.normalized_sql.starts_with("COMMIT"))
        .expect("the fold transaction committed");
    let map_selects: Vec<usize> = captured
        .iter()
        .enumerate()
        .filter(|(_, record)| {
            record.normalized_sql.starts_with("SELECT")
                && record
                    .normalized_sql
                    .contains("FROM managed_pool_liquidity_positions")
        })
        .map(|(index, _)| index)
        .collect();
    let marker_selects: Vec<usize> = captured
        .iter()
        .enumerate()
        .filter(|(_, record)| {
            record.normalized_sql.starts_with("SELECT")
                && record.normalized_sql.contains("FROM uniswap_v4_pools")
                && record.normalized_sql.contains("managed_pool_id = ?")
        })
        .map(|(index, _)| index)
        .collect();
    assert_eq!(
        map_selects.len(),
        5,
        "one on-connection map read per touched pool: {captured:?}"
    );
    assert_eq!(
        marker_selects.len(),
        10,
        "each touched pool re-reads its marker before the write: {captured:?}"
    );
    assert!(
        map_selects
            .iter()
            .all(|index| *index > begin && *index < end),
        "every map read runs on the open transaction connection"
    );
    assert!(
        marker_selects
            .iter()
            .all(|index| *index > begin && *index < end),
        "every marker fence read runs on the open transaction connection"
    );
    let cursor_updates = captured
        .iter()
        .filter(|record| {
            record
                .normalized_sql
                .starts_with("UPDATE pool_sync_cursors")
        })
        .count();
    assert_eq!(
        cursor_updates, 5,
        "each of the five live cursors advances once in the window: {captured:?}"
    );
    for (id, _) in &keys {
        assert_eq!(
            cursor(&path, *id),
            Some((String::from("ready"), Some(90), Some(100)))
        );
        assert_eq!(receipts(&path, *id), vec![(95, *id)]);
    }
}

/// Mid-window orphan subchunk continuity refuses the uncommitted window.
#[test]
fn mid_window_reorg_subchunk_aborts_uncommitted_window() {
    let keys = vec![(1_i64, key(0x02))];
    let (_dir, path, exchange_id) = seeded(&keys);
    let state = stub_state(
        40,
        vec![stub_pool(key(0x02), vec![(-60, 100, -100), (60, 100, 100)])],
    );
    let stub = StubNode::spawn(state);
    step_with(&path, &stub, exchange_id, &keys, &StepConfig::default()).unwrap();
    {
        let mut state = stub.state();
        state.latest = 60;
        state.finalized = 58;
        state.logs.push(v4_modify_liquidity_log(
            MANAGER,
            v4_pool_id(&key(0x02)),
            -120,
            120,
            50,
            45,
            1,
        ));
        // A chunk boundary header at block 19 is orphaned: the next chunk's
        // parent linkage no longer matches its last hash.
        state.hash_overrides.push((19, B256::repeat_byte(0xEE)));
    }
    let result = step_with(
        &path,
        &stub,
        exchange_id,
        &keys,
        &StepConfig {
            chunk_blocks: 20,
            max_blocks_per_request: 10,
            ..StepConfig::default()
        },
    );
    assert!(result.is_err(), "the orphaned subchunk refuses the window");
    assert_eq!(
        cursor(&path, 1),
        Some((String::from("catching_up"), Some(40), Some(40))),
        "the previously committed boundary is unchanged"
    );
    assert!(receipts(&path, 1).is_empty(), "no event committed");
    assert_eq!(
        tick_rows(&path, 1),
        vec![-60, 60],
        "no movement folded from the aborted window"
    );
}

/// V4 crash mid-window discovery: the scan spools a candidate without naming;
/// a fold failure rolls back base/detail/cursor/receipt; retry allocates one id.
#[test]
#[expect(clippy::map_identity)]
fn crash_mid_window_v4_discovery_commits_nothing_and_resume_names_once() {
    let new_key = key(0x07);
    let (_dir, path, exchange_id) = seeded(&[]);
    let mut state = stub_state(
        90,
        vec![stub_pool(
            new_key.clone(),
            vec![(-60, 100, -100), (60, 100, 100)],
        )],
    );
    state.latest = 90;
    state.finalized = 88;
    state.logs.push(v4_initialize_log(
        MANAGER,
        &new_key,
        U256::from(1_u8) << 96,
        0,
        80,
        1,
    ));
    let stub = StubNode::spawn(state);
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER fail_window_receipt BEFORE INSERT ON pool_sync_event_receipts \
             BEGIN SELECT RAISE(ABORT, 'simulated crash mid-window'); END;",
        )
        .unwrap();
    }
    let failed = step_with(&path, &stub, exchange_id, &[], &StepConfig::default());
    assert!(
        failed.is_err(),
        "the simulated crash aborts the fold window"
    );
    assert_eq!(managed_pool_rows(&path), Vec::<i64>::new());
    assert_eq!(detail_count(&path, 1), 0);
    {
        let conn = Connection::open(&path).unwrap();
        let cursors: i64 = conn
            .query_row("SELECT COUNT(*) FROM pool_sync_cursors", [], |row| {
                row.get(0)
            })
            .unwrap();
        let receipts: i64 = conn
            .query_row("SELECT COUNT(*) FROM pool_sync_event_receipts", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(cursors, 0, "no cursor committed from the failed window");
        assert_eq!(receipts, 0, "no receipt committed from the failed window");
        conn.execute_batch("DROP TRIGGER fail_window_receipt;")
            .unwrap();
    }
    // Plant a crashed scan's stale spool directory; the retry cleans it.
    let stale_dir = degenbot_pool_updater::spool_root().join(
        degenbot_pool_updater::spool_entry_name(exchange_id, "crashed"),
    );
    std::fs::create_dir_all(&stale_dir).unwrap();
    let (outcome, _trace) =
        step_with(&path, &stub, exchange_id, &[], &StepConfig::default()).unwrap();
    assert!(matches!(outcome, StepOutcome::Snapshotted { .. }));
    assert!(
        !stale_dir.exists(),
        "the next scan acquisition cleaned the stale spool"
    );
    assert_eq!(managed_pool_rows(&path), vec![1]);
    assert_eq!(detail_count(&path, 1), 1);
    assert_eq!(
        cursor(&path, 1).map(|(state, snapshot, synced)| (state, snapshot, synced)),
        Some((String::from("catching_up"), Some(90), Some(90)))
    );
}

/// Scripted spooled adapter for the cross-window W1-reorg-before-W2 check.
struct ScriptedWindowAdapter {
    head: BlockCoordinate,
    calls_at_fifty: Cell<usize>,
    reorg_after: usize,
}

impl PoolSyncAdapter for ScriptedWindowAdapter {
    type EventPayload = u64;
    type SnapshotPayload = ();

    fn canonical_head(&mut self) -> Result<BlockCoordinate, AdapterError> {
        Ok(self.head)
    }

    fn canonical_hash_at(&mut self, block_number: u64) -> Result<B256, AdapterError> {
        if block_number == 50 {
            let call = self.calls_at_fifty.get() + 1;
            self.calls_at_fifty.set(call);
            if call > self.reorg_after {
                return Ok(B256::repeat_byte(0xEE));
            }
        }
        Ok(B256::repeat_byte(
            u8::try_from(block_number % 251).unwrap_or(1),
        ))
    }

    fn scan_events(
        &mut self,
        _after_block: u64,
        _through: BlockCoordinate,
    ) -> Result<ScanReceipt<Self::EventPayload>, AdapterError> {
        Ok(ScanReceipt::new(Vec::new(), Some(0)))
    }

    fn scanned_from(&self) -> Option<u64> {
        Some(0)
    }

    fn scan_window(
        &mut self,
        after_block: u64,
        _through: BlockCoordinate,
        _previous_boundary: Option<BlockCoordinate>,
        _spool: &mut ScanSpool<Self::EventPayload>,
    ) -> Result<Option<u64>, AdapterError> {
        Ok(Some(after_block))
    }

    fn read_snapshot(
        &mut self,
        _pin: BlockCoordinate,
        _subjects: &[PoolSubject],
    ) -> Result<Vec<SnapshotRead<Self::SnapshotPayload>>, AdapterError> {
        Err(AdapterError::Other(String::from(
            "scripted adapter reads no snapshot",
        )))
    }

    fn persist_snapshot(
        &mut self,
        _pin: BlockCoordinate,
        _reads: &[SnapshotRead<Self::SnapshotPayload>],
        _family: Option<&Connection>,
    ) -> Result<(), AdapterError> {
        Err(AdapterError::Other(String::from(
            "scripted adapter persists no snapshot",
        )))
    }

    fn apply_event(
        &mut self,
        _event: &degenbot_pool_updater::PoolSyncEvent<Self::EventPayload>,
        _family: Option<&Connection>,
    ) -> Result<(), AdapterError> {
        Ok(())
    }

    fn fold_subject_events(
        &mut self,
        _subject: PoolSubject,
        _events: &[degenbot_pool_updater::PoolSyncEvent<Self::EventPayload>],
        _floor_block: Option<u64>,
        _tx: &degenbot_db::sync::PoolSyncTransaction<'_>,
    ) -> Result<(), AdapterError> {
        Ok(())
    }
}

fn seeded_scripted() -> (TempDir, PathBuf, i64) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("w1-reorg.db");
    let exchange_id = {
        let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let exchange = db
            .upsert_exchange(CHAIN, "uniswap_v2", Address::repeat_byte(0xf3), None)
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
            params![
                Address::repeat_byte(0xb1).to_checksum(None),
                CHAIN,
                exchange.id
            ],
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
    {
        let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
        updater
            .register_pool_sync_subjects(exchange_id, &[PoolSubject::Pool { id: 1 }])
            .unwrap();
        updater
            .begin_pool_snapshot_batch(exchange_id, &[PoolSubject::Pool { id: 1 }])
            .unwrap();
        updater
            .commit_pool_snapshot_batch(
                exchange_id,
                BlockCoordinate::new(40, B256::repeat_byte(40)),
                &[PoolSubject::Pool { id: 1 }],
            )
            .unwrap();
    }
    (dir, path, exchange_id)
}

/// W1 commits at its boundary; a reorg of that boundary before W2 commits
/// aborts W2 uncommitted and the next pass resnapshots the stale W1 cursor.
#[test]
fn w1_committed_then_reorg_before_w2_commit_aborts_and_resnapshots() {
    let (_dir, path, exchange_id) = seeded_scripted();
    let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
    let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
    let make = || {
        let adapter = ScriptedWindowAdapter {
            head: BlockCoordinate::new(60, B256::repeat_byte(60)),
            calls_at_fifty: Cell::new(0),
            reorg_after: 4,
        };
        let store = DbPoolSyncStore::new(&updater, exchange_id);
        PoolSyncCoordinator::new(
            adapter,
            store,
            exchange_id,
            4,
            &[PoolSubject::Pool { id: 1 }],
        )
        .unwrap()
        .with_catch_up_chunk_blocks(10)
    };
    let scripted_head = BlockCoordinate::new(60, B256::repeat_byte(0x3c));
    let mut coordinator = make();
    let outcome = coordinator.step().unwrap();
    assert_eq!(
        outcome,
        StepOutcome::CaughtUpOnly {
            head: scripted_head
        }
    );
    assert_eq!(
        pool_cursor(&path, 1),
        Some((String::from("catching_up"), Some(40), Some(50))),
        "W1 committed through block 50"
    );
    // Reuse the coordinator: W1 consumed 2 hash-50 calls; W2's frontier check
    // and cursor scan consume calls 3-4, then the pre-commit boundary check
    // sees call 5's changed hash and aborts W2.
    let outcome = coordinator.step().unwrap();
    assert_eq!(
        outcome,
        StepOutcome::CaughtUpOnly {
            head: scripted_head
        }
    );
    assert_eq!(
        pool_cursor(&path, 1),
        Some((String::from("catching_up"), Some(40), Some(50))),
        "W2 aborted uncommitted: coverage did not advance to 60"
    );
    // The scripted adapter cannot read a snapshot; the resnapshot mark itself
    // commits before that refusal (and the aborted batch returns to pending).
    let _ = coordinator.step();
    assert_eq!(
        pool_cursor(&path, 1).map(|(state, _, _)| state),
        Some(String::from("resnapshot_required")),
        "the next pass detects the stale W1 boundary and resnapshots it"
    );
}

/// The ephemeral spool keeps a fixed in-memory batch, spills to temporary
/// storage, restores records in order, removes stale directories on the next
/// acquisition, and deletes its directory on drop.
#[test]
fn scan_spool_overflow_stale_cleanup_and_drop() {
    std::fs::create_dir_all(degenbot_pool_updater::spool_root()).unwrap();
    let stale = degenbot_pool_updater::spool_root()
        .join(degenbot_pool_updater::spool_entry_name(4242, "stale"));
    std::fs::create_dir_all(&stale).unwrap();
    std::fs::write(stale.join("leftover"), b"crashed").unwrap();
    let mut spool = ScanSpool::<u64>::acquire_with_budget(4242, 2);
    assert!(
        !stale.exists(),
        "stale spool directory is cleaned on acquisition"
    );
    let mut subjects = Vec::new();
    for id in 0..4_i64 {
        let key = SpoolSubjectKey::Pool { id };
        subjects.push(key.clone());
        for log_index in 0..3_u64 {
            spool
                .push(SpoolRecord {
                    subject: key.clone(),
                    block_number: 100 + log_index,
                    log_index,
                    is_discovery: false,
                    payload: log_index * 10 + id.cast_unsigned(),
                })
                .unwrap();
        }
    }
    assert_eq!(spool.record_count(), 12);
    assert!(spool.overflowed());
    assert_eq!(spool.peak_memory_records(), 2);
    assert!(spool.in_memory_records() <= 2);
    let dir = spool.directory().to_path_buf();
    assert!(
        dir.exists(),
        "overflow created the temporary spool directory"
    );
    let restored = spool.take_subject_records(&subjects[1]).unwrap();
    assert_eq!(
        restored
            .iter()
            .map(|record| (record.block_number, record.log_index, record.payload))
            .collect::<Vec<_>>(),
        vec![(100, 0, 1), (101, 1, 11), (102, 2, 21)]
    );
    drop(spool);
    assert!(!dir.exists(), "dropping the spool removes its directory");
}

/// The u64 spool codec used by scripted fixtures round-trips too.
#[test]
fn u64_spool_codec_round_trips() {
    #[expect(clippy::needless_pass_by_value)]
    fn assert_codec<T: ScanSpoolCodec + PartialEq + std::fmt::Debug>(value: T) {
        let bytes = value.encode();
        assert_eq!(T::decode(&bytes).unwrap(), value);
    }
    assert_codec(42_u64);
}
