//! The pool family's unified run: adoption, ONE stop, and THE RULE
//! (ADR-111 D1/D2/D4/D7, Q10/Q12).
//!
//! Every arm replays the committed cassette through the real provider seam, so the
//! run pays its chain binding, its latest/finalized pair, its log fetches, and its
//! pre-commit gate exactly as the forward-only arm does: the two surfaces differ in
//! where they stop and in nothing else.
//!
//! An exchange carrying an OLD pool-backfill marker (`forward`, numeric, hash-less)
//! is adopted on its first unified run: the marker is trusted, the run advances it,
//! and no step resets the scope. A garbled marker still refuses toward the reset
//! door. THE RULE is asserted end to end: the run's own request may name any block,
//! and the journal-free advance still stops at the observed finalized watermark,
//! naming the blocks above it as deferred follow-phase work.

#![expect(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use alloy::primitives::{Address, B256, I256};
use common::bootstrap_node::{block_hash, StubNode, StubState, StubV4Pool};
use common::forward;
use degenbot_core::runtime::get_runtime;
use degenbot_db::fixture::FixtureDb;
use degenbot_db::sync::{
    ChunkRefusal, CursorOrigin, Lifecycle, ProjectionId, RecordedMode, RunRegistry, StagedClaim,
    StagedState, StopReason, StoppingPolicy, SyncError, TerminalDisposition,
};
use degenbot_db::{PoolUpdaterDb, V4PoolRowInput};
use degenbot_pool_updater::{run_pool_sync, NoProgress, PoolSyncError, PoolSyncSpec, ProgressSink};
use degenbot_pools::V4PoolKey;
use degenbot_rpc::block_target::DEFAULT_REORG_HORIZON;
use degenbot_rpc::cassette_replay::CassetteReplayTransport;
use degenbot_rpc::provider::AlloyProvider;
use degenbot_rpc::replay_surface::ReplayCapture;
use tempfile::TempDir;

/// The cassette the arms replay and the capture its authority states.
struct Replay {
    cassette: degenbot_rpc::cassette::Cassette,
    capture: ReplayCapture,
    chain_id: i64,
    transport: CassetteReplayTransport,
    db: FixtureDb,
    path: std::path::PathBuf,
    exchange_id: i64,
    _dir: TempDir,
}

impl Replay {
    /// The committed capture over a freshly seeded harness DB whose `Forward`
    /// marker sits one block below the recorded span.
    fn committed(name: &str) -> Self {
        let cassette = forward::committed_cassette();
        Self::over(cassette, name)
    }

    fn over(cassette: degenbot_rpc::cassette::Cassette, name: &str) -> Self {
        let capture = forward::surface_capture();
        let chain_id = i64::try_from(cassette.chain_id).unwrap();
        let dir = TempDir::new().unwrap();
        let (path, exchange_id) =
            forward::seeded_db(dir.path(), chain_id, capture.span.from_block, name);
        let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
        Self {
            transport: CassetteReplayTransport::new(cassette.clone()),
            cassette,
            capture,
            chain_id,
            db,
            path,
            exchange_id,
            _dir: dir,
        }
    }

    fn run(
        &self,
        stopping: StoppingPolicy,
        chunk_size: u64,
    ) -> Result<degenbot_pool_updater::PoolSyncReport, PoolSyncError> {
        run_pool_sync(
            &PoolUpdaterDb::borrow_fixture(&self.db),
            PoolSyncSpec {
                chain_id: self.chain_id,
                stopping,
                chunk_size,
                max_block_range: 10_000,
                max_chunks: None,
                verify_all_interval: None,
                verify_all_at_completion: false,
                cancel: Arc::new(AtomicBool::new(false)),
                progress: Arc::new(NoProgress),
                provider: self.transport.as_alloy_provider(),
                now_ms: forward::RUN_NOW_MS,
                poll_ms: 10,
                checkpoint_cadence: 0,
            },
        )
    }

    fn record(&self) -> degenbot_db::sync::RunRecord {
        forward::run_record(&self.path, self.chain_id, self.exchange_id)
            .expect("the run records its terminal outcome")
    }

    fn claim(&self) -> (Option<i64>, Option<String>) {
        forward::cursor_row(&self.path, self.exchange_id)
    }

    /// The exchange row's anchor: its marker, its hash, and its origin.
    fn anchor(&self) -> (Option<i64>, Option<String>, Option<String>) {
        let conn = forward::read_only(&self.path);
        conn.query_row(
            "SELECT last_update_block, last_update_block_hash, cursor_origin \
             FROM exchanges WHERE id = ?1",
            rusqlite::params![self.exchange_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap()
    }
}

/// The seeded marker: the pre-unification `Forward` claim, numeric and hash-less.
fn seeded_claim(span_from: u64) -> (Option<i64>, Option<String>) {
    (
        Some(i64::try_from(span_from - 1).unwrap()),
        Some(CursorOrigin::Forward.as_str().to_string()),
    )
}

/// The exact registry state the RVGIA4 restore carried beside an old forward
/// marker: the deleted backfill mode's row for the exchange's own projection.
fn seed_pre_cutover_record(replay: &Replay) {
    let projection_key = format!("pool-exchange:{}:{}", replay.chain_id, replay.exchange_id);
    rusqlite::Connection::open(&replay.path)
        .unwrap()
        .execute(
            "INSERT INTO updater_run_registry (projection_key, database_identity, run_id, \
             writer_epoch, process_id, mode, lifecycle, stop_reason, cursor, cursor_origin, \
             disposition, record_origin, record_version) \
             VALUES (?1, ?2, 7, 1, 4242, 'backfill', 'stopped', 'target_complete', ?3, \
             'forward', 'clean', 'run_owned', 3)",
            rusqlite::params![
                projection_key,
                replay.path.display().to_string(),
                i64::try_from(replay.capture.span.from_block - 1).unwrap()
            ],
        )
        .unwrap();
}

#[test]
fn an_old_pool_backfill_marker_is_adopted_without_a_reset() {
    let replay = Replay::committed("adopted.db");
    let span = replay.capture.span;
    assert_eq!(
        replay.claim(),
        seeded_claim(span.from_block),
        "the fixture states the old forward marker and nothing else"
    );
    seed_pre_cutover_record(&replay);
    let projection =
        ProjectionId::pool_exchange(&replay.path, replay.chain_id, replay.exchange_id).unwrap();

    let refused = replay
        .run(
            StoppingPolicy::update_now(),
            span.to_block - span.from_block + 1,
        )
        .expect_err("a run never advances under the mode the record stores");
    assert_eq!(
        refused.to_string(),
        "coordination: mode has an unknown value \"backfill\"",
        "the boundary keeps its exact refusal"
    );
    assert_eq!(
        replay.claim(),
        seeded_claim(span.from_block),
        "the refused run moved no marker"
    );

    let cleared = RunRegistry::new(&replay.path)
        .unwrap()
        .acknowledge_updater(
            &projection,
            "operator cleared the pre-cutover record",
            forward::RUN_NOW_MS,
        )
        .expect("the D10 door opens on the pre-cutover record");
    assert_eq!(
        cleared.acknowledgement().record_version,
        4,
        "the acknowledgement pins the version the clear produced"
    );
    let record = replay.record();
    assert_eq!(
        record.mode.as_ref().map(RecordedMode::as_str),
        Some("backfill"),
        "a clear acknowledges the dead record; it never re-governs its mode"
    );

    let report = replay
        .run(
            StoppingPolicy::update_now(),
            span.to_block - span.from_block + 1,
        )
        .expect("an adopted marker advances through the one engine");

    assert_eq!(report.chain_id, replay.chain_id);
    assert_eq!(
        report.from_block, span.from_block,
        "the run resumes one block past the trusted marker"
    );
    assert_eq!(
        report.committed_through,
        Some(span.to_block),
        "the run commits the recorded span"
    );
    assert_eq!(
        report.total_pools_written,
        forward::surface_capture()
            .pool_applied()
            .expect("the authority states the applied counts")
            .pools_written,
        "the adoption advances the same relational state the forward arm does"
    );

    let (marker, hash, origin) = replay.anchor();
    assert_eq!(marker, Some(i64::try_from(span.to_block).unwrap()));
    assert!(
        hash.as_deref()
            .is_some_and(|hash| hash.starts_with("0x") && hash.len() == 66),
        "the run's first baseline mints the first hash-bearing anchor: {hash:?}"
    );
    assert_eq!(
        origin.as_deref(),
        Some(CursorOrigin::Continuous.as_str()),
        "an adopted marker states the proven lineage its baseline anchored"
    );

    let record = replay.record();
    assert_eq!(record.lifecycle, Lifecycle::Stopped);
    assert_ne!(
        record.stop_reason,
        Some(StopReason::ResetRequired),
        "an adopted marker never demands the reset door"
    );
    assert_eq!(record.cursor, Some(i64::try_from(span.to_block).unwrap()));
}

#[test]
fn the_journal_free_advance_stops_at_the_observed_finalized_watermark() {
    let replay = Replay::committed("watermark.db");
    let span = replay.capture.span;
    let ceiling = forward::recorded_ceiling(&replay.cassette);
    assert_eq!(ceiling.finalized, span.to_block, "the capture's watermark");
    assert_eq!(ceiling.latest, span.to_block + DEFAULT_REORG_HORIZON);

    let report = replay
        .run(
            StoppingPolicy::update_now(),
            span.to_block - span.from_block + 1,
        )
        .expect("a bounded update advances journal-free to the watermark");

    assert_eq!(
        report.to_block, span.to_block,
        "the resolved stop IS the watermark, not the observed head"
    );
    assert_eq!(
        report.deferred_above,
        Some(span.to_block + DEFAULT_REORG_HORIZON),
        "the blocks above the watermark are named as follow-phase work"
    );
    assert_eq!(report.committed_through, Some(span.to_block));
    assert_eq!(
        report.outcome,
        StopReason::FollowPhaseOwed,
        "the run states that the blocks above its reach are follow-phase work"
    );
    let record = replay.record();
    assert_eq!(record.stop_reason, Some(StopReason::FollowPhaseOwed));
    assert_eq!(
        record.disposition,
        TerminalDisposition::Clean,
        "a clean stop at the watermark is resumable, not an operator action"
    );
}

#[test]
fn a_request_at_the_watermark_completes_with_nothing_deferred() {
    let replay = Replay::committed("bounded.db");
    let span = replay.capture.span;

    let report = replay
        .run(
            StoppingPolicy::update_at(span.to_block),
            span.to_block - span.from_block + 1,
        )
        .expect("a bounded update reaches its own target");

    assert_eq!(report.outcome, StopReason::TargetComplete);
    assert_eq!(report.deferred_above, None);
    assert_eq!(report.to_block, span.to_block);
    assert_eq!(
        replay.record().stop_reason,
        Some(StopReason::TargetComplete)
    );
}

#[test]
fn no_journal_free_span_reaches_a_block_above_the_watermark() {
    let span = forward::surface_capture().span;
    let cassette = forward::with_ceiling_pair(
        &forward::committed_cassette(),
        span.from_block - 1,
        span.to_block + DEFAULT_REORG_HORIZON,
    );
    let replay = Replay::over(cassette, "rule.db");

    let report = replay
        .run(
            StoppingPolicy::update_now(),
            span.to_block - span.from_block + 1,
        )
        .expect("the run states the rule's answer rather than advancing past it");

    assert_eq!(
        report.committed_through, None,
        "the watermark sits below the first block, so no chunk may commit"
    );
    assert_eq!(report.to_block, span.from_block - 1);
    assert_eq!(
        report.deferred_above,
        Some(span.to_block + DEFAULT_REORG_HORIZON)
    );
    assert_eq!(report.outcome, StopReason::FollowPhaseOwed);
    assert_eq!(
        replay.claim(),
        seeded_claim(span.from_block),
        "the rule moved no cursor"
    );
}

#[test]
fn a_garbled_marker_refuses_toward_the_reset_door_and_moves_nothing() {
    let replay = Replay::committed("garbled.db");
    let span = replay.capture.span;
    {
        let conn = rusqlite::Connection::open(&replay.path).unwrap();
        conn.execute(
            "UPDATE exchanges SET cursor_origin = NULL WHERE id = ?1",
            rusqlite::params![replay.exchange_id],
        )
        .unwrap();
    }

    let error = replay
        .run(
            StoppingPolicy::update_now(),
            span.to_block - span.from_block + 1,
        )
        .expect_err("a marker with no origin proves nothing about lineage");

    assert!(
        error.to_string().contains("reset"),
        "the refusal names the reset door: {error}"
    );
    let record = replay.record();
    assert_eq!(record.stop_reason, Some(StopReason::ResetRequired));
    assert_eq!(
        replay.claim(),
        (Some(i64::try_from(span.from_block - 1).unwrap()), None),
        "the refusal left the garbled marker exactly where it was"
    );
}

const V4_CHAIN: i64 = 8453;
const V4_MANAGER: Address = Address::repeat_byte(0x44);
const V4_POOL_ID: B256 = B256::repeat_byte(0x77);
const V4_CURRENCY0: Address = Address::repeat_byte(0xa0);
const V4_CURRENCY1: Address = Address::repeat_byte(0xb0);

struct StagedV4Fixture {
    db: FixtureDb,
    path: std::path::PathBuf,
    exchange_id: i64,
    _dir: TempDir,
}

impl StagedV4Fixture {
    fn new(name: &str, claim: StagedClaim) -> Self {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join(name);
        let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let exchange = db
            .upsert_exchange(V4_CHAIN, "uniswap_v4", V4_MANAGER, None)
            .unwrap();
        db.upsert_pool_manager(V4_MANAGER, V4_CHAIN, "uniswap_v4", None, exchange.id)
            .unwrap();
        db.upsert_v4_pools(
            V4_CHAIN,
            &V4_MANAGER.to_checksum(None),
            1_000_000,
            &[V4PoolRowInput {
                pool_hash: V4_POOL_ID.to_string(),
                hooks: Address::ZERO,
                currency0_address: V4_CURRENCY0,
                currency1_address: V4_CURRENCY1,
                fee: 500,
                tick_spacing: 60,
            }],
        )
        .unwrap();
        let (marker, origin) = match claim {
            StagedClaim::ColdBoot => (None, "cold_boot"),
            StagedClaim::Marker(marker) => (Some(i64::try_from(marker).unwrap()), "forward"),
        };
        let conn = db.lock();
        conn.execute(
            "UPDATE exchanges SET active = 1, last_update_block = ?1, cursor_origin = ?2 \
             WHERE id = ?3",
            rusqlite::params![marker, origin, exchange.id],
        )
        .unwrap();
        drop(conn);
        Self {
            db,
            path,
            exchange_id: exchange.id,
            _dir: dir,
        }
    }

    fn run(&self, stub: &StubNode) -> Result<degenbot_pool_updater::PoolSyncReport, PoolSyncError> {
        self.run_at(stub, 90)
    }

    fn run_at(
        &self,
        stub: &StubNode,
        target: u64,
    ) -> Result<degenbot_pool_updater::PoolSyncReport, PoolSyncError> {
        self.run_with_full_verification(stub, target, false)
    }

    fn run_at_full(
        &self,
        stub: &StubNode,
        target: u64,
    ) -> Result<degenbot_pool_updater::PoolSyncReport, PoolSyncError> {
        self.run_with_full_verification(stub, target, true)
    }

    fn run_with_full_verification(
        &self,
        stub: &StubNode,
        target: u64,
        verify_all_at_completion: bool,
    ) -> Result<degenbot_pool_updater::PoolSyncReport, PoolSyncError> {
        let provider = get_runtime()
            .block_on(AlloyProvider::new(&stub.url, 3))
            .expect("the V4 stub provider opens");
        run_pool_sync(
            &PoolUpdaterDb::borrow_fixture(&self.db),
            PoolSyncSpec {
                chain_id: V4_CHAIN,
                stopping: StoppingPolicy::update_at(target),
                chunk_size: 500,
                max_block_range: 1_000,
                max_chunks: None,
                verify_all_interval: None,
                verify_all_at_completion,
                cancel: Arc::new(AtomicBool::new(false)),
                progress: Arc::new(NoProgress) as Arc<dyn ProgressSink>,
                provider,
                now_ms: 1_000,
                poll_ms: 1,
                checkpoint_cadence: 0,
            },
        )
    }

    fn claim(&self) -> (Option<i64>, Option<String>) {
        let conn = rusqlite::Connection::open(&self.path).unwrap();
        conn.query_row(
            "SELECT last_update_block, cursor_origin FROM exchanges WHERE id = ?1",
            [self.exchange_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap()
    }

    fn add_same_pool_at_manager(&self, manager: Address) -> i64 {
        let exchange_id = {
            let conn = self.db.lock();
            conn.execute("UPDATE exchanges SET active = 0", []).unwrap();
            conn.execute(
                "INSERT INTO exchanges (chain_id, name, active, factory, cursor_origin) \
                 VALUES (?1, 'uniswap_v4', 1, ?2, 'cold_boot')",
                rusqlite::params![V4_CHAIN, manager.to_checksum(None)],
            )
            .unwrap();
            conn.last_insert_rowid()
        };
        self.db
            .upsert_pool_manager(manager, V4_CHAIN, "uniswap_v4", None, exchange_id)
            .unwrap();
        self.db
            .upsert_v4_pools(
                V4_CHAIN,
                &manager.to_checksum(None),
                1_000_000,
                &[V4PoolRowInput {
                    pool_hash: V4_POOL_ID.to_string(),
                    hooks: Address::ZERO,
                    currency0_address: V4_CURRENCY0,
                    currency1_address: V4_CURRENCY1,
                    fee: 500,
                    tick_spacing: 60,
                }],
            )
            .unwrap();
        exchange_id
    }

    fn claim_for(&self, exchange_id: i64) -> (Option<i64>, Option<String>) {
        let conn = rusqlite::Connection::open(&self.path).unwrap();
        conn.query_row(
            "SELECT last_update_block, cursor_origin FROM exchanges WHERE id = ?1",
            [exchange_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap()
    }

    fn set_map_stamp_for_manager(&self, manager: Address, block: u64) {
        let managed_pool_id = {
            let conn = self.db.lock();
            conn.query_row(
                "SELECT v4.managed_pool_id \
                 FROM uniswap_v4_pools v4 \
                 JOIN managed_pools managed ON managed.id = v4.managed_pool_id \
                 JOIN pool_managers manager ON manager.id = managed.manager_id \
                 WHERE manager.address = ?1 AND v4.pool_hash = ?2",
                rusqlite::params![manager.to_checksum(None), V4_POOL_ID.to_string()],
                |row| row.get::<_, i64>(0),
            )
            .unwrap()
        };
        self.db
            .set_v4_liquidity_update_marker(managed_pool_id, block, 0)
            .unwrap();
    }

    fn set_exchange_state(&self, exchange_id: i64, active: bool, marker: u64) {
        let conn = self.db.lock();
        conn.execute(
            "UPDATE exchanges SET active = ?1, last_update_block = ?2, \
             last_update_block_hash = NULL, cursor_origin = 'continuous' WHERE id = ?3",
            rusqlite::params![active, i64::try_from(marker).unwrap(), exchange_id],
        )
        .unwrap();
    }

    fn seed_position_for_manager(&self, manager: Address, tick: i32, gross: i128, net: i128) {
        let conn = self.db.lock();
        let managed_pool_id = conn
            .query_row(
                "SELECT v4.managed_pool_id \
                 FROM uniswap_v4_pools v4 \
                 JOIN managed_pools managed ON managed.id = v4.managed_pool_id \
                 JOIN pool_managers manager ON manager.id = managed.manager_id \
                 WHERE manager.address = ?1 AND v4.pool_hash = ?2",
                rusqlite::params![manager.to_checksum(None), V4_POOL_ID.to_string()],
                |row| row.get::<_, i64>(0),
            )
            .unwrap();
        conn.execute(
            "INSERT INTO managed_pool_liquidity_positions \
             (managed_pool_id, tick, liquidity_gross, liquidity_net) VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![managed_pool_id, tick, gross.to_string(), net.to_string()],
        )
        .unwrap();
    }

    fn pool_state_bytes(&self, manager: Address) -> Vec<u8> {
        let conn = rusqlite::Connection::open(&self.path).unwrap();
        let row = conn
            .query_row(
                "SELECT v4.managed_pool_id, v4.pool_hash, v4.hooks, v4.currency0_id, \
                        v4.currency1_id, v4.fee_currency0, v4.fee_currency1, v4.tick_spacing, \
                        v4.liquidity_update_block, v4.liquidity_update_log_index \
                 FROM uniswap_v4_pools v4 \
                 JOIN managed_pools managed ON managed.id = v4.managed_pool_id \
                 JOIN pool_managers manager ON manager.id = managed.manager_id \
                 WHERE manager.chain = ?1 AND manager.address = ?2 AND v4.pool_hash = ?3",
                rusqlite::params![V4_CHAIN, manager.to_checksum(None), V4_POOL_ID.to_string()],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, i64>(3)?,
                        row.get::<_, i64>(4)?,
                        row.get::<_, i64>(5)?,
                        row.get::<_, i64>(6)?,
                        row.get::<_, i32>(7)?,
                        row.get::<_, Option<i64>>(8)?,
                        row.get::<_, Option<i64>>(9)?,
                    ))
                },
            )
            .unwrap();
        let mut statement = conn
            .prepare(
                "SELECT tick, liquidity_gross, liquidity_net \
                 FROM managed_pool_liquidity_positions WHERE managed_pool_id = ?1 ORDER BY tick",
            )
            .unwrap();
        let positions = statement
            .query_map([row.0], |position| {
                Ok((
                    position.get::<_, i32>(0)?,
                    position.get::<_, String>(1)?,
                    position.get::<_, String>(2)?,
                ))
            })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        format!("{row:?}{positions:?}").into_bytes()
    }

    fn set_map_stamp(&self, block: u64) {
        let handle = PoolUpdaterDb::borrow_fixture(&self.db);
        let state = handle
            .v4_pool_update_state(&V4_POOL_ID.to_string(), V4_CHAIN)
            .unwrap()
            .expect("the staged V4 row exists");
        self.db
            .set_v4_liquidity_update_marker(state.pool_id, block, 0)
            .unwrap();
    }
}

fn v4_log(manager: Address, topics: Vec<B256>, data: Vec<u8>, block: u64) -> serde_json::Value {
    serde_json::json!({
        "address": manager.to_string(),
        "topics": topics.into_iter().map(|topic| topic.to_string()).collect::<Vec<_>>(),
        "data": format!("0x{}", alloy::hex::encode(data)),
        "blockNumber": format!("0x{block:x}"),
        "blockHash": block_hash(block),
        "transactionHash": B256::repeat_byte(0x99).to_string(),
        "transactionIndex": "0x0",
        "logIndex": "0x0",
        "removed": false,
    })
}

fn v4_initialize_log(block: u64) -> serde_json::Value {
    v4_initialize_log_for_manager(V4_MANAGER, block)
}

fn v4_initialize_log_for_manager(manager: Address, block: u64) -> serde_json::Value {
    let mut data = vec![0_u8; 160];
    data[29..32].copy_from_slice(&500_u32.to_be_bytes()[1..]);
    data[60..64].copy_from_slice(&60_i32.to_be_bytes());
    data[96..128]
        .copy_from_slice(&(alloy::primitives::U256::from(1_u8) << 96_u32).to_be_bytes::<32>());
    v4_log(
        manager,
        vec![
            degenbot_decoders::pool_created_decoder::V4_INITIALIZE_TOPIC,
            V4_POOL_ID,
            V4_CURRENCY0.into_word(),
            V4_CURRENCY1.into_word(),
        ],
        data,
        block,
    )
}

fn v4_modify_liquidity_log(block: u64) -> serde_json::Value {
    v4_modify_liquidity_log_for_manager(V4_MANAGER, block)
}

fn v4_modify_liquidity_log_for_manager(manager: Address, block: u64) -> serde_json::Value {
    v4_modify_liquidity_log_with_ticks(manager, block, -60, 60, 1_000)
}

fn v4_modify_liquidity_log_with_ticks(
    manager: Address,
    block: u64,
    tick_lower: i32,
    tick_upper: i32,
    liquidity_delta: i32,
) -> serde_json::Value {
    let mut data = vec![0_u8; 128];
    data[..32].copy_from_slice(&I256::try_from(tick_lower).unwrap().to_be_bytes::<32>());
    data[32..64].copy_from_slice(&I256::try_from(tick_upper).unwrap().to_be_bytes::<32>());
    data[64..96].copy_from_slice(&I256::try_from(liquidity_delta).unwrap().to_be_bytes::<32>());
    v4_log(
        manager,
        vec![
            degenbot_decoders::v4_modify_liquidity_decoder::V4_MODIFY_LIQUIDITY_TOPIC,
            V4_POOL_ID,
            Address::ZERO.into_word(),
        ],
        data,
        block,
    )
}

fn assert_v4_staged_refusal(error: &PoolSyncError, staged: StagedState, claim: StagedClaim) {
    assert_v4_staged_refusal_for_manager(error, V4_MANAGER, staged, claim);
}

#[expect(clippy::panic)]
fn assert_v4_staged_refusal_for_manager(
    error: &PoolSyncError,
    expected_manager: Address,
    staged: StagedState,
    claim: StagedClaim,
) {
    let PoolSyncError::Sync(SyncError::Refused {
        refusal:
            ChunkRefusal::BootstrapStagedV4 {
                manager,
                pool_hash,
                staged: actual_staged,
                claim: actual_claim,
            },
        ..
    }) = error
    else {
        panic!("V4 staged state must be a typed chunk refusal, got {error:?}");
    };
    assert_eq!(*manager, expected_manager);
    assert_eq!(*pool_hash, V4_POOL_ID);
    assert_eq!(*actual_staged, staged);
    assert_eq!(*actual_claim, claim);
    let rendered = error.to_string();
    assert!(rendered.contains("resume initialization"), "{rendered}");
    assert!(rendered.contains("reset the exchange"), "{rendered}");
    assert!(rendered.contains(&V4_POOL_ID.to_string()), "{rendered}");
}

#[test]
fn simultaneous_manager_events_stay_in_separate_compute_and_persist_vectors() {
    let manager_a = V4_MANAGER;
    let manager_b = Address::repeat_byte(0x45);
    let fixture =
        StagedV4Fixture::new("v4-simultaneous-manager-follow.db", StagedClaim::Marker(50));
    let exchange_b = fixture.add_same_pool_at_manager(manager_b);
    fixture.set_exchange_state(fixture.exchange_id, true, 50);
    fixture.set_exchange_state(exchange_b, true, 50);
    fixture.set_map_stamp_for_manager(manager_a, 50);
    fixture.set_map_stamp_for_manager(manager_b, 50);

    let key = V4PoolKey {
        currency0: V4_CURRENCY0,
        currency1: V4_CURRENCY1,
        fee: 500,
        tick_spacing: 60,
        hooks: Address::ZERO,
    };
    let mut pool_a = StubV4Pool::new(manager_a, key.clone());
    pool_a
        .ticks_after
        .push((80, vec![(-60, 1_000, 1_000), (60, 1_000, -1_000)]));
    let mut pool_b = StubV4Pool::new(manager_b, key);
    pool_b
        .ticks_after
        .push((90, vec![(-120, 2_000, 2_000), (120, 2_000, -2_000)]));
    pool_a.pool_id = V4_POOL_ID;
    pool_b.pool_id = V4_POOL_ID;
    let mut state = StubState::new(V4_CHAIN as u64, 150, Vec::new());
    state.honor_log_address_filter = true;
    state.v4_pools = vec![pool_a, pool_b];
    state
        .logs
        .push(v4_modify_liquidity_log_for_manager(manager_a, 80));
    state.logs.push(v4_modify_liquidity_log_with_ticks(
        manager_b, 90, -120, 120, 2_000,
    ));
    let stub = StubNode::spawn(state);

    let report = fixture.run_at_full(&stub, 150).expect(
        "simultaneous A/B events compute and verify independently, including the full gate",
    );

    assert_eq!(report.total_liquidity_applies, 2);
    let handle = PoolUpdaterDb::borrow_fixture(&fixture.db);
    for (manager, block, ticks) in [
        (manager_a, 80, std::collections::BTreeSet::from([-60, 60])),
        (manager_b, 90, std::collections::BTreeSet::from([-120, 120])),
    ] {
        let state = handle
            .v4_pool_bootstrap_state(V4_CHAIN, manager, &V4_POOL_ID.to_string())
            .unwrap()
            .unwrap();
        assert_eq!(state.state.snapshot_block(), block);
        assert_eq!(
            handle
                .v4_liquidity_map(state.state.pool_id, block)
                .unwrap()
                .into_keys()
                .collect::<std::collections::BTreeSet<_>>(),
            ticks
        );
    }
    assert_eq!(fixture.claim().0, Some(150));
    assert_eq!(fixture.claim_for(exchange_b).0, Some(150));
    let reads = &stub.state().v4_extsload_reads;
    assert!(reads.contains(&(manager_a, Some(150))));
    assert!(reads.contains(&(manager_b, Some(150))));
}

#[test]
fn inherited_verification_reads_each_managers_distinct_committed_map() {
    let manager_a = V4_MANAGER;
    let manager_b = Address::repeat_byte(0x45);
    let fixture = StagedV4Fixture::new(
        "v4-distinct-inherited-manager-maps.db",
        StagedClaim::Marker(50),
    );
    let exchange_b = fixture.add_same_pool_at_manager(manager_b);
    fixture.set_exchange_state(fixture.exchange_id, true, 50);
    fixture.set_exchange_state(exchange_b, true, 50);
    fixture.set_map_stamp_for_manager(manager_a, 50);
    fixture.set_map_stamp_for_manager(manager_b, 50);
    fixture.seed_position_for_manager(manager_a, 60, 1_000, -1_000);
    fixture.seed_position_for_manager(manager_b, 60, 2_000, -2_000);
    let before_a = fixture.pool_state_bytes(manager_a);
    let before_b = fixture.pool_state_bytes(manager_b);

    let key = V4PoolKey {
        currency0: V4_CURRENCY0,
        currency1: V4_CURRENCY1,
        fee: 500,
        tick_spacing: 60,
        hooks: Address::ZERO,
    };
    let mut pool_a = StubV4Pool::new(manager_a, key.clone());
    let mut pool_b = StubV4Pool::new(manager_b, key);
    pool_a.ticks = vec![(60, 1_000, -1_000)];
    pool_b.ticks = vec![(60, 2_000, -2_000)];
    pool_a.pool_id = V4_POOL_ID;
    pool_b.pool_id = V4_POOL_ID;
    let mut state = StubState::new(V4_CHAIN as u64, 150, Vec::new());
    state.v4_pools = vec![pool_a, pool_b];
    let stub = StubNode::spawn(state);

    fixture
        .run_at(&stub, 150)
        .expect("inherited verification compares A with A and B with B");

    assert_eq!(fixture.pool_state_bytes(manager_a), before_a);
    assert_eq!(fixture.pool_state_bytes(manager_b), before_b);
}

#[test]
fn ordinary_sync_advances_only_the_emitting_manager_after_a_is_deactivated() {
    let manager_a = V4_MANAGER;
    let manager_b = Address::repeat_byte(0x45);
    let fixture = StagedV4Fixture::new("v4-sequential-manager-follow.db", StagedClaim::Marker(50));
    let exchange_b = fixture.add_same_pool_at_manager(manager_b);
    fixture.set_exchange_state(fixture.exchange_id, false, 50);
    fixture.set_exchange_state(exchange_b, true, 50);
    fixture.set_map_stamp_for_manager(manager_a, 50);
    fixture.set_map_stamp_for_manager(manager_b, 50);
    let before_a = fixture.pool_state_bytes(manager_a);

    let key = V4PoolKey {
        currency0: V4_CURRENCY0,
        currency1: V4_CURRENCY1,
        fee: 500,
        tick_spacing: 60,
        hooks: Address::ZERO,
    };
    let mut pool_a = StubV4Pool::new(manager_a, key.clone());
    let mut pool_b = StubV4Pool::new(manager_b, key);
    pool_b
        .ticks_after
        .push((80, vec![(-60, 1_000, 1_000), (60, 1_000, -1_000)]));
    pool_a.pool_id = V4_POOL_ID;
    pool_b.pool_id = V4_POOL_ID;
    let mut state = StubState::new(V4_CHAIN as u64, 150, Vec::new());
    state.v4_pools = vec![pool_a, pool_b];
    state
        .logs
        .push(v4_modify_liquidity_log_for_manager(manager_b, 80));
    let stub = StubNode::spawn(state);

    let report = fixture
        .run_at(&stub, 150)
        .expect("B's ordinary follow computes and verifies at B");

    assert_eq!(report.total_liquidity_applies, 1);
    assert_eq!(
        fixture.pool_state_bytes(manager_a),
        before_a,
        "the deactivated manager's row, stamp, and positions stay byte-identical"
    );
    assert_eq!(fixture.claim(), (Some(50), Some("continuous".to_string())));
    assert_eq!(
        fixture.claim_for(exchange_b),
        (Some(150), Some("continuous".to_string()))
    );
    let handle = PoolUpdaterDb::borrow_fixture(&fixture.db);
    let state_b = handle
        .v4_pool_bootstrap_state(V4_CHAIN, manager_b, &V4_POOL_ID.to_string())
        .unwrap()
        .unwrap();
    assert_eq!(state_b.state.snapshot_block(), 80);
    assert_eq!(
        handle
            .v4_liquidity_map(state_b.state.pool_id, 80)
            .unwrap()
            .into_keys()
            .collect::<std::collections::BTreeSet<_>>(),
        std::collections::BTreeSet::from([-60, 60])
    );
}

#[test]
fn mixed_height_sync_does_not_blame_another_manager_for_a_historical_event() {
    let manager_a = V4_MANAGER;
    let manager_b = Address::repeat_byte(0x45);
    let fixture = StagedV4Fixture::new(
        "v4-mixed-height-staged-attribution.db",
        StagedClaim::Marker(50),
    );
    let exchange_b = fixture.add_same_pool_at_manager(manager_b);
    fixture.set_exchange_state(fixture.exchange_id, true, 50);
    fixture.set_exchange_state(exchange_b, true, 100);
    fixture.set_map_stamp_for_manager(manager_a, 50);
    fixture.set_map_stamp_for_manager(manager_b, 100);

    let key = V4PoolKey {
        currency0: V4_CURRENCY0,
        currency1: V4_CURRENCY1,
        fee: 500,
        tick_spacing: 60,
        hooks: Address::ZERO,
    };
    let mut pool_a = StubV4Pool::new(manager_a, key.clone());
    pool_a
        .ticks_after
        .push((80, vec![(-60, 1_000, 1_000), (60, 1_000, -1_000)]));
    let mut pool_b = StubV4Pool::new(manager_b, key);
    pool_a.pool_id = V4_POOL_ID;
    pool_b.pool_id = V4_POOL_ID;
    let mut state = StubState::new(V4_CHAIN as u64, 150, Vec::new());
    state.v4_pools = vec![pool_a, pool_b];
    state
        .logs
        .push(v4_modify_liquidity_log_for_manager(manager_a, 80));
    let stub = StubNode::spawn(state);

    let report = fixture
        .run_at(&stub, 150)
        .expect("A's event predates B's scope and stamp, so B is not staged or blamed");

    assert_eq!(report.total_liquidity_applies, 1);
    assert_eq!(fixture.claim(), (Some(150), Some("continuous".to_string())));
    assert_eq!(
        fixture.claim_for(exchange_b),
        (Some(150), Some("continuous".to_string()))
    );
    let handle = PoolUpdaterDb::borrow_fixture(&fixture.db);
    let state_b = handle
        .v4_pool_bootstrap_state(V4_CHAIN, manager_b, &V4_POOL_ID.to_string())
        .unwrap()
        .unwrap();
    assert_eq!(state_b.state.snapshot_block(), 100);
    assert!(
        handle
            .v4_liquidity_map(state_b.state.pool_id, 100)
            .unwrap()
            .is_empty(),
        "B's map stays byte-identical while A advances"
    );
}

#[test]
fn ordinary_sync_scopes_staged_v4_rows_to_their_manager() {
    let manager_b = Address::repeat_byte(0x45);
    let fixture = StagedV4Fixture::new("v4-two-manager-staged-row.db", StagedClaim::ColdBoot);
    let exchange_b = fixture.add_same_pool_at_manager(manager_b);
    let before = fixture.claim_for(exchange_b);
    let mut state = StubState::new(V4_CHAIN as u64, 150, Vec::new());
    state
        .logs
        .push(v4_initialize_log_for_manager(manager_b, 80));
    let stub = StubNode::spawn(state);

    let error = fixture
        .run(&stub)
        .expect_err("only manager B's exact staged row collides with its Initialize event");

    assert_v4_staged_refusal_for_manager(
        &error,
        manager_b,
        StagedState::Row,
        StagedClaim::ColdBoot,
    );
    assert_eq!(fixture.claim_for(exchange_b), before);
    assert_eq!(fixture.claim(), (None, Some("cold_boot".to_string())));
}

#[test]
fn ordinary_sync_scopes_staged_v4_maps_to_their_manager() {
    let manager_b = Address::repeat_byte(0x45);
    let fixture = StagedV4Fixture::new("v4-two-manager-staged-map.db", StagedClaim::ColdBoot);
    let exchange_b = fixture.add_same_pool_at_manager(manager_b);
    fixture.set_map_stamp_for_manager(manager_b, 100);
    let before = fixture.claim_for(exchange_b);
    let mut state = StubState::new(V4_CHAIN as u64, 150, Vec::new());
    state
        .logs
        .push(v4_modify_liquidity_log_for_manager(manager_b, 80));
    let stub = StubNode::spawn(state);

    let error = fixture
        .run(&stub)
        .expect_err("manager B's staged map is found without a global PoolId lookup");

    assert_v4_staged_refusal_for_manager(
        &error,
        manager_b,
        StagedState::Map {
            stamp: 100,
            event: 80,
        },
        StagedClaim::ColdBoot,
    );
    assert_eq!(fixture.claim_for(exchange_b), before);
    let handle = PoolUpdaterDb::borrow_fixture(&fixture.db);
    let manager_a = handle
        .v4_pool_bootstrap_state(V4_CHAIN, V4_MANAGER, &V4_POOL_ID.to_string())
        .unwrap()
        .unwrap();
    let manager_b = handle
        .v4_pool_bootstrap_state(V4_CHAIN, manager_b, &V4_POOL_ID.to_string())
        .unwrap()
        .unwrap();
    assert_eq!(manager_a.state.last_update, None);
    assert_eq!(manager_b.state.snapshot_block(), 100);
}

#[test]
fn ordinary_sync_refuses_staged_v4_rows_under_either_completeness_claim() {
    for claim in [StagedClaim::ColdBoot, StagedClaim::Marker(50)] {
        let fixture = StagedV4Fixture::new("v4-staged-row.db", claim);
        let before = fixture.claim();
        let mut state = StubState::new(V4_CHAIN as u64, 150, Vec::new());
        state.logs.push(v4_initialize_log(80));
        let stub = StubNode::spawn(state);

        let error = fixture
            .run(&stub)
            .expect_err("an interrupted V4 discovered bootstrap row cannot be inserted again");

        assert_v4_staged_refusal(&error, StagedState::Row, claim);
        assert_eq!(fixture.claim(), before, "the refusal moved no marker");
        let conn = rusqlite::Connection::open(&fixture.path).unwrap();
        let rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM uniswap_v4_pools", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(
            rows, 1,
            "the collision neither duplicated nor replaced the staged row"
        );
    }
}

#[test]
fn ordinary_sync_refuses_staged_v4_maps_under_either_completeness_claim() {
    for claim in [StagedClaim::ColdBoot, StagedClaim::Marker(50)] {
        let fixture = StagedV4Fixture::new("v4-staged-map.db", claim);
        fixture.set_map_stamp(100);
        let before = fixture.claim();
        let mut state = StubState::new(V4_CHAIN as u64, 150, Vec::new());
        state.logs.push(v4_modify_liquidity_log(80));
        let stub = StubNode::spawn(state);

        let error = fixture
            .run(&stub)
            .expect_err("a future-stamped V4 map cannot compute over earlier events");

        assert_v4_staged_refusal(
            &error,
            StagedState::Map {
                stamp: 100,
                event: 80,
            },
            claim,
        );
        assert_eq!(fixture.claim(), before, "the refusal moved no marker");
        let state = PoolUpdaterDb::borrow_fixture(&fixture.db)
            .v4_pool_update_state(&V4_POOL_ID.to_string(), V4_CHAIN)
            .unwrap()
            .unwrap();
        assert_eq!(
            state.snapshot_block(),
            100,
            "the staged map stayed untouched"
        );
    }
}

/// A row an earlier writer stored with mixed-case `pool_hash` text is the same pool:
/// continuous sync computes its `ModifyLiquidity` event instead of dropping it, and
/// the row keeps its own spelling and its own liquidity map.
#[test]
fn continuous_sync_computes_a_mixed_case_stored_v4_identity() {
    let pool_id = B256::repeat_byte(0xab);
    let fixture = StagedV4Fixture::new("v4-mixed-case-row.db", StagedClaim::Marker(50));
    fixture.set_map_stamp(50);
    let canonical = pool_id.to_string();
    let mixed = format!("0x{}", canonical.strip_prefix("0x").unwrap().to_uppercase());
    assert_ne!(mixed, canonical, "the legacy spelling differs as text");
    {
        let conn = fixture.db.lock();
        let updated = conn
            .execute(
                "UPDATE uniswap_v4_pools SET pool_hash = ?1",
                rusqlite::params![&mixed],
            )
            .unwrap();
        assert_eq!(updated, 1, "the fixture's row is the one re-spelled");
    }

    let key = V4PoolKey {
        currency0: V4_CURRENCY0,
        currency1: V4_CURRENCY1,
        fee: 500,
        tick_spacing: 60,
        hooks: Address::ZERO,
    };
    let mut pool = StubV4Pool::new(V4_MANAGER, key);
    pool.pool_id = pool_id;
    pool.ticks_after
        .push((80, vec![(-60, 1_000, 1_000), (60, 1_000, -1_000)]));
    let mut data = vec![0_u8; 128];
    data[..32].copy_from_slice(&I256::try_from(-60_i32).unwrap().to_be_bytes::<32>());
    data[32..64].copy_from_slice(&I256::try_from(60_i32).unwrap().to_be_bytes::<32>());
    data[64..96].copy_from_slice(&I256::try_from(1_000_i32).unwrap().to_be_bytes::<32>());
    let mut state = StubState::new(V4_CHAIN as u64, 150, Vec::new());
    state.v4_pools = vec![pool];
    state.logs.push(v4_log(
        V4_MANAGER,
        vec![
            degenbot_decoders::v4_modify_liquidity_decoder::V4_MODIFY_LIQUIDITY_TOPIC,
            pool_id,
            Address::ZERO.into_word(),
        ],
        data,
        80,
    ));
    let stub = StubNode::spawn(state);

    let report = fixture
        .run_at(&stub, 150)
        .expect("a mixed-case stored identity is the same pool, never an unknown dropped row");

    assert_eq!(
        report.total_liquidity_applies, 1,
        "the ModifyLiquidity event is applied, not dropped"
    );
    assert_eq!(fixture.claim(), (Some(150), Some("continuous".to_string())));
    let handle = PoolUpdaterDb::borrow_fixture(&fixture.db);
    let stored = handle
        .v4_pool_update_state(&mixed, V4_CHAIN)
        .unwrap()
        .expect("the mixed-case row still resolves");
    assert_eq!(stored.snapshot_block(), 80);
    assert_eq!(
        handle
            .v4_liquidity_map(stored.pool_id, 80)
            .unwrap()
            .into_keys()
            .collect::<std::collections::BTreeSet<_>>(),
        std::collections::BTreeSet::from([-60, 60])
    );
    let spelling: String = {
        let conn = rusqlite::Connection::open(&fixture.path).unwrap();
        conn.query_row("SELECT pool_hash FROM uniswap_v4_pools", [], |row| {
            row.get(0)
        })
        .unwrap()
    };
    assert_eq!(spelling, mixed, "the row keeps the spelling it had");
}
