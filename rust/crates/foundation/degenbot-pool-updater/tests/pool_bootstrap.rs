//! The pool snapshot bootstrap's acceptance suite (card OUB6B7 A1-A4, fix wave FW1):
//! a stub-driven run over an enumerable family, the existing marker contract, batch
//! atomicity ACROSS an interrupted run, a V3 family's absolute map, and the refusal /
//! strictness oracles the boundary-1 review added.
//!
//! Every arm drives the SUPPORTED entry points (`run_pool_bootstrap`, and
//! `run_pool_sync` for the adoption arm) over a stub JSON-RPC node, so the run pays
//! its real chain binding, its block observation, its state reads, and its chunk
//! commits exactly as it would against a live endpoint.

#![expect(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use alloy::primitives::{address, Address, B256, U128, U256};
use common::bootstrap_node::{
    aerodrome_v2_pool_created_log, aerodrome_v3_burn_log, block_hash, canonical_aggregate3,
    mismatched_aggregate3, v4_modify_liquidity_log, StubNode, StubPool, StubState, StubV4Pool,
    MULTICALL3,
};
use degenbot_core::runtime::get_runtime;
use degenbot_db::fixture::FixtureDb;
use degenbot_db::pool_lifecycle::PoolLifecycleWriter;
use degenbot_db::sync::{ChunkRefusal, StagedClaim, StagedState, StoppingPolicy, SyncError};
use degenbot_db::PoolUpdaterDb;
use degenbot_pool_updater::run::{
    run_pool_update_with_v4_replay, V4ReplayOptions, V4ReplayRunOutcome,
};
use degenbot_pool_updater::{
    run_pool_bootstrap, run_pool_bootstrap_with_registry, run_pool_sync,
    run_pool_sync_with_registry, BootstrapBatch, BootstrapEnumeration, BootstrapError,
    BootstrapSink, BootstrapStop, ChunkProgress, DiscoveredPool, DiscoveredPoolSet,
    DiscoveredPoolSets, NoBootstrapProgress, NoProgress, PoolBootstrapSpec, PoolSyncError,
    PoolSyncSpec, ProgressSink,
};
use degenbot_pools::{V4PoolKey, V4_DYNAMIC_FEE_FLAG};
use degenbot_rpc::provider::AlloyProvider;
use sha2::{Digest, Sha256};
use tempfile::TempDir;

const CHAIN: i64 = 8453;
const V2_FACTORY: Address = address!("420DD381b31aEf6683db6B902084cB0FFECe40Da");
const V3_FACTORY: Address = address!("5e883F786e8bB6DB61C2D5e6b7D4A0c1b1c4c1f2");
const V4_MANAGER: Address = address!("498581fF718922c3f8e6A244956aF099B2652b2b");
const AERO_V3_FACTORY: Address = address!("5e7BB104d84c7CB9B682AaC2F3d509f5F406809A");
const NOW_MS: i64 = 1_000;

fn stub_pool(index: u8, factory: Address) -> StubPool {
    StubPool {
        pool: Address::repeat_byte(index),
        token0: Address::repeat_byte(0xa0),
        token1: Address::repeat_byte(0xb0 + index),
        factory,
        reserves: (1_000 * u128::from(index), 2_000, 1_700_000_000),
        solidly: Some((index % 2 == 0, 30)),
        ticks: Vec::new(),
        tick_spacing: 10,
        sqrt_price: 1,
        v3_fee: None,
    }
}

/// A distinct 20-byte address for enumeration index `index`: the low bytes carry it, so a
/// large stub factory answers a genuinely distinct pool per entry.
fn indexed_address(index: u32) -> Address {
    let mut bytes = [0_u8; 20];
    bytes[16..].copy_from_slice(&index.to_be_bytes());
    Address::from(bytes)
}

fn stub_v3_pool() -> StubPool {
    StubPool {
        pool: Address::repeat_byte(7),
        token0: Address::repeat_byte(0xa0),
        token1: Address::repeat_byte(0xb7),
        factory: V3_FACTORY,
        reserves: (0, 0, 0),
        solidly: None,
        ticks: vec![(0, 1_000, -1_000), (3_000, 2_000, 500)],
        tick_spacing: 10,
        sqrt_price: 1,
        v3_fee: Some(100),
    }
}

fn provider(stub: &StubNode) -> AlloyProvider {
    get_runtime()
        .block_on(AlloyProvider::new(&stub.url, 3))
        .expect("the stub's provider opens")
}

/// A migrated temp DB with one ACTIVE exchange claiming the cold-boot cursor.
fn seeded_db(dir: &Path, name: &str, file_name: &str) -> (PathBuf, i64) {
    let path = dir.join(file_name);
    let (db, _state) = FixtureDb::open_for_writes(&path).expect("the harness DB opens");
    let factory = if name.contains("v3") {
        V3_FACTORY
    } else {
        V2_FACTORY
    };
    let exchange = db
        .upsert_exchange(CHAIN, name, factory, None)
        .expect("the exchange row is writable");
    let conn = rusqlite::Connection::open(&path).expect("the harness DB reopens");
    conn.execute(
        "UPDATE exchanges SET active = 1, cursor_origin = 'cold_boot' WHERE id = ?1",
        [exchange.id],
    )
    .expect("the seed states the cold-boot claim");
    (path, exchange.id)
}

fn seeded_v4_db(dir: &Path, file_name: &str, manager: Address) -> (PathBuf, i64) {
    let path = dir.join(file_name);
    let (db, _state) = FixtureDb::open_for_writes(&path).expect("the harness DB opens");
    let exchange = db
        .upsert_exchange(CHAIN, "uniswap_v4", V4_MANAGER, None)
        .expect("the V4 exchange row is writable");
    db.upsert_pool_manager(manager, CHAIN, "uniswap_v4", None, exchange.id)
        .expect("the configured PoolManager is writable");
    let conn = rusqlite::Connection::open(&path).expect("the harness DB reopens");
    conn.execute(
        "UPDATE exchanges SET active = 1, cursor_origin = 'cold_boot' WHERE id = ?1",
        [exchange.id],
    )
    .expect("the seed states the cold-boot claim");
    (path, exchange.id)
}

fn write_v4_registry(dir: &Path, pools: &[StubV4Pool], target: u64) -> DiscoveredPoolSets {
    let manager = pools.first().map_or(V4_MANAGER, |pool| pool.manager);
    let rows = pools.iter().fold(String::new(), |mut encoded, pool| {
        let row = serde_json::json!({
            "manager": pool.manager.to_string(),
            "poolId": pool.pool_id.to_string(),
            "currency0": pool.key.currency0.to_string(),
            "currency1": pool.key.currency1.to_string(),
            "fee": pool.key.fee,
            "tickSpacing": pool.key.tick_spacing,
            "hooks": pool.key.hooks.to_string(),
            "createdBlock": 50,
            "createdBlockHash": B256::repeat_byte(0x11).to_string(),
            "createdTx": B256::repeat_byte(0x22).to_string(),
            "logIndex": 0,
        });
        encoded.push_str(&serde_json::to_string(&row).unwrap());
        encoded.push('\n');
        encoded
    });
    let registry_path = dir.join("v4-registry.jsonl");
    std::fs::write(&registry_path, &rows).unwrap();
    let manifest = serde_json::json!({
        "schemaVersion": 2,
        "family": "uniswap_v4",
        "manager": manager.to_string(),
        "deploymentBlock": 1,
        "targetBlock": target,
        "targetBlockHash": block_hash(target),
        "rangeCount": 1,
        "eventCount": pools.len(),
        "uniquePoolCount": pools.len(),
        "registryPath": registry_path,
        "registrySha256": alloy::hex::encode(Sha256::digest(rows.as_bytes())),
    });
    let manifest_path = dir.join("v4-manifest.json");
    std::fs::write(&manifest_path, serde_json::to_vec(&manifest).unwrap()).unwrap();
    DiscoveredPoolSets::load_manifest(&manifest_path).expect("the V4 fixture registry loads")
}

fn bootstrap_spec(
    block: Option<u64>,
    batch_size: usize,
    max_batches: Option<usize>,
    provider: AlloyProvider,
) -> PoolBootstrapSpec {
    PoolBootstrapSpec {
        chain_id: CHAIN,
        block,
        batch_size,
        max_batches,
        cancel: Arc::new(AtomicBool::new(false)),
        progress: Arc::new(NoBootstrapProgress) as Arc<dyn BootstrapSink>,
        provider,
        now_ms: NOW_MS,
    }
}

fn update_spec(provider: AlloyProvider, block: u64) -> PoolSyncSpec {
    PoolSyncSpec {
        chain_id: CHAIN,
        stopping: StoppingPolicy::update_at(block),
        chunk_size: 500,
        max_block_range: 1_000,
        max_chunks: None,
        verify_all_interval: None,
        verify_all_at_completion: false,
        cancel: Arc::new(AtomicBool::new(false)),
        progress: Arc::new(NoProgress) as Arc<dyn ProgressSink>,
        provider,
        now_ms: NOW_MS,
        poll_ms: 1,
        checkpoint_cadence: 0,
    }
}

/// One exchange row's `(marker, origin, anchor hash)`.
fn marker(path: &Path, exchange_id: i64) -> (Option<i64>, Option<String>, Option<String>) {
    let conn = read_only(path);
    conn.query_row(
        "SELECT last_update_block, cursor_origin, last_update_block_hash FROM exchanges WHERE id = ?1",
        [exchange_id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )
    .expect("the exchange row is readable")
}

fn read_only(path: &Path) -> rusqlite::Connection {
    rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .expect("the harness DB reopens read-only")
}

fn scalar(path: &Path, sql: &str, params: impl rusqlite::Params) -> i64 {
    read_only(path)
        .query_row(sql, params, |row| row.get(0))
        .expect("the assertion query runs")
}

/// A sink that records every enumeration leg and raises the run's cancel flag on the first
/// one it sees, so a >1-leg enumeration stops INSIDE the enumeration.
struct CancellingSink {
    cancel: Arc<AtomicBool>,
    seen: std::sync::Mutex<Vec<(u64, u64)>>,
    batches: std::sync::atomic::AtomicUsize,
}

impl BootstrapSink for CancellingSink {
    fn report_batch(&self, _batch: &BootstrapBatch) {
        self.batches
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    }

    fn report_enumeration(&self, progress: &BootstrapEnumeration) {
        self.seen
            .lock()
            .expect("the leg log locks")
            .push((progress.read, progress.total));
        self.cancel
            .store(true, std::sync::atomic::Ordering::Release);
    }
}

struct CancelAfterChunks {
    cancel: Arc<AtomicBool>,
    seen: std::sync::atomic::AtomicUsize,
    after: usize,
}

impl ProgressSink for CancelAfterChunks {
    fn report_chunk(&self, _progress: &ChunkProgress) {
        if self.seen.fetch_add(1, std::sync::atomic::Ordering::AcqRel) + 1 >= self.after {
            self.cancel
                .store(true, std::sync::atomic::Ordering::Release);
        }
    }
}

/// A sink that only records enumeration legs (and ignores committed batches).
#[derive(Default)]
struct LegSink {
    seen: std::sync::Mutex<Vec<(u64, u64)>>,
}

impl BootstrapSink for LegSink {
    fn report_batch(&self, _batch: &BootstrapBatch) {}

    fn report_enumeration(&self, progress: &BootstrapEnumeration) {
        self.seen
            .lock()
            .expect("the leg log locks")
            .push((progress.read, progress.total));
    }
}

/// How many run-registry rows are NOT terminal ('stopped'/'failed'): a run that took the
/// fences and failed must leave none, or the next writer is locked out.
fn live_registry_rows(path: &Path) -> i64 {
    scalar(
        path,
        "SELECT COUNT(*) FROM updater_run_registry WHERE lifecycle NOT IN ('stopped','failed')",
        [],
    )
}

/// The cold-boot claim a never-bootstrapped exchange states.
fn base_claim() -> (Option<i64>, Option<String>, Option<String>) {
    (None, Some("cold_boot".to_string()), None)
}

/// `keccak256(signature)[0..4]` - a selector derived here rather than hand-copied, so the
/// stub-shaped calls the envelope test builds cannot drift from their signatures.
fn selector(signature: &str) -> Vec<u8> {
    alloy::primitives::keccak256(signature.as_bytes())[..4].to_vec()
}

/// A1: one enumerable V2 family populates every enumerated pool with EXACTLY zero
/// `eth_getLogs` calls, and the run's marker is the existing contract: (H,
/// `continuous`, hash(block H)).
#[test]
fn a1_enumeration_populates_pools_without_logs() {
    let stub = StubNode::spawn(StubState::new(
        CHAIN as u64,
        100,
        (1..=3).map(|index| stub_pool(index, V2_FACTORY)).collect(),
    ));
    let dir = TempDir::new().unwrap();
    let (path, exchange_id) = seeded_db(dir.path(), "aerodrome_v2", "a1.db");
    let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();

    let report = run_pool_bootstrap(
        &PoolUpdaterDb::borrow_fixture(&db),
        bootstrap_spec(Some(100), 1024, None, provider(&stub)),
    )
    .expect("the bootstrap completes");

    assert_eq!(report.outcome, BootstrapStop::Complete);
    assert_eq!(report.block, Some(100), "one read block for the whole run");
    assert_eq!(report.batches_committed, 1, "three pools fit one batch");
    assert_eq!(report.pools_committed, 3);
    assert_eq!(report.pools_remaining, 0);
    assert_eq!(report.committed_through, Some(100));
    assert_eq!(report.exchanges.len(), 1);
    assert_eq!(report.exchanges[0].enumerated, 3);
    assert_eq!(report.exchanges[0].already_committed, 0);

    let stub_state = stub.state();
    assert_eq!(
        stub_state.get_logs_count(),
        0,
        "a bootstrap reads no logs: enumeration + state reads only"
    );
    assert_eq!(
        stub_state.eth_calls, 4,
        "the count, one enumeration batch, one shared state batch, and one shared fee batch"
    );
    drop(stub_state);

    assert_eq!(
        marker(&path, exchange_id),
        (
            Some(100),
            Some("continuous".to_string()),
            Some(block_hash(100))
        ),
        "the marker is (H, continuous, hash(block H))"
    );
    assert_eq!(
        scalar(
            &path,
            "SELECT COUNT(*) FROM pools WHERE exchange_id = ?1",
            [exchange_id]
        ),
        3
    );
    assert_eq!(
        scalar(
            &path,
            "SELECT COUNT(*) FROM aerodrome_v2_pools WHERE pool_id IN \
             (SELECT id FROM pools WHERE exchange_id = ?1)",
            [exchange_id]
        ),
        3,
        "the Solidly subclass rows carry the read stable flag and fee"
    );
    assert_eq!(
        scalar(
            &path,
            "SELECT fee_token0 FROM aerodrome_v2_pools WHERE pool_id IN \
             (SELECT id FROM pools WHERE exchange_id = ?1) ORDER BY pool_id LIMIT 1",
            [exchange_id]
        ),
        30,
        "Aerodrome's basis-point fee comes from the factory's getFee"
    );
}

/// R2-C-01: an EMPTY factory still commits ONE anchored finalizer chunk, so a run
/// that reports `committed_through` names a marker that exists. The chunk is the
/// existing marker contract: (H, `continuous`, hash(H)).
#[test]
fn an_empty_factory_commits_one_anchored_marker_chunk() {
    let stub = StubNode::spawn(StubState::new(CHAIN as u64, 100, Vec::new()));
    let dir = TempDir::new().unwrap();
    let (path, exchange_id) = seeded_db(dir.path(), "aerodrome_v2", "empty_factory.db");
    let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();

    let report = run_pool_bootstrap(
        &PoolUpdaterDb::borrow_fixture(&db),
        bootstrap_spec(Some(100), 1024, None, provider(&stub)),
    )
    .expect("an empty factory completes");

    assert_eq!(report.outcome, BootstrapStop::Complete);
    assert_eq!(report.block, Some(100));
    assert_eq!(report.pools_committed, 0);
    assert_eq!(report.pools_remaining, 0);
    assert_eq!(
        report.batches_committed, 1,
        "the marker-only finalizer is one committed chunk, not zero"
    );
    assert_eq!(report.committed_through, Some(100));
    assert_eq!(
        marker(&path, exchange_id),
        (
            Some(100),
            Some("continuous".to_string()),
            Some(block_hash(100))
        ),
        "the block the report claims is the block the marker states"
    );
    assert_eq!(
        scalar(
            &path,
            "SELECT COUNT(*) FROM pools WHERE exchange_id = ?1",
            [exchange_id]
        ),
        0
    );
}

/// R2-C-01: a run whose enumeration is entirely precommitted is the other zero-pending
/// shape - it owes no pool but still owes the marker, so it commits the finalizer chunk
/// and nothing else.
#[test]
fn a_fully_precommitted_run_commits_the_marker_chunk() {
    let stub = StubNode::spawn(StubState::new(
        CHAIN as u64,
        150,
        (1..=3).map(|index| stub_pool(index, V2_FACTORY)).collect(),
    ));
    let dir = TempDir::new().unwrap();
    let (path, exchange_id) = seeded_db(dir.path(), "aerodrome_v2", "precommitted.db");
    let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();

    let first = run_pool_bootstrap(
        &PoolUpdaterDb::borrow_fixture(&db),
        bootstrap_spec(Some(100), 1024, None, provider(&stub)),
    )
    .expect("the first run commits every pool at its pin");
    assert_eq!(first.committed_through, Some(100));

    let second = run_pool_bootstrap(
        &PoolUpdaterDb::borrow_fixture(&db),
        bootstrap_spec(None, 1024, None, provider(&stub)),
    )
    .expect("the precommitted run still states the height it read");

    assert_eq!(second.outcome, BootstrapStop::Complete);
    assert_eq!(second.block, Some(150));
    assert_eq!(
        second.pools_committed, 0,
        "every pool was already committed"
    );
    assert_eq!(second.exchanges[0].already_committed, 3);
    assert_eq!(
        second.batches_committed, 1,
        "one marker-only finalizer chunk, and no row batch"
    );
    assert_eq!(second.committed_through, Some(150));
    assert_eq!(
        marker(&path, exchange_id),
        (
            Some(150),
            Some("continuous".to_string()),
            Some(block_hash(150))
        )
    );
    assert_eq!(
        scalar(
            &path,
            "SELECT COUNT(*) FROM pools WHERE exchange_id = ?1",
            [exchange_id]
        ),
        3,
        "the finalizer writes no pool row"
    );
}

/// R2-C-01: the finalizer is idempotent in rows — every rerun of the same empty
/// enumeration commits exactly ONE marker-only chunk at the block it read, duplicates no
/// pool row, and restates the marker contract.
#[test]
fn an_idempotent_rerun_restates_the_marker_once_and_duplicates_no_row() {
    let stub = StubNode::spawn(StubState::new(CHAIN as u64, 150, Vec::new()));
    let dir = TempDir::new().unwrap();
    let (path, exchange_id) = seeded_db(dir.path(), "aerodrome_v2", "idempotent.db");
    let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();

    let first = run_pool_bootstrap(
        &PoolUpdaterDb::borrow_fixture(&db),
        bootstrap_spec(Some(100), 1024, None, provider(&stub)),
    )
    .expect("the empty factory completes at its pin");
    assert_eq!(first.committed_through, Some(100));

    // Each rerun finalizes the same (empty) enumeration again: one marker-only chunk,
    // zero rows, and the marker restated at the block that run read.
    for (ceiling, expected) in [(150_u64, Some(150_u64)), (200, Some(200))] {
        {
            let mut held = stub.state();
            held.finalized = ceiling;
            held.latest = ceiling + 2;
        }
        let rerun = run_pool_bootstrap(
            &PoolUpdaterDb::borrow_fixture(&db),
            bootstrap_spec(None, 1024, None, provider(&stub)),
        )
        .expect("the rerun completes");
        assert_eq!(rerun.outcome, BootstrapStop::Complete);
        assert_eq!(rerun.batches_committed, 1, "one finalizer chunk per run");
        assert_eq!(rerun.pools_committed, 0);
        assert_eq!(rerun.pools_remaining, 0);
        assert_eq!(rerun.committed_through, expected);
        assert_eq!(
            marker(&path, exchange_id),
            (
                expected.map(|height| i64::try_from(height).unwrap()),
                Some("continuous".to_string()),
                expected.map(block_hash)
            )
        );
    }
    assert_eq!(first.batches_committed, 1);
    assert_eq!(
        scalar(
            &path,
            "SELECT COUNT(*) FROM pools WHERE exchange_id = ?1",
            [exchange_id]
        ),
        0,
        "no rerun ever writes a pool row"
    );
}

/// A2: a later `run_pool_sync` STARTS AT H+1 - it adopts the marker instead of
/// re-booting, and fetches no history.
#[test]
fn update_initializes_a_v2_cold_boot_without_a_log_scan() {
    let stub = StubNode::spawn(StubState::new(
        CHAIN as u64,
        100,
        (1..=3).map(|index| stub_pool(index, V2_FACTORY)).collect(),
    ));
    let dir = TempDir::new().unwrap();
    let (path, exchange_id) = seeded_db(dir.path(), "aerodrome_v2", "auto-update.db");
    let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();

    let report = run_pool_sync(
        &PoolUpdaterDb::borrow_fixture(&db),
        PoolSyncSpec {
            chain_id: CHAIN,
            stopping: StoppingPolicy::update_at(100),
            chunk_size: 500,
            max_block_range: 1_000,
            max_chunks: None,
            verify_all_interval: None,
            verify_all_at_completion: false,
            cancel: Arc::new(AtomicBool::new(false)),
            progress: Arc::new(NoProgress) as Arc<dyn ProgressSink>,
            provider: provider(&stub),
            now_ms: NOW_MS,
            poll_ms: 1,
            checkpoint_cadence: 0,
        },
    )
    .expect("update initializes the cold V2 exchange");

    assert_eq!(report.total_pools_written, 3);
    assert_eq!(report.chunks_committed, 0);
    assert_eq!(
        marker(&path, exchange_id),
        (
            Some(100),
            Some("continuous".to_string()),
            Some(block_hash(100))
        )
    );
    let state = stub.state();
    assert_eq!(state.get_logs_count(), 0);
    assert_eq!(
        state
            .block_tags
            .iter()
            .filter(|tag| tag.as_str() == "finalized")
            .count(),
        1,
        "snapshot and update share one finalized observation"
    );
}

#[test]
fn sync_initializes_a_v2_cold_boot_then_follows_at_h_plus_one() {
    let stub = StubNode::spawn(StubState::new(
        CHAIN as u64,
        100,
        vec![stub_pool(1, V2_FACTORY)],
    ));
    let dir = TempDir::new().unwrap();
    let (path, exchange_id) = seeded_db(dir.path(), "aerodrome_v2", "auto-sync.db");
    let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();

    let cancel = Arc::new(AtomicBool::new(false));
    let report = run_pool_sync(
        &PoolUpdaterDb::borrow_fixture(&db),
        PoolSyncSpec {
            chain_id: CHAIN,
            stopping: StoppingPolicy::sync(),
            chunk_size: 500,
            max_block_range: 1_000,
            max_chunks: None,
            verify_all_interval: None,
            verify_all_at_completion: false,
            cancel: cancel.clone(),
            progress: Arc::new(CancelAfterChunks {
                cancel,
                seen: std::sync::atomic::AtomicUsize::new(0),
                after: 2,
            }) as Arc<dyn ProgressSink>,
            provider: provider(&stub),
            now_ms: NOW_MS,
            poll_ms: 1,
            checkpoint_cadence: 0,
        },
    )
    .expect("sync initializes and follows two blocks");

    assert_eq!(report.total_pools_written, 1);
    assert_eq!(report.committed_through, Some(102));
    assert_eq!(stub.state().lowest_log_from_block(), Some(101));
    assert_eq!(
        stub.state()
            .block_tags
            .iter()
            .filter(|tag| tag.as_str() == "finalized")
            .count(),
        3,
        "one startup observation, the finalized baseline header, and one follow observation"
    );
    assert_eq!(
        marker(&path, exchange_id),
        (
            Some(102),
            Some("continuous".to_string()),
            Some(block_hash(102))
        )
    );
}

#[test]
fn a2_a_later_sync_resumes_at_h_plus_one() {
    let stub = StubNode::spawn(StubState::new(
        CHAIN as u64,
        101,
        vec![stub_pool(1, V2_FACTORY)],
    ));
    let dir = TempDir::new().unwrap();
    let (path, exchange_id) = seeded_db(dir.path(), "aerodrome_v2", "a2.db");
    let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();

    let report = run_pool_bootstrap(
        &PoolUpdaterDb::borrow_fixture(&db),
        bootstrap_spec(Some(100), 1024, None, provider(&stub)),
    )
    .expect("the bootstrap completes");
    assert_eq!(report.pools_committed, 1);
    assert_eq!(report.block, Some(100), "the snapshot is exact at its pin");
    assert_eq!(
        marker(&path, exchange_id).0,
        Some(100),
        "the snapshot commits at its pinned block"
    );

    let sync = run_pool_sync(
        &PoolUpdaterDb::borrow_fixture(&db),
        PoolSyncSpec {
            chain_id: CHAIN,
            stopping: StoppingPolicy::update_at(101),
            chunk_size: 500,
            max_block_range: 1_000,
            max_chunks: None,
            verify_all_interval: None,
            verify_all_at_completion: false,
            cancel: Arc::new(AtomicBool::new(false)),
            progress: Arc::new(NoProgress) as Arc<dyn ProgressSink>,
            provider: provider(&stub),
            now_ms: NOW_MS,
            poll_ms: 1,
            checkpoint_cadence: 0,
        },
    )
    .expect("the sync adopts the snapshot marker");

    assert_eq!(sync.committed_through, Some(101));
    assert_eq!(
        stub.state().lowest_log_from_block(),
        Some(101),
        "the follow phase reads from H+1: never a re-boot, never a history fetch"
    );
    // The unified engine's own epilogue re-states the hash-bearing baseline at the
    // watermark it just committed, so the adopted row keeps the existing marker
    // contract without a second bootstrap.
    assert_eq!(
        marker(&path, exchange_id),
        (
            Some(101),
            Some("continuous".to_string()),
            Some(block_hash(101))
        ),
        "the sync advanced the same continuous claim"
    );
}

/// A3: an interrupted multi-batch run leaves the marker UNCHANGED (the run states no
/// completeness claim over pools it has not read), its committed rows durable, and no
/// duplicate on the rerun that finishes the enumeration.
#[test]
fn a3_an_interrupted_run_leaves_the_marker_unchanged_and_resumes() {
    let mut state = StubState::new(
        CHAIN as u64,
        100,
        (1..=5).map(|index| stub_pool(index, V2_FACTORY)).collect(),
    );
    state.advance = true;
    let stub = StubNode::spawn(state);
    let dir = TempDir::new().unwrap();
    let (path, exchange_id) = seeded_db(dir.path(), "aerodrome_v2", "a3.db");
    let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();

    let first = run_pool_bootstrap(
        &PoolUpdaterDb::borrow_fixture(&db),
        bootstrap_spec(None, 2, Some(2), provider(&stub)),
    )
    .expect("the bounded run stops at its batch limit");
    assert_eq!(first.outcome, BootstrapStop::BatchLimit);
    assert_eq!(first.batches_committed, 2);
    assert_eq!(first.pools_committed, 4);
    assert_eq!(first.pools_remaining, 1, "the fifth pool is unprocessed");
    assert_eq!(
        first.committed_through, None,
        "an interrupted run states no completeness claim"
    );
    assert_eq!(
        marker(&path, exchange_id),
        base_claim(),
        "two rows-only batches leave the cold-boot claim exactly as it was"
    );
    assert_eq!(
        scalar(
            &path,
            "SELECT COUNT(*) FROM pools WHERE exchange_id = ?1",
            [exchange_id]
        ),
        4,
        "two batches of two pools are durable"
    );
    let committed: BTreeSet<Address> = (1..=4).map(|index| Address::repeat_byte(index)).collect();

    stub.state().sub_calls.clear();
    let second = run_pool_bootstrap(
        &PoolUpdaterDb::borrow_fixture(&db),
        bootstrap_spec(None, 2, None, provider(&stub)),
    )
    .expect("the rerun finishes the enumeration");
    assert_eq!(second.outcome, BootstrapStop::Complete);
    assert_eq!(second.batches_committed, 1);
    assert_eq!(second.pools_committed, 1, "only the uncommitted pool");
    assert_eq!(second.pools_remaining, 0);
    assert_eq!(second.exchanges[0].already_committed, 4);
    assert_eq!(
        marker(&path, exchange_id),
        (
            Some(i64::try_from(second.block.expect("the rerun read a block")).unwrap()),
            Some("continuous".to_string()),
            second.block.map(block_hash),
        ),
        "the completing run states its own read block and that block's hash"
    );
    assert_eq!(
        scalar(
            &path,
            "SELECT COUNT(*) FROM pools WHERE exchange_id = ?1",
            [exchange_id]
        ),
        5,
        "the rerun writes the last pool and duplicates none"
    );
    assert_eq!(
        scalar(
            &path,
            "SELECT COUNT(DISTINCT address) FROM pools WHERE exchange_id = ?1",
            [exchange_id]
        ),
        5
    );
    let re_read: Vec<Address> = stub
        .state()
        .sub_calls
        .iter()
        .copied()
        .filter(|target| committed.contains(target))
        .collect();
    // The resume re-reads each committed pair's identity and fee for the final
    // anchored commit's refresh (R3-C-01) - the sub-calls name them - but it never
    // re-creates a row: the count assertions above hold that line.
    assert!(
        committed.iter().all(|pool| re_read.contains(pool)),
        "the rerun re-reads each committed pair for its fee refresh, but named {re_read:?}"
    );
    assert_eq!(stub.state().get_logs_count(), 0);
}

#[test]
fn update_initializes_a_discovered_v3_cold_boot() {
    let pool = stub_v3_pool();
    let stub = StubNode::spawn(StubState::new(CHAIN as u64, 100, vec![pool.clone()]));
    let dir = TempDir::new().unwrap();
    let (path, exchange_id) = seeded_db(dir.path(), "uniswap_v3", "discovered-v3.db");
    let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
    let registry = DiscoveredPoolSets::from_set(
        V3_FACTORY,
        DiscoveredPoolSet {
            target_block: 100,
            target_hash: block_hash(100).parse().unwrap(),
            pools: vec![DiscoveredPool {
                address: pool.pool,
                created_block: 50,
            }],
        },
    );

    let report = run_pool_sync_with_registry(
        &PoolUpdaterDb::borrow_fixture(&db),
        PoolSyncSpec {
            chain_id: CHAIN,
            stopping: StoppingPolicy::update_at(100),
            chunk_size: 500,
            max_block_range: 1_000,
            max_chunks: None,
            verify_all_interval: None,
            verify_all_at_completion: false,
            cancel: Arc::new(AtomicBool::new(false)),
            progress: Arc::new(NoProgress) as Arc<dyn ProgressSink>,
            provider: provider(&stub),
            now_ms: NOW_MS,
            poll_ms: 1,
            checkpoint_cadence: 0,
        },
        &registry,
    )
    .expect("update initializes the discovered V3 registry");

    assert_eq!(report.total_pools_written, 1);
    assert_eq!(report.total_liquidity_applies, 1);
    assert_eq!(report.to_block, 100);
    assert_eq!(report.committed_through, Some(100));
    assert_eq!(stub.state().get_logs_count(), 0);
    assert_eq!(
        marker(&path, exchange_id),
        (
            Some(100),
            Some("continuous".to_string()),
            Some(block_hash(100))
        )
    );
    let pool_id = scalar(
        &path,
        "SELECT id FROM pools WHERE exchange_id = ?1",
        [exchange_id],
    );
    let map = PoolUpdaterDb::borrow_fixture(&db)
        .v3_liquidity_map(pool_id, 100)
        .expect("the discovered pool's committed map is readable");
    assert_eq!(map.len(), 2);
}

#[test]
fn canonical_v3_resume_skips_current_immutable_rows() {
    let pool_a = stub_v3_pool();
    let mut pool_b = stub_v3_pool();
    pool_b.pool = Address::repeat_byte(8);
    pool_b.token1 = Address::repeat_byte(0xb8);
    let stub = StubNode::spawn(StubState::new(
        CHAIN as u64,
        100,
        vec![pool_a.clone(), pool_b.clone()],
    ));
    let dir = TempDir::new().unwrap();
    let (path, exchange_id) = seeded_db(dir.path(), "uniswap_v3", "settled-resume.db");
    let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
    let registry = DiscoveredPoolSets::from_set(
        V3_FACTORY,
        DiscoveredPoolSet {
            target_block: 100,
            target_hash: block_hash(100).parse().unwrap(),
            pools: [pool_a, pool_b]
                .into_iter()
                .map(|pool| DiscoveredPool {
                    address: pool.pool,
                    created_block: 50,
                })
                .collect(),
        },
    );
    let first = run_pool_sync_with_registry(
        &PoolUpdaterDb::borrow_fixture(&db),
        update_spec(provider(&stub), 100),
        &registry,
    )
    .expect("the initial discovered bootstrap completes");
    assert_eq!(first.total_pools_written, 2);
    assert_eq!(first.total_liquidity_applies, 2);

    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute(
        "UPDATE exchanges SET last_update_block = NULL, last_update_block_hash = NULL, \
         cursor_origin = 'cold_boot' WHERE id = ?1",
        [exchange_id],
    )
    .unwrap();
    drop(conn);
    {
        let mut state = stub.state();
        state.sub_calls.clear();
        state.eth_calls = 0;
    }

    let resumed = run_pool_sync_with_registry(
        &PoolUpdaterDb::borrow_fixture(&db),
        update_spec(provider(&stub), 100),
        &registry,
    )
    .expect("the settled rows need only the final marker");
    assert_eq!(resumed.total_pools_written, 0);
    assert_eq!(resumed.total_liquidity_applies, 0);
    assert_eq!(stub.state().eth_calls, 0);
    assert!(stub.state().sub_calls.is_empty());
    assert_eq!(
        marker(&path, exchange_id),
        (
            Some(100),
            Some("continuous".to_string()),
            Some(block_hash(100))
        )
    );
}

#[test]
fn dynamic_v3_resume_batches_identity_and_map_reads() {
    let pool_a = stub_v3_pool();
    let mut pool_b = stub_v3_pool();
    pool_b.pool = Address::repeat_byte(8);
    pool_b.token1 = Address::repeat_byte(0xb8);
    let stub = StubNode::spawn(StubState::new(
        CHAIN as u64,
        100,
        vec![pool_a.clone(), pool_b.clone()],
    ));
    let dir = TempDir::new().unwrap();
    let (path, exchange_id) = seeded_db(dir.path(), "aerodrome_v3", "dynamic-batch.db");
    let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
    let first = run_pool_bootstrap(
        &PoolUpdaterDb::borrow_fixture(&db),
        bootstrap_spec(Some(100), 1_024, None, provider(&stub)),
    )
    .expect("the dynamic pools initialize");
    assert_eq!(first.pools_committed, 2);

    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute(
        "UPDATE exchanges SET last_update_block = NULL, last_update_block_hash = NULL, \
         cursor_origin = 'cold_boot' WHERE id = ?1",
        [exchange_id],
    )
    .unwrap();
    drop(conn);
    {
        let mut state = stub.state();
        state.sub_calls.clear();
        state.eth_calls = 0;
    }

    let resumed = run_pool_bootstrap(
        &PoolUpdaterDb::borrow_fixture(&db),
        bootstrap_spec(Some(100), 1_024, None, provider(&stub)),
    )
    .expect("the dynamic final refresh completes");
    assert_eq!(resumed.pools_committed, 0);
    assert_eq!(resumed.liquidity_maps_committed, 2);
    assert_eq!(
        stub.state().eth_calls,
        7,
        "factory count + enumeration + shared identity + slot0 + two bitmap waves + shared ticks"
    );
}

#[test]
fn discovered_v3_pool_must_answer_the_manifest_factory() {
    let mut pool = stub_v3_pool();
    pool.factory = Address::repeat_byte(0x99);
    let stub = StubNode::spawn(StubState::new(CHAIN as u64, 100, vec![pool.clone()]));
    let dir = TempDir::new().unwrap();
    let (path, exchange_id) = seeded_db(dir.path(), "uniswap_v3", "foreign-discovered-v3.db");
    let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
    let registry = DiscoveredPoolSets::from_set(
        V3_FACTORY,
        DiscoveredPoolSet {
            target_block: 100,
            target_hash: block_hash(100).parse().unwrap(),
            pools: vec![DiscoveredPool {
                address: pool.pool,
                created_block: 50,
            }],
        },
    );

    let error = run_pool_sync_with_registry(
        &PoolUpdaterDb::borrow_fixture(&db),
        PoolSyncSpec {
            chain_id: CHAIN,
            stopping: StoppingPolicy::update_at(100),
            chunk_size: 500,
            max_block_range: 1_000,
            max_chunks: None,
            verify_all_interval: None,
            verify_all_at_completion: false,
            cancel: Arc::new(AtomicBool::new(false)),
            progress: Arc::new(NoProgress) as Arc<dyn ProgressSink>,
            provider: provider(&stub),
            now_ms: NOW_MS,
            poll_ms: 1,
            checkpoint_cadence: 0,
        },
        &registry,
    )
    .expect_err("a discovered pool from a foreign factory is refused");

    assert!(
        matches!(
            error,
            PoolSyncError::Bootstrap(BootstrapError::ShapeMismatch { .. })
        ),
        "the factory mismatch is a typed shape refusal: {error}"
    );
    assert_eq!(marker(&path, exchange_id), base_claim());
    assert_eq!(
        scalar(
            &path,
            "SELECT COUNT(*) FROM pools WHERE exchange_id = ?1",
            [exchange_id]
        ),
        0
    );
}

#[test]
fn mixed_cold_boot_uses_the_registry_height_then_catches_up() {
    let v2 = stub_pool(1, V2_FACTORY);
    let v3 = stub_v3_pool();
    let stub = StubNode::spawn(StubState::new(CHAIN as u64, 100, vec![v2, v3.clone()]));
    stub.state().factory_deployments.push((V2_FACTORY, 95));
    let dir = TempDir::new().unwrap();
    let (path, v2_id) = seeded_db(dir.path(), "aerodrome_v2", "mixed-discovered.db");
    let (_, v3_id) = seeded_db(dir.path(), "uniswap_v3", "mixed-discovered.db");
    let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
    let registry = DiscoveredPoolSets::from_set(
        V3_FACTORY,
        DiscoveredPoolSet {
            target_block: 90,
            target_hash: block_hash(90).parse().unwrap(),
            pools: vec![DiscoveredPool {
                address: v3.pool,
                created_block: 50,
            }],
        },
    );

    let report = run_pool_sync_with_registry(
        &PoolUpdaterDb::borrow_fixture(&db),
        PoolSyncSpec {
            chain_id: CHAIN,
            stopping: StoppingPolicy::update_at(100),
            chunk_size: 500,
            max_block_range: 1_000,
            max_chunks: None,
            verify_all_interval: None,
            verify_all_at_completion: false,
            cancel: Arc::new(AtomicBool::new(false)),
            progress: Arc::new(NoProgress) as Arc<dyn ProgressSink>,
            provider: provider(&stub),
            now_ms: NOW_MS,
            poll_ms: 1,
            checkpoint_cadence: 0,
        },
        &registry,
    )
    .expect("both families snapshot at the registry height and then catch up");

    assert_eq!(report.total_pools_written, 2);
    assert_eq!(report.to_block, 100);
    assert_eq!(stub.state().lowest_log_from_block(), Some(91));
    for exchange_id in [v2_id, v3_id] {
        assert_eq!(
            marker(&path, exchange_id),
            (
                Some(100),
                Some("continuous".to_string()),
                Some(block_hash(100))
            )
        );
    }
}

#[test]
fn mixed_v3_heights_do_not_verify_a_later_map_against_the_registry_block() {
    let canonical = stub_v3_pool();
    let mut dynamic = stub_v3_pool();
    dynamic.pool = Address::repeat_byte(8);
    dynamic.token1 = Address::repeat_byte(0xb8);
    dynamic.factory = AERO_V3_FACTORY;
    let mut state = StubState::new(CHAIN as u64, 100, vec![canonical.clone(), dynamic.clone()]);
    state.factory_deployments.push((AERO_V3_FACTORY, 95));
    state
        .ticks_after
        .push((dynamic.pool, 95, vec![(0, 900, -900), (3_000, 1_900, 600)]));
    state.logs.push(aerodrome_v3_burn_log(
        dynamic.pool,
        Address::repeat_byte(0x01),
        0,
        3_000,
        100,
        95,
    ));
    let stub = StubNode::spawn(state);
    let dir = TempDir::new().unwrap();
    let (path, canonical_id) = seeded_db(dir.path(), "uniswap_v3", "mixed-v3-heights.db");
    let (_, dynamic_id) = seeded_db(dir.path(), "aerodrome_v3", "mixed-v3-heights.db");
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute(
        "UPDATE exchanges SET factory = ?1 WHERE id = ?2",
        rusqlite::params![AERO_V3_FACTORY.to_string(), dynamic_id],
    )
    .unwrap();
    drop(conn);
    let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
    let registry = DiscoveredPoolSets::from_set(
        V3_FACTORY,
        DiscoveredPoolSet {
            target_block: 90,
            target_hash: block_hash(90).parse().unwrap(),
            pools: vec![DiscoveredPool {
                address: canonical.pool,
                created_block: 50,
            }],
        },
    );

    let report = run_pool_sync_with_registry(
        &PoolUpdaterDb::borrow_fixture(&db),
        update_spec(provider(&stub), 100),
        &registry,
    )
    .expect("a valid later dynamic map is outside the block-90 inherited check");

    assert_eq!(report.to_block, 100);
    assert_eq!(report.committed_through, Some(100));
    for exchange_id in [canonical_id, dynamic_id] {
        assert_eq!(
            marker(&path, exchange_id),
            (
                Some(100),
                Some("continuous".to_string()),
                Some(block_hash(100))
            )
        );
    }
}

#[test]
fn default_update_reports_discovered_cold_only_progress() {
    let pool = stub_v3_pool();
    let stub = StubNode::spawn(StubState::new(CHAIN as u64, 100, vec![pool.clone()]));
    let dir = TempDir::new().unwrap();
    let (path, exchange_id) = seeded_db(dir.path(), "uniswap_v3", "default-discovered.db");
    let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
    let registry = DiscoveredPoolSets::from_set(
        V3_FACTORY,
        DiscoveredPoolSet {
            target_block: 100,
            target_hash: block_hash(100).parse().unwrap(),
            pools: vec![DiscoveredPool {
                address: pool.pool,
                created_block: 50,
            }],
        },
    );
    let mut spec = update_spec(provider(&stub), 100);
    spec.stopping = StoppingPolicy::update_now();

    let report = run_pool_sync_with_registry(&PoolUpdaterDb::borrow_fixture(&db), spec, &registry)
        .expect("the default update initializes at the observed finalized checkpoint");

    assert_eq!(report.to_block, 100);
    assert_eq!(report.committed_through, Some(100));
    assert_eq!(
        marker(&path, exchange_id),
        (
            Some(100),
            Some("continuous".to_string()),
            Some(block_hash(100))
        )
    );
}

#[test]
fn settled_checkpoint_is_not_staged_beside_a_lagging_continuous_exchange() {
    let mut older = stub_v3_pool();
    older.factory = AERO_V3_FACTORY;
    let mut discovered = stub_v3_pool();
    discovered.pool = Address::repeat_byte(8);
    discovered.token1 = Address::repeat_byte(0xb8);
    let mut state = StubState::new(CHAIN as u64, 150, vec![older.clone(), discovered.clone()]);
    state.ticks_after.push((
        discovered.pool,
        75,
        vec![(0, 900, -900), (3_000, 1_900, 600)],
    ));
    state.logs.push(aerodrome_v3_burn_log(
        discovered.pool,
        Address::repeat_byte(0x01),
        0,
        3_000,
        100,
        75,
    ));
    let stub = StubNode::spawn(state);
    let dir = TempDir::new().unwrap();
    let (path, older_id) = seeded_db(dir.path(), "aerodrome_v3", "lagging-plus-checkpoint.db");
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute(
        "UPDATE exchanges SET factory = ?1 WHERE id = ?2",
        rusqlite::params![AERO_V3_FACTORY.to_string(), older_id],
    )
    .unwrap();
    drop(conn);
    let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
    run_pool_bootstrap(
        &PoolUpdaterDb::borrow_fixture(&db),
        bootstrap_spec(Some(50), 1_024, None, provider(&stub)),
    )
    .expect("the continuous exchange commits its valid map at 50");
    let (_, discovered_id) = seeded_db(dir.path(), "uniswap_v3", "lagging-plus-checkpoint.db");
    let registry = DiscoveredPoolSets::from_set(
        V3_FACTORY,
        DiscoveredPoolSet {
            target_block: 100,
            target_hash: block_hash(100).parse().unwrap(),
            pools: vec![DiscoveredPool {
                address: discovered.pool,
                created_block: 60,
            }],
        },
    );

    let report = run_pool_sync_with_registry(
        &PoolUpdaterDb::borrow_fixture(&db),
        update_spec(provider(&stub), 150),
        &registry,
    )
    .expect("the settled 100 map is not inheritance at the older marker 50");

    assert_eq!(report.committed_through, Some(150));
    for exchange_id in [older_id, discovered_id] {
        assert_eq!(
            marker(&path, exchange_id),
            (
                Some(150),
                Some("continuous".to_string()),
                Some(block_hash(150))
            )
        );
    }
}

/// A4: a V3 family CREATES its row from the pool's own identity, routes its map through
/// the tick-map read, and persists the ABSOLUTE map at the run's block - the full-map
/// read after the bootstrap equals the fetched map, and a tick the snapshot does not
/// name is gone.
#[test]
fn a4_a_v3_exchange_creates_its_row_and_persists_the_full_map() {
    let pool = stub_v3_pool();
    let stub = StubNode::spawn(StubState::new(CHAIN as u64, 100, vec![pool.clone()]));
    let dir = TempDir::new().unwrap();
    let (path, exchange_id) = seeded_db(dir.path(), "aerodrome_v3", "a4.db");

    let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
    let report = run_pool_bootstrap(
        &PoolUpdaterDb::borrow_fixture(&db),
        bootstrap_spec(Some(100), 1024, None, provider(&stub)),
    )
    .expect("the V3 bootstrap completes on a FRESH database");

    assert_eq!(report.outcome, BootstrapStop::Complete);
    assert_eq!(report.pools_committed, 1, "the identity row is created");
    assert_eq!(report.pools_remaining, 0);
    assert_eq!(report.liquidity_maps_committed, 1);
    assert_eq!(stub.state().get_logs_count(), 0);
    assert_eq!(
        marker(&path, exchange_id),
        (
            Some(100),
            Some("continuous".to_string()),
            Some(block_hash(100))
        )
    );

    let pool_id = scalar(
        &path,
        "SELECT id FROM pools WHERE exchange_id = ?1",
        [exchange_id],
    );
    assert_eq!(
        scalar(
            &path,
            "SELECT tick_spacing FROM aerodrome_v3_pools WHERE pool_id = ?1",
            [pool_id]
        ),
        10,
        "the row's tick spacing is the pool's own on-chain answer"
    );
    assert_eq!(
        scalar(
            &path,
            "SELECT fee_token0 FROM aerodrome_v3_pools WHERE pool_id = ?1",
            [pool_id]
        ),
        100,
        "the CL fee comes from the factory's getSwapFee"
    );
    assert_eq!(
        scalar(
            &path,
            "SELECT liquidity_update_block FROM aerodrome_v3_pools WHERE pool_id = ?1",
            [pool_id]
        ),
        100,
        "the map is stamped at the run's read block"
    );

    let map = PoolUpdaterDb::borrow_fixture(&db)
        .v3_liquidity_map(pool_id, 100)
        .expect("the committed map is readable");
    let mut ticks: Vec<i32> = map.keys().copied().collect();
    ticks.sort_unstable();
    assert_eq!(ticks, vec![0, 3_000], "the full map is the fetched map");
    let zero = map.get(&0).expect("the tick 0 row persists");
    assert_eq!(zero.liquidity_gross, U128::from(1_000u64));
    assert_eq!(zero.liquidity_net, -1_000);
    let upper = map.get(&3_000).expect("the tick 3000 row persists");
    assert_eq!(upper.liquidity_gross, U128::from(2_000u64));
    assert_eq!(upper.liquidity_net, 500);
}

/// A4's absolute-map half: a map a previous run committed at another block is replaced,
/// not merged - ticks the new snapshot does not name are drained.
#[test]
fn a4_a_refreshed_map_drops_the_ticks_the_snapshot_omits() {
    let pool = stub_v3_pool();
    let stub = StubNode::spawn(StubState::new(CHAIN as u64, 100, vec![pool.clone()]));
    let dir = TempDir::new().unwrap();
    let (path, exchange_id) = seeded_db(dir.path(), "aerodrome_v3", "a4b.db");
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute(
            "INSERT INTO erc20_tokens (id, chain, address) VALUES (1, ?1, ?2), (2, ?1, ?3)",
            rusqlite::params![
                CHAIN,
                pool.token0.to_checksum(None),
                pool.token1.to_checksum(None)
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO pools (id, address, chain, kind, token0_id, token1_id, exchange_id) \
             VALUES (10, ?1, ?2, 'aerodrome_v3', 1, 2, ?3)",
            rusqlite::params![pool.pool.to_checksum(None), CHAIN, exchange_id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO aerodrome_v3_pools (pool_id, tick_spacing, liquidity_update_block, \
             liquidity_update_log_index, fee_token0, fee_token1, fee_denominator) \
             VALUES (10, 10, 90, 0, 100, 100, 1000000)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO liquidity_positions (id, pool_id, tick, liquidity_net, liquidity_gross) \
             VALUES (100, 10, 999, '5', '5')",
            [],
        )
        .unwrap();
    }

    let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
    let report = run_pool_bootstrap(
        &PoolUpdaterDb::borrow_fixture(&db),
        bootstrap_spec(Some(100), 1024, None, provider(&stub)),
    )
    .expect("the V3 refresh completes");
    assert_eq!(report.outcome, BootstrapStop::Complete);
    assert_eq!(report.pools_committed, 0, "the row already existed");
    assert_eq!(
        report.liquidity_maps_committed, 1,
        "its stale map is re-read"
    );

    let map = PoolUpdaterDb::borrow_fixture(&db)
        .v3_liquidity_map(10, 100)
        .expect("the refreshed map is readable");
    let mut ticks: Vec<i32> = map.keys().copied().collect();
    ticks.sort_unstable();
    assert_eq!(ticks, vec![0, 3_000], "the stale tick 999 is drained");
    assert_eq!(
        scalar(
            &path,
            "SELECT liquidity_update_block FROM aerodrome_v3_pools WHERE pool_id = 10",
            []
        ),
        100,
        "the refresh moves the map's stamp to the run's read block"
    );
}

/// The unprocessed oracle: a bounded run never reports `Complete` over pools it did not
/// process, and writes no marker.
#[test]
fn a_bounded_run_is_never_complete_over_unread_pools() {
    let stub = StubNode::spawn(StubState::new(
        CHAIN as u64,
        100,
        (1..=5).map(|index| stub_pool(index, V2_FACTORY)).collect(),
    ));
    let dir = TempDir::new().unwrap();
    let (path, exchange_id) = seeded_db(dir.path(), "aerodrome_v2", "bounded.db");
    let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();

    let report = run_pool_bootstrap(
        &PoolUpdaterDb::borrow_fixture(&db),
        bootstrap_spec(Some(100), 2, Some(1), provider(&stub)),
    )
    .expect("the bounded run stops cleanly");

    assert_eq!(report.outcome, BootstrapStop::BatchLimit);
    assert_ne!(report.outcome, BootstrapStop::Complete);
    assert_eq!(report.pools_remaining, 3);
    assert_eq!(report.committed_through, None);
    assert_eq!(report.block, Some(100), "one read block for every batch");
    assert_eq!(marker(&path, exchange_id), base_claim());
}

/// boot-r1-07: a pin above the observed journal-free ceiling is refused, and nothing is
/// written.
#[test]
fn a_pin_above_the_finalized_ceiling_is_refused() {
    let stub = StubNode::spawn(StubState::new(
        CHAIN as u64,
        100,
        vec![stub_pool(1, V2_FACTORY)],
    ));
    let dir = TempDir::new().unwrap();
    let (path, exchange_id) = seeded_db(dir.path(), "aerodrome_v2", "pin.db");
    let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();

    let error = run_pool_bootstrap(
        &PoolUpdaterDb::borrow_fixture(&db),
        bootstrap_spec(Some(140), 1024, None, provider(&stub)),
    )
    .expect_err("a snapshot may not pin above finality");
    assert!(
        matches!(
            error,
            BootstrapError::PinAboveCeiling {
                pinned: 140,
                ceiling: 100
            }
        ),
        "the refusal names the pin and the ceiling: {error}"
    );
    assert_eq!(
        live_registry_rows(&path),
        0,
        "a refused run still terminates its registry record"
    );
    assert_eq!(marker(&path, exchange_id), base_claim());
    assert_eq!(
        scalar(
            &path,
            "SELECT COUNT(*) FROM pools WHERE exchange_id = ?1",
            [exchange_id]
        ),
        0
    );
}

/// boot-r1-11: the typed `Unadvanced` oracle - a head that does not clear the stored
/// marker refuses, and leaves the exchange row and rows byte-identical.
#[test]
fn an_advanced_marker_refuses_a_snapshot_below_it() {
    let stub = StubNode::spawn(StubState::new(
        CHAIN as u64,
        100,
        vec![stub_pool(1, V2_FACTORY)],
    ));
    let dir = TempDir::new().unwrap();
    let (path, exchange_id) = seeded_db(dir.path(), "aerodrome_v2", "unadvanced.db");
    let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();

    let first = run_pool_bootstrap(
        &PoolUpdaterDb::borrow_fixture(&db),
        bootstrap_spec(Some(100), 1024, None, provider(&stub)),
    )
    .expect("the first bootstrap completes");
    assert_eq!(first.outcome, BootstrapStop::Complete);
    let committed = marker(&path, exchange_id);

    // A second run at the SAME observed ceiling cannot read a block that its own marker
    // already claims.
    let error = run_pool_bootstrap(
        &PoolUpdaterDb::borrow_fixture(&db),
        bootstrap_spec(None, 1024, None, provider(&stub)),
    )
    .expect_err("the head does not advance past the marker");
    assert!(
        matches!(
            error,
            BootstrapError::Unadvanced {
                observed: 100,
                marker: 100
            }
        ),
        "the refusal names the block and the marker: {error}"
    );
    assert_eq!(live_registry_rows(&path), 0);
    assert_eq!(
        scalar(
            &path,
            "SELECT COUNT(*) FROM updater_run_registry WHERE disposition = 'intervention_required'",
            []
        ),
        0,
        "a pre-acquisition refusal creates no clear-updater intervention"
    );
    assert_eq!(
        marker(&path, exchange_id),
        committed,
        "the refused run moves nothing"
    );
    assert_eq!(
        scalar(
            &path,
            "SELECT COUNT(*) FROM pools WHERE exchange_id = ?1",
            [exchange_id]
        ),
        1
    );
}

#[test]
fn a_completed_exchange_does_not_block_a_new_cold_boot_at_the_same_ceiling() {
    let stub = StubNode::spawn(StubState::new(CHAIN as u64, 100, Vec::new()));
    let dir = TempDir::new().unwrap();
    let (path, completed_id) = seeded_db(dir.path(), "aerodrome_v2", "mixed-scopes.db");
    let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
    run_pool_bootstrap(
        &PoolUpdaterDb::borrow_fixture(&db),
        bootstrap_spec(None, 1024, None, provider(&stub)),
    )
    .expect("the first empty exchange completes");
    let completed_marker = marker(&path, completed_id);

    let cold = db
        .upsert_exchange(CHAIN, "uniswap_v2", V2_FACTORY, None)
        .expect("the newly activated exchange registers");
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute(
            "UPDATE exchanges SET active = 1, cursor_origin = 'cold_boot' WHERE id = ?1",
            [cold.id],
        )
        .unwrap();

    let mixed = run_pool_bootstrap(
        &PoolUpdaterDb::borrow_fixture(&db),
        bootstrap_spec(None, 1024, None, provider(&stub)),
    )
    .expect("a completed marker must not veto a new cold boot");
    assert_eq!(mixed.outcome, BootstrapStop::Complete);
    assert_eq!(mixed.batches_committed, 1);
    assert_eq!(mixed.exchanges.len(), 1);
    assert_eq!(mixed.exchanges[0].name, "uniswap_v2");
    assert_eq!(mixed.exchanges[0].marker, Some(100));
    assert_eq!(marker(&path, completed_id), completed_marker);
    assert_eq!(
        marker(&path, cold.id),
        (
            Some(100),
            Some("continuous".to_string()),
            Some(block_hash(100))
        )
    );
    assert_eq!(live_registry_rows(&path), 0);
}

/// boot-r1-05 / S-01: enumeration progress reaches the sink at every 1024-entry leg, and the
/// LAST leg reports read == total on a complete run.
#[test]
fn enumeration_progress_reaches_the_sink() {
    const POOLS: u8 = 0;
    let pools: Vec<StubPool> = (1..=1_100_u32)
        .map(|index| {
            let mut pool = stub_pool(1, V2_FACTORY);
            pool.pool = indexed_address(index);
            pool
        })
        .collect();
    assert_eq!(pools.len(), 1_100, "two legs and a partial third");
    let stub = StubNode::spawn(StubState::new(CHAIN as u64, 100, pools));
    let dir = TempDir::new().unwrap();
    let (path, exchange_id) = seeded_db(dir.path(), "aerodrome_v2", "legs.db");
    let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();

    let sink = Arc::new(LegSink::default());
    let report = run_pool_bootstrap(
        &PoolUpdaterDb::borrow_fixture(&db),
        PoolBootstrapSpec {
            chain_id: CHAIN,
            block: Some(100),
            batch_size: 1_024,
            max_batches: None,
            cancel: Arc::new(AtomicBool::new(false)),
            progress: Arc::clone(&sink) as Arc<dyn BootstrapSink>,
            provider: provider(&stub),
            now_ms: NOW_MS,
        },
    )
    .expect("the large enumeration completes");
    assert_eq!(report.outcome, BootstrapStop::Complete);
    assert_eq!(report.pools_committed, 1_100);
    let legs = sink.seen.lock().expect("the leg log locks").clone();
    assert_eq!(
        legs,
        vec![(1_024, 1_100), (1_100, 1_100)],
        "one event per leg boundary, the last naming read == total (a partial leg still names the whole count)"
    );
    let _ = (POOLS, exchange_id);
}

/// boot-r1-05 / S-01: a cancel observed INSIDE the enumeration stops the run before any
/// batch commits - no rows, no marker, and the report names the boundary it reached.
#[test]
fn a_cancel_inside_the_enumeration_commits_nothing() {
    let pools: Vec<StubPool> = (1..=1_100_u32)
        .map(|index| {
            let mut pool = stub_pool(1, V2_FACTORY);
            pool.pool = indexed_address(index);
            pool
        })
        .collect();
    let stub = StubNode::spawn(StubState::new(CHAIN as u64, 100, pools));
    let dir = TempDir::new().unwrap();
    let (path, exchange_id) = seeded_db(dir.path(), "aerodrome_v2", "cancel-mid.db");
    let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();

    let cancel = Arc::new(AtomicBool::new(false));
    let sink = Arc::new(CancellingSink {
        cancel: Arc::clone(&cancel),
        seen: std::sync::Mutex::new(Vec::new()),
        batches: std::sync::atomic::AtomicUsize::new(0),
    });
    let report = run_pool_bootstrap(
        &PoolUpdaterDb::borrow_fixture(&db),
        PoolBootstrapSpec {
            chain_id: CHAIN,
            block: Some(100),
            batch_size: 1_024,
            max_batches: None,
            cancel,
            progress: Arc::clone(&sink) as Arc<dyn BootstrapSink>,
            provider: provider(&stub),
            now_ms: NOW_MS,
        },
    )
    .expect("a cancelled enumeration is an outcome, not an error");

    assert_eq!(report.outcome, BootstrapStop::Cancelled);
    assert_eq!(report.batches_committed, 0, "no batch may commit");
    assert_eq!(report.pools_committed, 0);
    assert_eq!(
        report.pools_remaining, 1_100,
        "an interrupted enumeration owes the factory's whole count, never the prefix it read"
    );
    assert_eq!(
        report.exchanges[0].enumerated, 1_100,
        "the report names the factory's count, not the partial read set"
    );
    assert_eq!(report.exchanges[0].remaining, 1_100);
    let boundary = report.exchanges[0]
        .interrupted_at
        .expect("the cancelled enumeration names its boundary");
    assert_eq!((boundary.read, boundary.total), (1_024, 1_100));
    assert_eq!(report.committed_through, None);
    assert_eq!(
        sink.seen.lock().expect("the leg log locks").as_slice(),
        &[(1_024, 1_100)],
        "the cancel was observed at the first leg boundary"
    );
    assert_eq!(
        sink.batches.load(std::sync::atomic::Ordering::Acquire),
        0,
        "no committed-batch event"
    );
    assert_eq!(
        marker(&path, exchange_id),
        base_claim(),
        "a cancelled enumeration states no marker"
    );
    assert_eq!(
        scalar(
            &path,
            "SELECT COUNT(*) FROM pools WHERE exchange_id = ?1",
            [exchange_id]
        ),
        0,
        "nothing was written"
    );
}

/// S-01: a cancel raised BEFORE the run reads no pool at all (only the observation the
/// read block itself needs).
#[test]
fn a_preset_cancel_reads_nothing() {
    let stub = StubNode::spawn(StubState::new(
        CHAIN as u64,
        100,
        (1..=3).map(|index| stub_pool(index, V2_FACTORY)).collect(),
    ));
    let dir = TempDir::new().unwrap();
    let (path, exchange_id) = seeded_db(dir.path(), "aerodrome_v2", "cancel-pre.db");
    let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();

    let report = run_pool_bootstrap(
        &PoolUpdaterDb::borrow_fixture(&db),
        PoolBootstrapSpec {
            chain_id: CHAIN,
            block: Some(100),
            batch_size: 1_024,
            max_batches: None,
            cancel: Arc::new(AtomicBool::new(true)),
            progress: Arc::new(NoBootstrapProgress) as Arc<dyn BootstrapSink>,
            provider: provider(&stub),
            now_ms: NOW_MS,
        },
    )
    .expect("a preset cancel is an outcome");

    assert_eq!(report.outcome, BootstrapStop::Cancelled);
    assert_eq!(
        report.block,
        Some(100),
        "the run still reports its read block"
    );
    assert_eq!(stub.state().eth_calls, 0, "no enumeration, no state read");
    assert_eq!(stub.state().get_logs_count(), 0);
    assert_eq!(marker(&path, exchange_id), base_claim());
}

/// boot-r1-04's other half: a READ failure after acquisition still ends the run through the
/// terminal epilogue - the registry record is terminal and no marker was written.
#[test]
fn a_read_failure_terminates_the_registry_record() {
    // The pool answers a factory other than the one that enumerated it, so the run's own
    // shape check fails after acquisition.
    let mut pool = stub_pool(1, V2_FACTORY);
    pool.factory = Address::repeat_byte(0x99);
    let stub = StubNode::spawn(StubState::new(CHAIN as u64, 100, vec![pool]));
    let dir = TempDir::new().unwrap();
    let (path, exchange_id) = seeded_db(dir.path(), "aerodrome_v2", "read-fail.db");
    let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();

    let error = run_pool_bootstrap(
        &PoolUpdaterDb::borrow_fixture(&db),
        bootstrap_spec(Some(100), 1024, None, provider(&stub)),
    )
    .expect_err("a pool naming a foreign factory is refused");
    assert!(
        matches!(error, BootstrapError::ShapeMismatch { .. }),
        "the read refusal is typed: {error}"
    );
    assert_eq!(
        live_registry_rows(&path),
        0,
        "the failure path runs the terminal epilogue: no active record survives"
    );
    assert_eq!(marker(&path, exchange_id), base_claim());
    assert_eq!(
        scalar(
            &path,
            "SELECT COUNT(*) FROM pools WHERE exchange_id = ?1",
            [exchange_id]
        ),
        0,
        "the refused batch wrote nothing"
    );
}

/// boot-r1-06 / R2-Q-01: a partial bootstrap leaves STAGED pool rows - committed at
/// its read block with no completeness marker - and ordinary sync resumes from the
/// cold-boot claim, re-reads the same history, and would INSERT a row the database
/// already holds. It refuses with the typed error that names the remedy, before the base
/// upsert can hit `SQLITE_CONSTRAINT`, and the remedy it names works: completing the
/// bootstrap claims the rows, and the same sync then advances without re-inserting one.
#[test]
fn boot_r1_06_ordinary_sync_resumes_bootstrap_staged_rows() {
    let pools: Vec<StubPool> = (1..=4).map(|index| stub_pool(index, V2_FACTORY)).collect();
    let mut state = StubState::new(CHAIN as u64, 150, pools.clone());
    // The factory's own creation events, older than the bootstrap's read block: the
    // history an ordinary sync re-reads when it resumes from block 1.
    for pool in &pools {
        state.logs.push(aerodrome_v2_pool_created_log(
            V2_FACTORY,
            pool.pool,
            pool.token0,
            pool.token1,
            pool.solidly.is_some_and(|(stable, _)| stable),
            50,
        ));
    }
    let stub = StubNode::spawn(state);
    let dir = TempDir::new().unwrap();
    let (path, exchange_id) = seeded_db(dir.path(), "aerodrome_v2", "staged_refusal.db");
    let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();

    let staged = run_pool_bootstrap(
        &PoolUpdaterDb::borrow_fixture(&db),
        bootstrap_spec(Some(100), 2, Some(1), provider(&stub)),
    )
    .expect("the capped run commits its first staged batch");
    assert_eq!(staged.outcome, BootstrapStop::BatchLimit);
    assert_eq!(staged.batches_committed, 1);
    assert_eq!(
        marker(&path, exchange_id),
        base_claim(),
        "a staged batch states no marker, so the cold-boot claim survives"
    );
    let staged_rows = scalar(
        &path,
        "SELECT COUNT(*) FROM pools WHERE exchange_id = ?1",
        [exchange_id],
    );
    assert_eq!(
        staged_rows, 2,
        "two pools are staged, unclaimed by any marker"
    );

    let initialized = run_pool_sync(
        &PoolUpdaterDb::borrow_fixture(&db),
        PoolSyncSpec {
            chain_id: CHAIN,
            stopping: StoppingPolicy::update_at(150),
            chunk_size: 500,
            max_block_range: 1_000,
            max_chunks: None,
            verify_all_interval: None,
            verify_all_at_completion: false,
            cancel: Arc::new(AtomicBool::new(false)),
            progress: Arc::new(NoProgress) as Arc<dyn ProgressSink>,
            provider: provider(&stub),
            now_ms: NOW_MS,
            poll_ms: 1,
            checkpoint_cadence: 0,
        },
    )
    .expect("update completes the staged V2 initialization and advances to the target");
    assert_eq!(initialized.total_pools_written, 2);
    assert_eq!(initialized.to_block, 150);
    assert_eq!(initialized.committed_through, Some(150));
    assert_eq!(
        marker(&path, exchange_id),
        (
            Some(150),
            Some("continuous".to_string()),
            Some(block_hash(150))
        )
    );

    // ...and the same sync now advances from H+1 without re-inserting anything.
    let sync = run_pool_sync(
        &PoolUpdaterDb::borrow_fixture(&db),
        PoolSyncSpec {
            chain_id: CHAIN,
            stopping: StoppingPolicy::update_at(150),
            chunk_size: 500,
            max_block_range: 1_000,
            max_chunks: None,
            verify_all_interval: None,
            verify_all_at_completion: false,
            cancel: Arc::new(AtomicBool::new(false)),
            progress: Arc::new(NoProgress) as Arc<dyn ProgressSink>,
            provider: provider(&stub),
            now_ms: NOW_MS,
            poll_ms: 1,
            checkpoint_cadence: 0,
        },
    )
    .expect("a completed bootstrap admits the ordinary sync");
    assert_eq!(sync.committed_through, None);
    assert_eq!(
        scalar(
            &path,
            "SELECT COUNT(*) FROM pools WHERE exchange_id = ?1",
            [exchange_id]
        ),
        4,
        "the sync wrote no fifth row and duplicated none"
    );
    assert_eq!(
        scalar(
            &path,
            "SELECT COUNT(DISTINCT address) FROM pools WHERE exchange_id = ?1",
            [exchange_id]
        ),
        4
    );
}

/// boot-r1-06 / R2-Q-01: the gate is not only a cold-boot gate. A bootstrap re-run at a
/// later block stages rows BESIDE an earlier marker, and ordinary sync resuming from that
/// marker reads the same creations - so the same refusal names that marker instead of
/// letting the constraint decide.
#[test]
fn boot_r1_06_an_earlier_marker_does_not_hide_staged_rows() {
    let stub = StubNode::spawn(StubState::new(
        CHAIN as u64,
        150,
        (1..=4).map(|index| stub_pool(index, V2_FACTORY)).collect(),
    ));
    let dir = TempDir::new().unwrap();
    let (path, exchange_id) = seeded_db(dir.path(), "aerodrome_v2", "earlier_marker.db");
    let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();

    let complete = run_pool_bootstrap(
        &PoolUpdaterDb::borrow_fixture(&db),
        bootstrap_spec(Some(100), 1024, None, provider(&stub)),
    )
    .expect("the first bootstrap completes at its pin");
    assert_eq!(complete.committed_through, Some(100));

    // Two pools the completed run never saw, and the creation events that name them.
    {
        let mut held = stub.state();
        for index in 5..=8 {
            let pool = stub_pool(index, V2_FACTORY);
            held.logs.push(aerodrome_v2_pool_created_log(
                V2_FACTORY,
                pool.pool,
                pool.token0,
                pool.token1,
                pool.solidly.is_some_and(|(stable, _)| stable),
                120,
            ));
            held.pools.push(pool);
        }
    }
    let staged = run_pool_bootstrap(
        &PoolUpdaterDb::borrow_fixture(&db),
        bootstrap_spec(Some(150), 2, Some(1), provider(&stub)),
    )
    .expect("the capped rerun stages the new pools");
    assert_eq!(staged.outcome, BootstrapStop::BatchLimit);
    assert_eq!(staged.pools_committed, 2);
    assert_eq!(
        marker(&path, exchange_id),
        (
            Some(100),
            Some("continuous".to_string()),
            Some(block_hash(100))
        ),
        "the staged rerun leaves the earlier marker exactly as it was"
    );

    let refused = run_pool_sync(
        &PoolUpdaterDb::borrow_fixture(&db),
        PoolSyncSpec {
            chain_id: CHAIN,
            stopping: StoppingPolicy::update_at(150),
            chunk_size: 500,
            max_block_range: 1_000,
            max_chunks: None,
            verify_all_interval: None,
            verify_all_at_completion: false,
            cancel: Arc::new(AtomicBool::new(false)),
            progress: Arc::new(NoProgress) as Arc<dyn ProgressSink>,
            provider: provider(&stub),
            now_ms: NOW_MS,
            poll_ms: 1,
            checkpoint_cadence: 0,
        },
    )
    .expect_err("ordinary sync refuses staged rows beside an earlier marker");
    assert!(
        matches!(
            &refused,
            PoolSyncError::Sync(SyncError::Refused {
                refusal: ChunkRefusal::BootstrapStaged {
                    claim: StagedClaim::Marker(100),
                    ..
                },
                ..
            })
        ),
        "the refusal names the marker the exchange still states, got {refused:?}"
    );
    let rendered = refused.to_string();
    assert!(
        rendered.contains("marker at block 100"),
        "the refusal renders that marker for the operator, got: {rendered}"
    );
    assert!(
        rendered.contains("resume initialization") && rendered.contains("reset the exchange"),
        "the refusal names both remedies, got: {rendered}"
    );
    assert_eq!(
        marker(&path, exchange_id),
        (
            Some(100),
            Some("continuous".to_string()),
            Some(block_hash(100))
        )
    );
    assert_eq!(
        scalar(
            &path,
            "SELECT COUNT(*) FROM pools WHERE exchange_id = ?1",
            [exchange_id]
        ),
        6
    );
}
/// boot-r1-06 / R2-Q-01: the DISCARD half of the downgrade gate. A partial bootstrap is
/// revertible through the documented door - `degenbot pool reset` - which purges the
/// staged rows, leaves the cold-boot claim the run never advanced, and admits a fresh
/// bootstrap over the whole enumeration. No hand-written `DELETE` is needed: the refusal
/// above is what sends an operator to the door in the first place.
#[test]
fn a_partial_bootstrap_is_reverted_by_the_reset_door() {
    let stub = StubNode::spawn(StubState::new(
        CHAIN as u64,
        100,
        (1..=4).map(|index| stub_pool(index, V2_FACTORY)).collect(),
    ));
    let dir = TempDir::new().unwrap();
    let (path, exchange_id) = seeded_db(dir.path(), "aerodrome_v2", "revert.db");
    let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();

    let first = run_pool_bootstrap(
        &PoolUpdaterDb::borrow_fixture(&db),
        bootstrap_spec(Some(100), 2, Some(1), provider(&stub)),
    )
    .expect("the interrupted run commits its first batch");
    assert_eq!(first.outcome, BootstrapStop::BatchLimit);
    assert_eq!(
        marker(&path, exchange_id),
        base_claim(),
        "a partial bootstrap states no marker, so the base claim survives"
    );
    assert_eq!(
        scalar(
            &path,
            "SELECT COUNT(*) FROM pools WHERE exchange_id = ?1",
            [exchange_id]
        ),
        2
    );

    let writer = PoolLifecycleWriter::open(&path).expect("the lifecycle capability opens");
    writer
        .reset_exchange(exchange_id, "degenbot pool reset", NOW_MS)
        .expect("the reset door purges the staged rows");

    assert_eq!(marker(&path, exchange_id), base_claim());
    assert_eq!(
        scalar(
            &path,
            "SELECT COUNT(*) FROM pools WHERE exchange_id = ?1",
            [exchange_id]
        ),
        0,
        "the reset door purges the exchange's pools, staged or claimed"
    );

    // And the bootstrap runs again from that base, over the whole enumeration.
    drop(writer);
    let again = run_pool_bootstrap(
        &PoolUpdaterDb::borrow_fixture(&db),
        bootstrap_spec(None, 1024, None, provider(&stub)),
    )
    .expect("the fresh run completes");
    assert_eq!(again.outcome, BootstrapStop::Complete);
    assert_eq!(again.pools_committed, 4);
    assert_eq!(again.pools_remaining, 0);
    assert_eq!(
        scalar(
            &path,
            "SELECT COUNT(*) FROM pools WHERE exchange_id = ?1",
            [exchange_id]
        ),
        4
    );
}

/// boot-gate-01 / boot-r1-03: the stub decodes STRICTLY and serves the canonical
/// Multicall3 envelope, so it is ready for the encoder fix - and a body whose field order
/// disagrees with its own selector is refused instead of tolerated.
#[test]
fn the_stub_serves_the_canonical_envelope_strictly() {
    let stub = StubNode::spawn(StubState::new(
        CHAIN as u64,
        100,
        vec![stub_pool(1, V2_FACTORY)],
    ));
    let pool = Address::repeat_byte(1);
    let calls: Vec<(Address, Vec<u8>)> =
        vec![(pool, selector("token0()")), (pool, selector("token1()"))];

    let before = stub.state().requests;
    let answer = stub
        .raw_call(MULTICALL3, &canonical_aggregate3(&calls))
        .expect("the canonical envelope is answered");
    let after = stub.state().requests;
    assert_eq!(
        after - before,
        1,
        "one canonical aggregate3 is ONE round trip, never a per-sub-call fallback"
    );
    assert!(
        !answer.is_empty(),
        "the canonical envelope returned a (bool,bytes)[] payload"
    );

    // The same body under the canonical selector but the legacy field order: the stub keys
    // the decode off the selector, so the target it reads is the legacy envelope's
    // allow-failure word (a garbage address), NOT the pool. Every sub-call therefore fails
    // — a mismatch can never be tolerated into a successful read.
    let answer = stub
        .raw_call(MULTICALL3, &mismatched_aggregate3(&calls))
        .expect("the batch envelope itself is answered");
    let results: alloy::dyn_abi::DynSolType = "(bool,bytes)[]"
        .parse()
        .expect("the batch return type parses");
    let alloy::dyn_abi::DynSolValue::Array(rows) = results
        .abi_decode(&answer)
        .expect("the batch return decodes as (bool,bytes)[]")
    else {
        panic!("the batch return is an array");
    };
    assert!(
        rows.iter().all(|row| match row {
            alloy::dyn_abi::DynSolValue::Tuple(fields) =>
                matches!(fields[0], alloy::dyn_abi::DynSolValue::Bool(false)),
            _ => false,
        }),
        "a selector/body mismatch reads garbage targets and must fail every sub-call"
    );
}

// ── boot-2612 round 3 (R3-C-01 / R3-Q-01 / R3-C-02) ─────────────────────────

/// The `(fee_token0, fee_token1, fee_denominator)` columns of one pool's subclass row.
fn v2_fee_columns(path: &Path, exchange_id: i64, pool: Address) -> (i64, i64, i64) {
    read_only(path)
        .query_row(
            "SELECT a.fee_token0, a.fee_token1, a.fee_denominator \
             FROM aerodrome_v2_pools a JOIN pools p ON p.id = a.pool_id \
             WHERE p.exchange_id = ?1 AND p.address = ?2",
            rusqlite::params![exchange_id, pool.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("the V2 subclass row reads")
}

/// The `(fee_token0, fee_token1, fee_denominator)` columns of one pool's subclass row.
fn v3_fee_columns(path: &Path, exchange_id: i64, pool: Address) -> (i64, i64, i64) {
    read_only(path)
        .query_row(
            "SELECT a.fee_token0, a.fee_token1, a.fee_denominator \
             FROM aerodrome_v3_pools a JOIN pools p ON p.id = a.pool_id \
             WHERE p.exchange_id = ?1 AND p.address = ?2",
            rusqlite::params![exchange_id, pool.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("the V3 subclass row reads")
}

/// One pool's stored `(token0_id, token1_id)` pair.
fn pool_token_ids(path: &Path, exchange_id: i64, pool: Address) -> (i64, i64) {
    read_only(path)
        .query_row(
            "SELECT token0_id, token1_id FROM pools WHERE exchange_id = ?1 AND address = ?2",
            rusqlite::params![exchange_id, pool.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("the pool row reads")
}

/// One pool's `pools.id`.
fn pool_row_id(path: &Path, exchange_id: i64, pool: Address) -> i64 {
    scalar(
        path,
        "SELECT id FROM pools WHERE exchange_id = ?1 AND address = ?2",
        rusqlite::params![exchange_id, pool.to_string()],
    )
}

/// R3-C-01 (V2 half): a rerun refreshes an EXISTING Aerodrome V2 pool's fee columns
/// from the chain, exactly once, inside the final anchored commit - never through a
/// creation upsert, and never while the run is interrupted. The row keeps its token
/// ids and its seeded `fee_denominator`; the columns the rerun writes are the fee
/// refresh, not a re-creation.
#[test]
fn r3_c_01_aerodrome_v2_dynamic_fee_refreshes_at_the_final_commit() {
    let pools = vec![stub_pool(1, V2_FACTORY), stub_pool(2, V2_FACTORY)];
    let stub = StubNode::spawn(StubState::new(CHAIN as u64, 150, pools));
    let dir = TempDir::new().unwrap();
    let (path, exchange_id) = seeded_db(dir.path(), "aerodrome_v2", "r3v2.db");
    let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();

    let first = run_pool_bootstrap(
        &PoolUpdaterDb::borrow_fixture(&db),
        bootstrap_spec(Some(50), 1024, None, provider(&stub)),
    )
    .expect("the seeding run completes");
    assert_eq!(first.outcome, BootstrapStop::Complete);
    let pool1 = Address::repeat_byte(1);
    let pool2 = Address::repeat_byte(2);
    let before1 = v2_fee_columns(&path, exchange_id, pool1);
    let before2 = v2_fee_columns(&path, exchange_id, pool2);
    assert_eq!(
        before1,
        (30, 30, before1.2),
        "the creation writes the stub fee"
    );
    let tokens1 = pool_token_ids(&path, exchange_id, pool1);
    let tokens2 = pool_token_ids(&path, exchange_id, pool2);

    // The pools' fees moved on-chain (stable flags unchanged); the rerun at a later
    // block must pick the new value up exactly once, at its final anchored commit.
    {
        let mut held = stub.state();
        held.pools[0].solidly = Some((false, 300));
        held.pools[1].solidly = Some((true, 300));
    }
    let rerun = run_pool_bootstrap(
        &PoolUpdaterDb::borrow_fixture(&db),
        bootstrap_spec(Some(100), 1024, None, provider(&stub)),
    )
    .expect("the refreshing rerun completes");
    assert_eq!(rerun.outcome, BootstrapStop::Complete);
    assert_eq!(
        rerun.pools_committed, 0,
        "no row is re-created by a fee refresh"
    );
    assert_eq!(
        rerun.batches_committed, 1,
        "the refresh lands in the one anchored commit"
    );
    assert_eq!(
        v2_fee_columns(&path, exchange_id, pool1),
        (300, 300, before1.2),
        "pool 1's fee columns carry the refreshed fee; the denominator is untouched"
    );
    assert_eq!(
        v2_fee_columns(&path, exchange_id, pool2),
        (300, 300, before2.2),
        "pool 2's fee columns carry the refreshed fee; the denominator is untouched"
    );
    assert_eq!(
        pool_token_ids(&path, exchange_id, pool1),
        tokens1,
        "the refresh never rewrites the pool's token identity"
    );
    assert_eq!(
        pool_token_ids(&path, exchange_id, pool2),
        tokens2,
        "the refresh never rewrites the pool's token identity"
    );
    assert_eq!(
        marker(&path, exchange_id),
        (
            Some(100),
            Some("continuous".to_string()),
            Some(block_hash(100))
        )
    );
}

/// R3-C-01 (V2 interrupted half): a capped rerun stages its CREATIONS but must not
/// bind the fresh fee to the rows it already holds - the fee refresh waits for the
/// anchored commit that claims the run.
#[test]
fn r3_c_01_an_interrupted_v2_rerun_never_binds_the_fresh_fee() {
    let pools = vec![stub_pool(1, V2_FACTORY), stub_pool(2, V2_FACTORY)];
    let stub = StubNode::spawn(StubState::new(CHAIN as u64, 150, pools));
    let dir = TempDir::new().unwrap();
    let (path, exchange_id) = seeded_db(dir.path(), "aerodrome_v2", "r3v2cap.db");
    let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();

    run_pool_bootstrap(
        &PoolUpdaterDb::borrow_fixture(&db),
        bootstrap_spec(Some(50), 1024, None, provider(&stub)),
    )
    .expect("the seeding run completes");
    let pool1 = Address::repeat_byte(1);
    let pool2 = Address::repeat_byte(2);
    let pool3 = Address::repeat_byte(3);
    let pool4 = Address::repeat_byte(4);
    let seeded = v2_fee_columns(&path, exchange_id, pool1);

    // Fees moved and two pools appeared; the capped rerun stages the first new pool
    // and stops - the held rows' fees must still read the seeded value.
    {
        let mut held = stub.state();
        held.pools[0].solidly = Some((false, 300));
        held.pools[1].solidly = Some((true, 300));
        held.pools.push(stub_pool(3, V2_FACTORY));
        held.pools.push(stub_pool(4, V2_FACTORY));
    }
    let capped = run_pool_bootstrap(
        &PoolUpdaterDb::borrow_fixture(&db),
        bootstrap_spec(Some(100), 1, Some(1), provider(&stub)),
    )
    .expect("the capped rerun stops at its batch limit");
    assert_eq!(capped.outcome, BootstrapStop::BatchLimit);
    assert_eq!(
        v2_fee_columns(&path, exchange_id, pool1),
        seeded,
        "an interrupted rerun never binds the fresh fee to a capped row"
    );
    assert_eq!(
        v2_fee_columns(&path, exchange_id, pool2),
        seeded,
        "an interrupted rerun never binds the fresh fee to a capped row"
    );
    assert_eq!(
        marker(&path, exchange_id),
        (
            Some(50),
            Some("continuous".to_string()),
            Some(block_hash(50))
        ),
        "the interrupted run leaves the earlier marker exactly as it was"
    );
    assert_eq!(
        scalar(
            &path,
            "SELECT COUNT(*) FROM pools WHERE exchange_id = ?1 AND address = ?2",
            rusqlite::params![exchange_id, pool3.to_string()]
        ),
        1,
        "the capped run's first batch staged its creation"
    );
    assert_eq!(
        scalar(
            &path,
            "SELECT COUNT(*) FROM pools WHERE exchange_id = ?1 AND address = ?2",
            rusqlite::params![exchange_id, pool4.to_string()]
        ),
        0,
        "the second new pool is not staged yet"
    );

    // The completing rerun binds the refreshed fees exactly once, in its anchored commit.
    let done = run_pool_bootstrap(
        &PoolUpdaterDb::borrow_fixture(&db),
        bootstrap_spec(Some(100), 1024, None, provider(&stub)),
    )
    .expect("the completing rerun finishes");
    assert_eq!(done.outcome, BootstrapStop::Complete);
    assert_eq!(
        v2_fee_columns(&path, exchange_id, pool1),
        (300, 300, seeded.2)
    );
    assert_eq!(
        v2_fee_columns(&path, exchange_id, pool2),
        (300, 300, seeded.2)
    );
    assert_eq!(
        scalar(
            &path,
            "SELECT COUNT(*) FROM pools WHERE exchange_id = ?1",
            [exchange_id]
        ),
        4
    );
}

/// R3-C-01 (V3 half): a rerun refreshes an EXISTING Aerodrome V3 pool's fee columns
/// AND rebuilds its map from the SAME refreshed read, in the final anchored commit.
/// The map's delete-and-rebuild rides the construction path; the seeded
/// `fee_denominator` and the pool's token identity never move.
#[test]
fn r3_c_01_aerodrome_v3_dynamic_fee_and_map_refresh_at_the_final_commit() {
    let stub = StubNode::spawn(StubState::new(CHAIN as u64, 150, vec![stub_v3_pool()]));
    let dir = TempDir::new().unwrap();
    let (path, exchange_id) = seeded_db(dir.path(), "aerodrome_v3", "r3v3.db");
    let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
    let pool = Address::repeat_byte(7);

    let first = run_pool_bootstrap(
        &PoolUpdaterDb::borrow_fixture(&db),
        bootstrap_spec(Some(50), 1024, None, provider(&stub)),
    )
    .expect("the seeding run completes");
    assert_eq!(first.outcome, BootstrapStop::Complete);
    let seeded = v3_fee_columns(&path, exchange_id, pool);
    assert_eq!(seeded, (100, 100, 1_000_000));
    let tokens = pool_token_ids(&path, exchange_id, pool);
    let pool_id = pool_row_id(&path, exchange_id, pool);
    assert_eq!(
        scalar(
            &path,
            "SELECT liquidity_update_block FROM aerodrome_v3_pools WHERE pool_id = ?1",
            [pool_id]
        ),
        50
    );

    // Fee and ticks moved on-chain; the rerun must land both, bound to one read.
    {
        let mut held = stub.state();
        held.pools[0].v3_fee = Some(300);
        held.pools[0].ticks = vec![(0, 900, 1_234), (3_000, 7, -1_234)];
    }
    let rerun = run_pool_bootstrap(
        &PoolUpdaterDb::borrow_fixture(&db),
        bootstrap_spec(Some(100), 1024, None, provider(&stub)),
    )
    .expect("the refreshing rerun completes");
    assert_eq!(rerun.outcome, BootstrapStop::Complete);
    assert_eq!(
        rerun.pools_committed, 0,
        "no row is re-created by a refresh"
    );
    assert_eq!(
        rerun.liquidity_maps_committed, 1,
        "the refreshed map is rebuilt by the rerun"
    );
    assert_eq!(
        v3_fee_columns(&path, exchange_id, pool),
        (300, 300, 1_000_000),
        "the fee columns carry the refreshed fee; the denominator is untouched"
    );
    assert_eq!(
        pool_token_ids(&path, exchange_id, pool),
        tokens,
        "the refresh never rewrites the pool's token identity"
    );
    assert_eq!(
        scalar(
            &path,
            "SELECT liquidity_update_block FROM aerodrome_v3_pools WHERE pool_id = ?1",
            [pool_id]
        ),
        100,
        "the rebuilt map is stamped at the rerun's block"
    );
    let map = PoolUpdaterDb::borrow_fixture(&db)
        .v3_liquidity_map(pool_id, 100)
        .expect("the refreshed map reads back");
    let zero = map.get(&0).expect("the refreshed tick 0 row persists");
    assert_eq!(zero.liquidity_gross, U128::from(900u64));
    let upper = map
        .get(&3_000)
        .expect("the refreshed tick 3000 row persists");
    assert_eq!(upper.liquidity_gross, U128::from(7u64));
}

/// R3-C-01 (V3 interrupted half): a capped rerun stages its creations but the held
/// pool's fee and map wait - together - for the anchored commit. An interruption
/// leaves the OLD fee bound to the OLD map, never a fresh fee on a capped row.
#[test]
fn r3_c_01_an_interrupted_v3_rerun_never_binds_the_fresh_fee_or_map() {
    let stub = StubNode::spawn(StubState::new(CHAIN as u64, 150, vec![stub_v3_pool()]));
    let dir = TempDir::new().unwrap();
    let (path, exchange_id) = seeded_db(dir.path(), "aerodrome_v3", "r3v3cap.db");
    let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
    let pool = Address::repeat_byte(7);

    run_pool_bootstrap(
        &PoolUpdaterDb::borrow_fixture(&db),
        bootstrap_spec(Some(50), 1024, None, provider(&stub)),
    )
    .expect("the seeding run completes");
    let pool_id = pool_row_id(&path, exchange_id, pool);

    {
        let mut held = stub.state();
        held.pools[0].v3_fee = Some(300);
        held.pools[0].ticks = vec![(0, 900, 1_234), (3_000, 7, -1_234)];
        for byte in [8_u8, 9] {
            let mut extra = stub_v3_pool();
            extra.pool = Address::repeat_byte(byte);
            held.pools.push(extra);
        }
    }
    let capped = run_pool_bootstrap(
        &PoolUpdaterDb::borrow_fixture(&db),
        bootstrap_spec(Some(100), 1, Some(1), provider(&stub)),
    )
    .expect("the capped rerun stops at its batch limit");
    assert_eq!(capped.outcome, BootstrapStop::BatchLimit);
    assert_eq!(
        capped.liquidity_maps_committed, 1,
        "the staged creation's map"
    );
    assert_eq!(
        v3_fee_columns(&path, exchange_id, pool),
        (100, 100, 1_000_000),
        "the held pool's fee is NOT refreshed by an interrupted rerun"
    );
    assert_eq!(
        scalar(
            &path,
            "SELECT liquidity_update_block FROM aerodrome_v3_pools WHERE pool_id = ?1",
            [pool_id]
        ),
        50,
        "the held pool's map is NOT rebuilt by an interrupted rerun"
    );

    let done = run_pool_bootstrap(
        &PoolUpdaterDb::borrow_fixture(&db),
        bootstrap_spec(Some(100), 1024, None, provider(&stub)),
    )
    .expect("the completing rerun finishes");
    assert_eq!(done.outcome, BootstrapStop::Complete);
    assert_eq!(
        v3_fee_columns(&path, exchange_id, pool),
        (300, 300, 1_000_000),
        "the completing rerun binds the refreshed fee exactly once"
    );
    assert_eq!(
        scalar(
            &path,
            "SELECT liquidity_update_block FROM aerodrome_v3_pools WHERE pool_id = ?1",
            [pool_id]
        ),
        100
    );
}

/// R3-C-02: a fee accessor answering above `uint24` is a decoding refusal, not a
/// stored value - the read folds 4 bytes to `u32` today, so `0x1000000` would land
/// in the fee columns. The bootstrap aborts with a `DecodingError` naming `uint24`
/// and commits nothing; `0xFFFFFF` itself is accepted and stored.
#[test]
fn r3_c_02_a_fee_above_uint24_aborts_the_bootstrap_without_committing() {
    let mut pool_state = stub_v3_pool();
    pool_state.v3_fee = Some(0x100_0000);
    let stub = StubNode::spawn(StubState::new(CHAIN as u64, 150, vec![pool_state]));
    let dir = TempDir::new().unwrap();
    let (path, exchange_id) = seeded_db(dir.path(), "aerodrome_v3", "r3c02.db");
    let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();

    let refused = run_pool_bootstrap(
        &PoolUpdaterDb::borrow_fixture(&db),
        bootstrap_spec(Some(50), 1024, None, provider(&stub)),
    )
    .expect_err("0x1000000 is not a uint24 fee and must refuse");
    assert!(
        matches!(
            &refused,
            BootstrapError::Provider(degenbot_core::errors::ProviderError::DecodingError {
                message,
            }) if message.contains("uint24")
        ),
        "the refusal is a DecodingError naming uint24, got {refused:?}"
    );
    assert_eq!(
        scalar(
            &path,
            "SELECT COUNT(*) FROM pools WHERE exchange_id = ?1",
            [exchange_id]
        ),
        0,
        "nothing committed behind the refusal"
    );
    assert_eq!(
        marker(&path, exchange_id),
        base_claim(),
        "no claim advanced"
    );

    // The largest uint24 is a real fee tier and is stored. (A fresh exchange: the
    // hard-aborted run above left its claim clear-required, as any aborted run does.)
    stub.state().pools[0].v3_fee = Some(0xFF_FFFF);
    let (path, exchange_id) = seeded_db(dir.path(), "aerodrome_v3", "r3c02_ok.db");
    let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
    let accepted = run_pool_bootstrap(
        &PoolUpdaterDb::borrow_fixture(&db),
        bootstrap_spec(Some(50), 1024, None, provider(&stub)),
    )
    .expect("0xFFFFFF is a valid uint24 fee");
    assert_eq!(accepted.outcome, BootstrapStop::Complete);
    assert_eq!(
        v3_fee_columns(&path, exchange_id, Address::repeat_byte(7)),
        (0xFF_FFFF, 0xFF_FFFF, 1_000_000)
    );
}

/// One exchange's V3 pool `liquidity_update_block` stamp.
fn v3_stamp(path: &Path, exchange_id: i64, pool: Address) -> i64 {
    scalar(
        path,
        "SELECT a.liquidity_update_block FROM aerodrome_v3_pools a JOIN pools p ON p.id = a.pool_id \
         WHERE p.exchange_id = ?1 AND p.address = ?2",
        rusqlite::params![exchange_id, pool.to_string()],
    )
}

/// R3-Q-01 (proceed half): a capped map-only rerun exposes NO staged map. Two
/// preexisting V3 pools, a capped rerun at a later block, NO PoolCreated events -
/// ordinary sync over the older liquidity event proceeds because the map refresh was
/// deferred to the final anchored commit the capped run never reached. A completing
/// rerun then binds the refreshed maps and fees exactly once (resume).
#[test]
fn r3_q_01_a_capped_map_only_rerun_exposes_no_staged_map_and_sync_proceeds() {
    let pool_a = stub_v3_pool();
    let mut pool_b = stub_v3_pool();
    pool_b.pool = Address::repeat_byte(8);
    pool_b.token1 = Address::repeat_byte(0xb8);
    let mut state = StubState::new(CHAIN as u64, 150, vec![pool_a.clone(), pool_b]);
    // The liquidity event ordinary sync replays after the first run: after the seed
    // marker (50), before the rerun's block (100). No PoolCreated anywhere.
    // The burn changes the chain's ticks() answers from block 80 on; reads below
    // 80 (the seed at 50, sync's inherited read at its snapshot) keep the base set.
    state
        .ticks_after
        .push((pool_a.pool, 80, vec![(0, 500, -1500), (3_000, 1500, 1000)]));
    state.logs.push(aerodrome_v3_burn_log(
        pool_a.pool,
        Address::repeat_byte(0xa0),
        0,
        3_000,
        500,
        80,
    ));
    let stub = StubNode::spawn(state);
    let dir = TempDir::new().unwrap();
    let (path, exchange_id) = seeded_db(dir.path(), "aerodrome_v3", "r3q_proceed.db");
    let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();

    let seeded = run_pool_bootstrap(
        &PoolUpdaterDb::borrow_fixture(&db),
        bootstrap_spec(Some(50), 1024, None, provider(&stub)),
    )
    .expect("the seeding run completes over both pools");
    assert_eq!(seeded.outcome, BootstrapStop::Complete);
    assert_eq!(seeded.pools_committed, 2);
    assert_eq!(v3_stamp(&path, exchange_id, pool_a.pool), 50);
    assert_eq!(v3_stamp(&path, exchange_id, Address::repeat_byte(8)), 50);

    // Both fees move; the rerun is capped before any batch can commit.
    {
        let mut held = stub.state();
        held.pools[0].v3_fee = Some(250);
        held.pools[1].v3_fee = Some(250);
    }
    let capped = run_pool_bootstrap(
        &PoolUpdaterDb::borrow_fixture(&db),
        bootstrap_spec(Some(100), 1, Some(0), provider(&stub)),
    )
    .expect("the capped rerun stops cleanly");
    assert_eq!(capped.outcome, BootstrapStop::BatchLimit);
    assert_eq!(
        marker(&path, exchange_id),
        (
            Some(50),
            Some("continuous".to_string()),
            Some(block_hash(50))
        ),
        "the capped rerun claims nothing"
    );
    assert_eq!(
        v3_stamp(&path, exchange_id, pool_a.pool),
        50,
        "no future-stamped map was exposed beside the marker at 50"
    );
    assert_eq!(v3_stamp(&path, exchange_id, Address::repeat_byte(8)), 50);
    assert_eq!(v3_fee_columns(&path, exchange_id, pool_a.pool).0, 100);

    // Ordinary sync over the block-80 burn proceeds: the trees sync replays are the
    // ones the marker at 50 claims, stamped at or below the event.
    let sync = run_pool_sync(
        &PoolUpdaterDb::borrow_fixture(&db),
        PoolSyncSpec {
            chain_id: CHAIN,
            stopping: StoppingPolicy::update_at(90),
            chunk_size: 500,
            max_block_range: 1_000,
            max_chunks: None,
            verify_all_interval: None,
            verify_all_at_completion: false,
            cancel: Arc::new(AtomicBool::new(false)),
            progress: Arc::new(NoProgress) as Arc<dyn ProgressSink>,
            provider: provider(&stub),
            now_ms: NOW_MS,
            poll_ms: 1,
            checkpoint_cadence: 0,
        },
    )
    .expect("ordinary sync proceeds - no staged map was exposed");
    assert_eq!(sync.committed_through, Some(90));
    assert_eq!(
        v3_stamp(&path, exchange_id, pool_a.pool),
        80,
        "the burn applied at its own block"
    );
    let pool_a_id = scalar(
        &path,
        "SELECT id FROM pools WHERE exchange_id = ?1 AND address = ?2",
        rusqlite::params![exchange_id, pool_a.pool.to_string()],
    );
    let map = PoolUpdaterDb::borrow_fixture(&db)
        .v3_liquidity_map(pool_a_id, 80)
        .expect("the synced map reads back");
    assert_eq!(
        map.get(&0).expect("tick 0 persists").liquidity_gross,
        U128::from(500u64),
        "the burn removed 500 from the lower tick"
    );

    // Resume: the completing rerun binds both refreshed maps and fees at its block.
    let resumed = run_pool_bootstrap(
        &PoolUpdaterDb::borrow_fixture(&db),
        bootstrap_spec(Some(100), 1024, None, provider(&stub)),
    )
    .expect("the completing rerun succeeds over the synced state");
    assert_eq!(resumed.outcome, BootstrapStop::Complete);
    assert_eq!(
        marker(&path, exchange_id),
        (
            Some(100),
            Some("continuous".to_string()),
            Some(block_hash(100))
        )
    );
    assert_eq!(v3_stamp(&path, exchange_id, pool_a.pool), 100);
    assert_eq!(v3_stamp(&path, exchange_id, Address::repeat_byte(8)), 100);
    assert_eq!(v3_fee_columns(&path, exchange_id, pool_a.pool).0, 250);
    assert_eq!(
        v3_fee_columns(&path, exchange_id, Address::repeat_byte(8)).0,
        250
    );
}

/// R3-Q-01 (refuse half): a pool whose committed map is stamped ABOVE the
/// exchange's marker - an older binary's staged refresh left beside an earlier
/// claim - is detected before inherited computation and refused with the typed
/// `BootstrapStaged` remedy, never the low-level position refusal against the
/// future stamp. Completing the bootstrap is the resume.
#[test]
fn r3_q_01_ordinary_sync_refuses_a_map_stamped_ahead_of_its_marker() {
    let pool = stub_v3_pool();
    let mut state = StubState::new(CHAIN as u64, 150, vec![pool.clone()]);
    state.logs.push(aerodrome_v3_burn_log(
        pool.pool,
        Address::repeat_byte(0xa0),
        0,
        3_000,
        500,
        80,
    ));
    let stub = StubNode::spawn(state);
    let dir = TempDir::new().unwrap();
    let (path, exchange_id) = seeded_db(dir.path(), "aerodrome_v3", "r3q_refuse.db");
    let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();

    let seeded = run_pool_bootstrap(
        &PoolUpdaterDb::borrow_fixture(&db),
        bootstrap_spec(Some(50), 1024, None, provider(&stub)),
    )
    .expect("the seeding run completes");
    assert_eq!(seeded.outcome, BootstrapStop::Complete);
    assert_eq!(v3_stamp(&path, exchange_id, pool.pool), 50);

    // The staged-map state an interrupted older-binary rerun would leave: the map
    // stamped at its read block (100) beside the marker that still claims 50.
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute(
            "UPDATE aerodrome_v3_pools SET liquidity_update_block = 100 \
             WHERE pool_id = (SELECT id FROM pools WHERE exchange_id = ?1)",
            [exchange_id],
        )
        .unwrap();
    }
    assert_eq!(v3_stamp(&path, exchange_id, pool.pool), 100);

    let refused = run_pool_sync(
        &PoolUpdaterDb::borrow_fixture(&db),
        PoolSyncSpec {
            chain_id: CHAIN,
            stopping: StoppingPolicy::update_at(90),
            chunk_size: 500,
            max_block_range: 1_000,
            max_chunks: None,
            verify_all_interval: None,
            verify_all_at_completion: false,
            cancel: Arc::new(AtomicBool::new(false)),
            progress: Arc::new(NoProgress) as Arc<dyn ProgressSink>,
            provider: provider(&stub),
            now_ms: NOW_MS,
            poll_ms: 1,
            checkpoint_cadence: 0,
        },
    )
    .expect_err("ordinary sync refuses the staged-ahead map before computing over it");

    let PoolSyncError::Sync(SyncError::Refused {
        projection,
        refusal,
    }) = &refused
    else {
        panic!("the refusal is the typed chunk refusal, got {refused:?}");
    };
    assert_eq!(projection, "pool-exchange:8453:1");
    assert_eq!(
        *refusal,
        ChunkRefusal::BootstrapStaged {
            pool: pool.pool,
            staged: StagedState::Map {
                stamp: 100,
                event: 80,
            },
            claim: StagedClaim::Marker(50),
        },
        "the refusal names the pool, the staged map, and its stamp"
    );
    let rendered = refused.to_string();
    assert!(
        rendered.contains("resume initialization"),
        "the refusal names the first remedy, got: {rendered}"
    );
    assert!(
        rendered.contains("reset the exchange"),
        "the refusal names the second remedy, got: {rendered}"
    );
    assert!(
        rendered.contains("bootstrap-staged liquidity map"),
        "the refusal names the staged map it found, got: {rendered}"
    );

    // Nothing advanced behind the refusal.
    assert_eq!(
        marker(&path, exchange_id),
        (
            Some(50),
            Some("continuous".to_string()),
            Some(block_hash(50))
        )
    );
    assert_eq!(v3_stamp(&path, exchange_id, pool.pool), 100);

    // The named remedy is the resume: completing the bootstrap rebuilds the map at
    // its block and claims it, after which ordinary sync admits the state.
    let completed = run_pool_bootstrap(
        &PoolUpdaterDb::borrow_fixture(&db),
        bootstrap_spec(Some(100), 1024, None, provider(&stub)),
    )
    .expect("the bootstrap completes over the staged-ahead map");
    assert_eq!(completed.outcome, BootstrapStop::Complete);
    assert_eq!(
        marker(&path, exchange_id),
        (
            Some(100),
            Some("continuous".to_string()),
            Some(block_hash(100))
        )
    );
    let sync = run_pool_sync(
        &PoolUpdaterDb::borrow_fixture(&db),
        PoolSyncSpec {
            chain_id: CHAIN,
            stopping: StoppingPolicy::update_at(100),
            chunk_size: 500,
            max_block_range: 1_000,
            max_chunks: None,
            verify_all_interval: None,
            verify_all_at_completion: false,
            cancel: Arc::new(AtomicBool::new(false)),
            progress: Arc::new(NoProgress) as Arc<dyn ProgressSink>,
            provider: provider(&stub),
            now_ms: NOW_MS,
            poll_ms: 1,
            checkpoint_cadence: 0,
        },
    )
    .expect("ordinary sync admits the completed state");
    // The marker already stands at the target: no chunk commits, so the run
    // reports no committed-through height rather than re-stating the marker.
    assert_eq!(sync.committed_through, None);
}

/// R4-C-01: an existing dynamic V3 row whose map is ALREADY stamped at the
/// rerun's block still owes the identity/fee read at that block - fee refresh
/// is decoupled from map staleness, so a current stamp never skips the fee.
/// (The stamp-behind-block half is
/// `r3_c_01_aerodrome_v3_dynamic_fee_and_map_refresh_at_the_final_commit`.)
#[test]
fn r4_c_01_current_stamp_dynamic_v3_row_still_refreshes_its_fee() {
    let stub = StubNode::spawn(StubState::new(CHAIN as u64, 150, vec![stub_v3_pool()]));
    let dir = TempDir::new().unwrap();
    let (path, exchange_id) = seeded_db(dir.path(), "aerodrome_v3", "r4c01.db");
    let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
    let pool = Address::repeat_byte(7);

    let seeded = run_pool_bootstrap(
        &PoolUpdaterDb::borrow_fixture(&db),
        bootstrap_spec(Some(50), 1024, None, provider(&stub)),
    )
    .expect("the seeding run completes");
    assert_eq!(seeded.outcome, BootstrapStop::Complete);
    assert_eq!(
        v3_fee_columns(&path, exchange_id, pool),
        (100, 100, 1_000_000)
    );
    assert_eq!(v3_stamp(&path, exchange_id, pool), 50);

    // The map already stands stamped at the rerun's block (a prior run rebuilt
    // and stamped it there); the factory fee has since moved to 300.
    {
        let pool_id = pool_row_id(&path, exchange_id, pool);
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute(
            "UPDATE aerodrome_v3_pools SET liquidity_update_block = 100 WHERE pool_id = ?1",
            [pool_id],
        )
        .unwrap();
    }
    assert_eq!(v3_stamp(&path, exchange_id, pool), 100);
    {
        let mut held = stub.state();
        held.pools[0].v3_fee = Some(300);
    }

    let rerun = run_pool_bootstrap(
        &PoolUpdaterDb::borrow_fixture(&db),
        bootstrap_spec(Some(100), 1024, None, provider(&stub)),
    )
    .expect("the fee-refreshing rerun completes");
    assert_eq!(rerun.outcome, BootstrapStop::Complete);
    assert_eq!(
        rerun.pools_committed, 0,
        "no row is re-created by a refresh"
    );
    assert_eq!(
        v3_fee_columns(&path, exchange_id, pool),
        (300, 300, 1_000_000),
        "the current-stamp row's fee refreshes at the final commit"
    );
    assert_eq!(v3_stamp(&path, exchange_id, pool), 100);
    assert_eq!(
        marker(&path, exchange_id),
        (
            Some(100),
            Some("continuous".to_string()),
            Some(block_hash(100))
        )
    );
}

/// R4-Q-01: with NO inherited-map trust mark, a staged map stamped ahead of
/// the marker (contents genuinely rebuilt at the later block) is detected
/// before inherited suspicion can report it: ordinary sync returns the typed
/// `BootstrapStaged` complete-or-reset remedy, never `InheritedMapSuspect`.
/// Completing the named bootstrap then admits the state.
#[test]
fn r4_q_01_inherited_staged_map_returns_bootstrap_staged_not_suspicion() {
    let pool = stub_v3_pool();
    let mut state = StubState::new(CHAIN as u64, 150, vec![pool.clone()]);
    state
        .ticks_after
        .push((pool.pool, 80, vec![(0, 500, -1500), (3_000, 1500, 1000)]));
    state.logs.push(aerodrome_v3_burn_log(
        pool.pool,
        Address::repeat_byte(0xa0),
        0,
        3_000,
        500,
        80,
    ));
    let stub = StubNode::spawn(state);
    let dir = TempDir::new().unwrap();
    let (path, exchange_id) = seeded_db(dir.path(), "aerodrome_v3", "r4q01.db");
    let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();

    // A completed run at 100: marker 100, map stamped 100 holding the
    // post-burn (block-80) tick contents.
    let seeded = run_pool_bootstrap(
        &PoolUpdaterDb::borrow_fixture(&db),
        bootstrap_spec(Some(100), 1024, None, provider(&stub)),
    )
    .expect("the seeding run completes");
    assert_eq!(seeded.outcome, BootstrapStop::Complete);
    assert_eq!(v3_stamp(&path, exchange_id, pool.pool), 100);
    assert!(
        PoolUpdaterDb::borrow_fixture(&db)
            .trust_mark(CHAIN)
            .expect("the trust mark reads")
            .is_none(),
        "no inherited-map trust mark exists yet"
    );

    // The interrupted older-binary shape: that same stamp-100 map beside a
    // marker that still claims only 50.
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute(
            "UPDATE exchanges SET last_update_block = 50, last_update_block_hash = ?2 WHERE id = ?1",
            rusqlite::params![exchange_id, block_hash(50)],
        )
        .unwrap();
    }
    assert_eq!(
        marker(&path, exchange_id),
        (
            Some(50),
            Some("continuous".to_string()),
            Some(block_hash(50))
        )
    );

    let refused = run_pool_sync(
        &PoolUpdaterDb::borrow_fixture(&db),
        PoolSyncSpec {
            chain_id: CHAIN,
            stopping: StoppingPolicy::update_at(90),
            chunk_size: 500,
            max_block_range: 1_000,
            max_chunks: None,
            verify_all_interval: None,
            verify_all_at_completion: false,
            cancel: Arc::new(AtomicBool::new(false)),
            progress: Arc::new(NoProgress) as Arc<dyn ProgressSink>,
            provider: provider(&stub),
            now_ms: NOW_MS,
            poll_ms: 1,
            checkpoint_cadence: 0,
        },
    )
    .expect_err("the staged-ahead inherited map refuses before suspicion");

    let PoolSyncError::Sync(SyncError::Refused {
        projection,
        refusal,
    }) = &refused
    else {
        panic!("the refusal is the typed chunk refusal, got {refused:?}");
    };
    assert_eq!(projection, "pool-exchange:8453:1");
    assert_eq!(
        *refusal,
        ChunkRefusal::BootstrapStaged {
            pool: pool.pool,
            staged: StagedState::Map {
                stamp: 100,
                event: 51,
            },
            claim: StagedClaim::Marker(50),
        },
        "the refusal names the pool, the staged map, and its stamp"
    );
    let rendered = refused.to_string();
    assert!(
        rendered.contains("resume initialization"),
        "the refusal names the first remedy, got: {rendered}"
    );
    assert!(
        rendered.contains("reset the exchange"),
        "the refusal names the second remedy, got: {rendered}"
    );
    assert_eq!(v3_stamp(&path, exchange_id, pool.pool), 100);
    assert_eq!(
        marker(&path, exchange_id),
        (
            Some(50),
            Some("continuous".to_string()),
            Some(block_hash(50))
        ),
        "nothing advanced behind the refusal"
    );

    // The named remedy: completing the bootstrap at 100 claims the staged map,
    // after which ordinary sync admits the state.
    let completed = run_pool_bootstrap(
        &PoolUpdaterDb::borrow_fixture(&db),
        bootstrap_spec(Some(100), 1024, None, provider(&stub)),
    )
    .expect("the bootstrap completes over the staged-ahead map");
    assert_eq!(completed.outcome, BootstrapStop::Complete);
    assert_eq!(
        marker(&path, exchange_id),
        (
            Some(100),
            Some("continuous".to_string()),
            Some(block_hash(100))
        )
    );
    let sync = run_pool_sync(
        &PoolUpdaterDb::borrow_fixture(&db),
        PoolSyncSpec {
            chain_id: CHAIN,
            stopping: StoppingPolicy::update_at(100),
            chunk_size: 500,
            max_block_range: 1_000,
            max_chunks: None,
            verify_all_interval: None,
            verify_all_at_completion: false,
            cancel: Arc::new(AtomicBool::new(false)),
            progress: Arc::new(NoProgress) as Arc<dyn ProgressSink>,
            provider: provider(&stub),
            now_ms: NOW_MS,
            poll_ms: 1,
            checkpoint_cadence: 0,
        },
    )
    .expect("ordinary sync admits the completed state");
    assert_eq!(sync.committed_through, None);
}

#[test]
fn update_initializes_a_discovered_v4_cold_boot_at_the_pinned_registry_height() {
    let mut pool = StubV4Pool::new(
        V4_MANAGER,
        V4PoolKey {
            currency0: Address::repeat_byte(0x81),
            currency1: Address::repeat_byte(0x82),
            fee: 500,
            tick_spacing: 60,
            hooks: Address::ZERO,
        },
    );
    pool.ticks = vec![(-60, 10, -10), (60, 10, 10)];
    let mut state = StubState::new(CHAIN as u64, 100, Vec::new());
    state.v4_pools = vec![pool.clone()];
    let stub = StubNode::spawn(state);
    let dir = TempDir::new().unwrap();
    let (path, exchange_id) = seeded_v4_db(dir.path(), "v4-discovered-pinned.db", V4_MANAGER);
    let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
    let registry = write_v4_registry(dir.path(), std::slice::from_ref(&pool), 90);

    let initialized = run_pool_sync_with_registry(
        &PoolUpdaterDb::borrow_fixture(&db),
        update_spec(provider(&stub), 90),
        &registry,
    )
    .expect("update initializes the V4-only registry at its pinned height");

    assert_eq!(initialized.total_pools_written, 1);
    assert_eq!(initialized.total_liquidity_applies, 1);
    assert_eq!(initialized.committed_through, Some(90));
    assert_eq!(
        marker(&path, exchange_id),
        (
            Some(90),
            Some("continuous".to_string()),
            Some(block_hash(90)),
        )
    );
    {
        let state = stub.state();
        assert_eq!(state.get_logs_count(), 0);
        assert_eq!(
            state.v4_extsload_reads.first(),
            Some(&(V4_MANAGER, Some(90)))
        );
        assert!(
            state
                .v4_extsload_reads
                .iter()
                .all(|read| *read == (V4_MANAGER, Some(90))),
            "every manager storage read is pinned at H: {:?}",
            state.v4_extsload_reads
        );
    }

    let followed = run_pool_sync_with_registry(
        &PoolUpdaterDb::borrow_fixture(&db),
        update_spec(provider(&stub), 100),
        &registry,
    )
    .expect("ordinary sync resumes after the anchored registry height");

    assert_eq!(followed.total_pools_written, 0);
    assert_eq!(followed.committed_through, Some(100));
    assert_eq!(stub.state().lowest_log_from_block(), Some(91));
    assert!(
        stub.state().get_logs.iter().all(|params| {
            params[0]["fromBlock"]
                .as_str()
                .and_then(|block| block.strip_prefix("0x"))
                .and_then(|block| u64::from_str_radix(block, 16).ok())
                .is_some_and(|block| block >= 91)
        }),
        "ordinary sync never rescans from block 1: {:?}",
        stub.state().get_logs
    );
}

#[test]
fn default_update_initializes_a_discovered_v4_cold_boot() {
    let mut pool = StubV4Pool::new(
        V4_MANAGER,
        V4PoolKey {
            currency0: Address::repeat_byte(0x83),
            currency1: Address::repeat_byte(0x84),
            fee: 3_000,
            tick_spacing: 60,
            hooks: Address::ZERO,
        },
    );
    pool.ticks = vec![(-120, 20, -20), (120, 20, 20)];
    let mut state = StubState::new(CHAIN as u64, 100, Vec::new());
    state.v4_pools = vec![pool.clone()];
    let stub = StubNode::spawn(state);
    let dir = TempDir::new().unwrap();
    let (path, exchange_id) = seeded_v4_db(dir.path(), "v4-discovered-default.db", V4_MANAGER);
    let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
    let registry = write_v4_registry(dir.path(), std::slice::from_ref(&pool), 100);
    let mut spec = update_spec(provider(&stub), 100);
    spec.stopping = StoppingPolicy::update_now();

    let initialized =
        run_pool_sync_with_registry(&PoolUpdaterDb::borrow_fixture(&db), spec, &registry)
            .expect("the default update target initializes the V4-only registry");

    assert_eq!(initialized.total_pools_written, 1);
    assert_eq!(initialized.total_liquidity_applies, 1);
    assert_eq!(initialized.to_block, 100);
    assert_eq!(initialized.committed_through, Some(100));
    assert_eq!(
        marker(&path, exchange_id),
        (
            Some(100),
            Some("continuous".to_string()),
            Some(block_hash(100)),
        )
    );
    {
        let state = stub.state();
        assert_eq!(state.get_logs_count(), 0);
        assert_eq!(
            state.v4_extsload_reads.first(),
            Some(&(V4_MANAGER, Some(100)))
        );
        assert!(
            state
                .v4_extsload_reads
                .iter()
                .all(|read| *read == (V4_MANAGER, Some(100))),
            "every manager storage read is pinned at H: {:?}",
            state.v4_extsload_reads
        );
    }

    {
        let mut state = stub.state();
        state.finalized = 105;
        state.latest = 107;
    }
    let followed = run_pool_sync_with_registry(
        &PoolUpdaterDb::borrow_fixture(&db),
        update_spec(provider(&stub), 105),
        &registry,
    )
    .expect("ordinary sync adopts the default-target checkpoint");

    assert_eq!(followed.total_pools_written, 0);
    assert_eq!(followed.committed_through, Some(105));
    assert_eq!(stub.state().lowest_log_from_block(), Some(101));
    assert!(
        stub.state().get_logs.iter().all(|params| {
            params[0]["fromBlock"]
                .as_str()
                .and_then(|block| block.strip_prefix("0x"))
                .and_then(|block| u64::from_str_radix(block, 16).ok())
                .is_some_and(|block| block >= 101)
        }),
        "ordinary sync never rescans from block 1: {:?}",
        stub.state().get_logs
    );
}

/// A native zero-fee pool, a dynamic-fee pool, and a hooked static pool all retain
/// their complete registry identity and their complete spacing-bounded tick map.
#[test]
fn v4_bootstrap_persists_native_dynamic_and_hooked_identities_and_maps() {
    let native = V4PoolKey {
        currency0: Address::ZERO,
        currency1: Address::repeat_byte(0x91),
        fee: 0,
        tick_spacing: 1,
        hooks: Address::ZERO,
    };
    let dynamic = V4PoolKey {
        currency0: Address::repeat_byte(0x92),
        currency1: Address::repeat_byte(0x93),
        fee: V4_DYNAMIC_FEE_FLAG,
        tick_spacing: 60,
        hooks: Address::ZERO,
    };
    let hooked = V4PoolKey {
        currency0: Address::repeat_byte(0x94),
        currency1: Address::repeat_byte(0x95),
        fee: 500,
        tick_spacing: 10,
        hooks: Address::repeat_byte(0x96),
    };
    let mut native_state = StubV4Pool::new(V4_MANAGER, native.clone());
    native_state.ticks = vec![(-1, 11, -11), (1, 11, 11)];
    let mut dynamic_state = StubV4Pool::new(V4_MANAGER, dynamic.clone());
    dynamic_state.lp_fee = 3_000;
    dynamic_state.liquidity = 99;
    dynamic_state.ticks = vec![(-60, 22, -22), (120, 22, 22)];
    let mut hooked_state = StubV4Pool::new(V4_MANAGER, hooked.clone());
    hooked_state.ticks = vec![(-3_000, 33, -33), (3_000, 33, 33)];
    let pools = vec![native_state, dynamic_state, hooked_state];
    let mut state = StubState::new(CHAIN as u64, 100, Vec::new());
    state.v4_pools = pools.clone();
    let stub = StubNode::spawn(state);
    let dir = TempDir::new().unwrap();
    let (path, exchange_id) = seeded_v4_db(dir.path(), "v4-create.db", V4_MANAGER);
    let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
    let registry = write_v4_registry(dir.path(), &pools, 100);

    let report = run_pool_bootstrap_with_registry(
        &PoolUpdaterDb::borrow_fixture(&db),
        bootstrap_spec(Some(100), 1024, None, provider(&stub)),
        &registry,
    )
    .expect("native, dynamic, and hooked V4 identities bootstrap");

    assert_eq!(report.outcome, BootstrapStop::Complete);
    assert_eq!(report.pools_committed, 3);
    assert_eq!(report.liquidity_maps_committed, 3);
    assert_eq!(report.exchanges[0].enumerated, 3);
    assert_eq!(report.exchanges[0].remaining, 0);
    assert_eq!(
        scalar(
            &path,
            "SELECT COUNT(*) FROM managed_pools WHERE manager_id IN \
             (SELECT id FROM pool_managers WHERE exchange_id = ?1)",
            [exchange_id],
        ),
        3
    );
    assert_eq!(
        marker(&path, exchange_id),
        (
            Some(100),
            Some("continuous".to_string()),
            Some(block_hash(100)),
        )
    );
    let conn = read_only(&path);
    let (stored_native, stored_native_fee, stored_native_hooks): (String, i64, String) = conn
        .query_row(
            "SELECT t0.address, v4.fee_currency0, v4.hooks \
             FROM uniswap_v4_pools v4 \
             JOIN erc20_tokens t0 ON t0.id = v4.currency0_id \
             WHERE v4.pool_hash = ?1",
            [pools[0].pool_id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(stored_native, Address::ZERO.to_checksum(None));
    assert_eq!(stored_native_fee, 0);
    assert_eq!(stored_native_hooks, Address::ZERO.to_checksum(None));
    assert_eq!(
        scalar(
            &path,
            "SELECT fee_currency0 FROM uniswap_v4_pools WHERE pool_hash = ?1",
            [pools[1].pool_id.to_string()],
        ),
        i64::from(V4_DYNAMIC_FEE_FLAG),
        "the dynamic sentinel is retained, not Slot0's current lpFee"
    );
    assert_eq!(
        scalar(
            &path,
            "SELECT fee_currency0 FROM uniswap_v4_pools WHERE pool_hash = ?1",
            [pools[2].pool_id.to_string()],
        ),
        500
    );
    assert_eq!(
        scalar(
            &path,
            "SELECT COUNT(*) FROM uniswap_v4_pools WHERE hooks = ?1",
            [hooked.hooks.to_checksum(None)],
        ),
        1
    );
    drop(conn);

    let handle = PoolUpdaterDb::borrow_fixture(&db);
    for (pool, expected) in pools.iter().zip([
        BTreeSet::from([-1, 1]),
        BTreeSet::from([-60, 120]),
        BTreeSet::from([-3_000, 3_000]),
    ]) {
        let state = handle
            .v4_pool_update_state(&pool.pool_id.to_string(), CHAIN)
            .unwrap()
            .expect("the V4 row exists");
        assert_eq!(state.snapshot_block(), 100);
        let actual: BTreeSet<i32> = handle
            .v4_liquidity_map(state.pool_id, 100)
            .unwrap()
            .into_keys()
            .collect();
        assert_eq!(actual, expected, "complete map for {}", pool.pool_id);
    }
    assert_eq!(stub.state().get_logs_count(), 0);
}

#[test]
fn v4_bootstrap_scopes_the_same_pool_id_to_sequential_managers() {
    let manager_a = V4_MANAGER;
    let manager_b = Address::repeat_byte(0x42);
    let key = V4PoolKey {
        currency0: Address::repeat_byte(0x71),
        currency1: Address::repeat_byte(0x72),
        fee: 500,
        tick_spacing: 60,
        hooks: Address::ZERO,
    };
    let mut pool_a = StubV4Pool::new(manager_a, key.clone());
    pool_a.ticks = vec![(-60, 10, -10)];
    let mut pool_b = StubV4Pool::new(manager_b, key);
    pool_b.ticks = vec![(120, 20, 20)];
    pool_b.ticks_after.push((101, vec![(180, 30, 30)]));
    assert_eq!(pool_a.pool_id, pool_b.pool_id);

    let mut state = StubState::new(CHAIN as u64, 100, Vec::new());
    state.v4_pools = vec![pool_a.clone(), pool_b.clone()];
    let stub = StubNode::spawn(state);
    let dir = TempDir::new().unwrap();
    let (path, exchange_a) = seeded_v4_db(dir.path(), "v4-two-managers.db", manager_a);
    let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
    let registry_a = write_v4_registry(dir.path(), std::slice::from_ref(&pool_a), 100);

    let first = run_pool_bootstrap_with_registry(
        &PoolUpdaterDb::borrow_fixture(&db),
        bootstrap_spec(Some(100), 1_024, None, provider(&stub)),
        &registry_a,
    )
    .expect("manager A bootstraps the shared PoolKey");
    assert_eq!(first.pools_committed, 1);
    assert_eq!(first.liquidity_maps_committed, 1);
    assert_eq!(marker(&path, exchange_a).0, Some(100));

    let exchange_b = {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute(
            "UPDATE exchanges SET active = 0 WHERE id = ?1",
            [exchange_a],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO exchanges (chain_id, name, active, factory, cursor_origin)              VALUES (?1, 'uniswap_v4', 1, ?2, 'cold_boot')",
            rusqlite::params![CHAIN, manager_b.to_checksum(None)],
        )
        .unwrap();
        conn.last_insert_rowid()
    };
    db.upsert_pool_manager(manager_b, CHAIN, "uniswap_v4", None, exchange_b)
        .unwrap();
    let registry_b = write_v4_registry(dir.path(), std::slice::from_ref(&pool_b), 100);
    let second = run_pool_bootstrap_with_registry(
        &PoolUpdaterDb::borrow_fixture(&db),
        bootstrap_spec(Some(100), 1_024, None, provider(&stub)),
        &registry_b,
    )
    .expect("manager B independently bootstraps the same PoolKey");
    assert_eq!(second.pools_committed, 1);
    assert_eq!(second.liquidity_maps_committed, 1);
    assert_eq!(marker(&path, exchange_b).0, Some(100));
    assert_eq!(
        scalar(&path, "SELECT COUNT(*) FROM uniswap_v4_pools", []),
        2
    );
    assert_eq!(
        scalar(
            &path,
            "SELECT COUNT(DISTINCT pool_hash) FROM uniswap_v4_pools",
            [],
        ),
        1
    );

    {
        let mut state = stub.state();
        state.finalized = 101;
        state.latest = 103;
        state.v4_extsload_reads.clear();
    }
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute(
        "UPDATE exchanges SET last_update_block = NULL, last_update_block_hash = NULL, \
         cursor_origin = 'cold_boot' WHERE id = ?1",
        [exchange_b],
    )
    .unwrap();
    drop(conn);
    let registry_b = write_v4_registry(dir.path(), std::slice::from_ref(&pool_b), 101);
    let refreshed = run_pool_bootstrap_with_registry(
        &PoolUpdaterDb::borrow_fixture(&db),
        bootstrap_spec(Some(101), 1_024, None, provider(&stub)),
        &registry_b,
    )
    .expect("manager B refreshes only its own stale row");
    assert_eq!(refreshed.pools_committed, 0);
    assert_eq!(refreshed.liquidity_maps_committed, 1);
    assert_eq!(marker(&path, exchange_b).0, Some(101));
    assert_eq!(marker(&path, exchange_a).0, Some(100));
    assert!(stub
        .state()
        .v4_extsload_reads
        .iter()
        .all(|read| *read == (manager_b, Some(101))));

    let conn = read_only(&path);
    let handle = PoolUpdaterDb::borrow_fixture(&db);
    for (manager, expected_ticks, expected_block) in [
        (manager_a, BTreeSet::from([-60]), 100),
        (manager_b, BTreeSet::from([180]), 101),
    ] {
        let (managed_pool_id, block, log_index): (i64, Option<i64>, Option<i64>) = conn
            .query_row(
                "SELECT v4.managed_pool_id, v4.liquidity_update_block,                         v4.liquidity_update_log_index                  FROM uniswap_v4_pools v4                  JOIN managed_pools managed ON managed.id = v4.managed_pool_id                  JOIN pool_managers manager ON manager.id = managed.manager_id                  WHERE manager.address = ?1 AND v4.pool_hash = ?2",
                rusqlite::params![manager.to_checksum(None), pool_a.pool_id.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!((block, log_index), (Some(expected_block), Some(0)));
        let ticks = handle
            .v4_liquidity_map(managed_pool_id, expected_block.try_into().unwrap())
            .unwrap()
            .into_keys()
            .collect::<BTreeSet<_>>();
        assert_eq!(ticks, expected_ticks, "tick map at {manager}");
    }
}

#[test]
fn v4_capped_resume_has_no_marker_or_duplicates_and_current_rows_skip_reads() {
    let pools: Vec<StubV4Pool> = (1..=3)
        .map(|index| {
            StubV4Pool::new(
                V4_MANAGER,
                V4PoolKey {
                    currency0: Address::repeat_byte(0xa0),
                    currency1: Address::repeat_byte(0xa0 + index),
                    fee: 500,
                    tick_spacing: 60,
                    hooks: Address::ZERO,
                },
            )
        })
        .collect();
    let mut state = StubState::new(CHAIN as u64, 100, Vec::new());
    state.v4_pools = pools.clone();
    let stub = StubNode::spawn(state);
    let dir = TempDir::new().unwrap();
    let (path, exchange_id) = seeded_v4_db(dir.path(), "v4-resume.db", V4_MANAGER);
    let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
    let registry = write_v4_registry(dir.path(), &pools, 100);

    let first = run_pool_bootstrap_with_registry(
        &PoolUpdaterDb::borrow_fixture(&db),
        bootstrap_spec(Some(100), 2, Some(1), provider(&stub)),
        &registry,
    )
    .expect("the capped V4 bootstrap commits its first staged batch");
    assert_eq!(first.outcome, BootstrapStop::BatchLimit);
    assert_eq!(first.pools_committed, 2);
    assert_eq!(first.liquidity_maps_committed, 2);
    assert_eq!(first.pools_remaining, 1);
    assert_eq!(first.committed_through, None);
    assert_eq!(marker(&path, exchange_id), base_claim());

    let second = run_pool_bootstrap_with_registry(
        &PoolUpdaterDb::borrow_fixture(&db),
        bootstrap_spec(Some(100), 2, None, provider(&stub)),
        &registry,
    )
    .expect("the resumed V4 bootstrap finishes without duplicates");
    assert_eq!(second.outcome, BootstrapStop::Complete);
    assert_eq!(second.pools_committed, 1);
    assert_eq!(second.exchanges[0].already_committed, 2);
    assert_eq!(second.exchanges[0].committed, 1);
    assert_eq!(second.exchanges[0].remaining, 0);
    assert_eq!(
        scalar(&path, "SELECT COUNT(*) FROM uniswap_v4_pools", []),
        3
    );
    assert_eq!(
        scalar(
            &path,
            "SELECT COUNT(DISTINCT pool_hash) FROM uniswap_v4_pools",
            []
        ),
        3
    );
    assert_eq!(marker(&path, exchange_id).0, Some(100));

    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute(
        "UPDATE exchanges SET last_update_block = NULL, last_update_block_hash = NULL, \
         cursor_origin = 'cold_boot' WHERE id = ?1",
        [exchange_id],
    )
    .unwrap();
    drop(conn);
    stub.state().v4_extsload_calls = 0;
    let current = run_pool_bootstrap_with_registry(
        &PoolUpdaterDb::borrow_fixture(&db),
        bootstrap_spec(Some(100), 2, None, provider(&stub)),
        &registry,
    )
    .expect("identical current rows need only the final marker");
    assert_eq!(current.pools_committed, 0);
    assert_eq!(current.liquidity_maps_committed, 0);
    assert_eq!(current.exchanges[0].already_committed, 3);
    assert_eq!(stub.state().v4_extsload_calls, 0);
    assert_eq!(
        scalar(&path, "SELECT COUNT(*) FROM uniswap_v4_pools", []),
        3
    );
}

#[test]
fn v4_stale_row_refreshes_and_drains_its_complete_map() {
    let key = V4PoolKey {
        currency0: Address::repeat_byte(0xb0),
        currency1: Address::repeat_byte(0xb1),
        fee: 500,
        tick_spacing: 60,
        hooks: Address::ZERO,
    };
    let mut pool = StubV4Pool::new(V4_MANAGER, key);
    pool.ticks = vec![(-60, 10, -10), (60, 10, 10)];
    pool.ticks_after.push((101, vec![(120, 20, 20)]));
    let mut state = StubState::new(CHAIN as u64, 100, Vec::new());
    state.v4_pools = vec![pool.clone()];
    let stub = StubNode::spawn(state);
    let dir = TempDir::new().unwrap();
    let (path, exchange_id) = seeded_v4_db(dir.path(), "v4-stale.db", V4_MANAGER);
    let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
    let registry = write_v4_registry(dir.path(), std::slice::from_ref(&pool), 100);
    run_pool_bootstrap_with_registry(
        &PoolUpdaterDb::borrow_fixture(&db),
        bootstrap_spec(Some(100), 1024, None, provider(&stub)),
        &registry,
    )
    .expect("the initial map commits");

    {
        let mut state = stub.state();
        state.finalized = 101;
        state.latest = 103;
    }
    let registry = write_v4_registry(dir.path(), std::slice::from_ref(&pool), 101);
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute(
        "UPDATE exchanges SET last_update_block = NULL, last_update_block_hash = NULL, \
         cursor_origin = 'cold_boot' WHERE id = ?1",
        [exchange_id],
    )
    .unwrap();
    drop(conn);

    let refreshed = run_pool_bootstrap_with_registry(
        &PoolUpdaterDb::borrow_fixture(&db),
        bootstrap_spec(Some(101), 1024, None, provider(&stub)),
        &registry,
    )
    .expect("the stale row refreshes its map");
    assert_eq!(refreshed.pools_committed, 0);
    assert_eq!(refreshed.liquidity_maps_committed, 1);
    let handle = PoolUpdaterDb::borrow_fixture(&db);
    let state = handle
        .v4_pool_update_state(&pool.pool_id.to_string(), CHAIN)
        .unwrap()
        .unwrap();
    assert_eq!(state.snapshot_block(), 101);
    let ticks: BTreeSet<i32> = handle
        .v4_liquidity_map(state.pool_id, 101)
        .unwrap()
        .into_keys()
        .collect();
    assert_eq!(ticks, BTreeSet::from([120]));
    assert_eq!(
        scalar(&path, "SELECT COUNT(*) FROM uniswap_v4_pools", []),
        1
    );
}

#[test]
fn v4_stored_key_mismatch_refuses_before_state_reads() {
    let mut pool = StubV4Pool::new(
        V4_MANAGER,
        V4PoolKey {
            currency0: Address::repeat_byte(0xc0),
            currency1: Address::repeat_byte(0xc1),
            fee: 500,
            tick_spacing: 60,
            hooks: Address::ZERO,
        },
    );
    pool.ticks = vec![(60, 1, 1)];
    let mut state = StubState::new(CHAIN as u64, 100, Vec::new());
    state.v4_pools = vec![pool.clone()];
    let stub = StubNode::spawn(state);
    let dir = TempDir::new().unwrap();
    let (path, exchange_id) = seeded_v4_db(dir.path(), "v4-wrong-key.db", V4_MANAGER);
    let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
    let registry = write_v4_registry(dir.path(), std::slice::from_ref(&pool), 100);
    run_pool_bootstrap_with_registry(
        &PoolUpdaterDb::borrow_fixture(&db),
        bootstrap_spec(Some(100), 1024, None, provider(&stub)),
        &registry,
    )
    .unwrap();
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute(
        "UPDATE uniswap_v4_pools SET hooks = ?1 WHERE pool_hash = ?2",
        rusqlite::params![
            Address::repeat_byte(0xee).to_checksum(None),
            pool.pool_id.to_string()
        ],
    )
    .unwrap();
    conn.execute(
        "UPDATE exchanges SET last_update_block = NULL, last_update_block_hash = NULL, \
         cursor_origin = 'cold_boot' WHERE id = ?1",
        [exchange_id],
    )
    .unwrap();
    drop(conn);
    stub.state().v4_extsload_calls = 0;

    let error = run_pool_bootstrap_with_registry(
        &PoolUpdaterDb::borrow_fixture(&db),
        bootstrap_spec(Some(100), 1024, None, provider(&stub)),
        &registry,
    )
    .expect_err("a stored immutable key mismatch is not refreshed or duplicated");
    assert!(error.to_string().contains("immutable"), "{error}");
    assert_eq!(stub.state().v4_extsload_calls, 0);
    assert_eq!(marker(&path, exchange_id), base_claim());
    assert_eq!(
        scalar(&path, "SELECT COUNT(*) FROM uniswap_v4_pools", []),
        1
    );
}

#[test]
fn v4_configured_manager_must_match_the_registry_and_exchange() {
    let pool = StubV4Pool::new(
        V4_MANAGER,
        V4PoolKey {
            currency0: Address::repeat_byte(0xd0),
            currency1: Address::repeat_byte(0xd1),
            fee: 500,
            tick_spacing: 60,
            hooks: Address::ZERO,
        },
    );
    let mut state = StubState::new(CHAIN as u64, 100, Vec::new());
    state.v4_pools = vec![pool.clone()];
    let stub = StubNode::spawn(state);
    let dir = TempDir::new().unwrap();
    let (path, exchange_id) = seeded_v4_db(
        dir.path(),
        "v4-wrong-manager.db",
        Address::repeat_byte(0x99),
    );
    let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
    let registry = write_v4_registry(dir.path(), std::slice::from_ref(&pool), 100);

    let error = run_pool_bootstrap_with_registry(
        &PoolUpdaterDb::borrow_fixture(&db),
        bootstrap_spec(Some(100), 1024, None, provider(&stub)),
        &registry,
    )
    .expect_err("a differently configured PoolManager is refused");
    assert!(error.to_string().contains("PoolManager"), "{error}");
    assert_eq!(stub.state().v4_extsload_calls, 0);
    assert_eq!(marker(&path, exchange_id), base_claim());
    assert_eq!(
        scalar(&path, "SELECT COUNT(*) FROM uniswap_v4_pools", []),
        0
    );
}

#[test]
fn v4_zero_slot0_refuses_without_a_row_or_marker() {
    let mut pool = StubV4Pool::new(
        V4_MANAGER,
        V4PoolKey {
            currency0: Address::ZERO,
            currency1: Address::repeat_byte(0xe1),
            fee: 0,
            tick_spacing: 1,
            hooks: Address::ZERO,
        },
    );
    pool.sqrt_price_x96 = U256::ZERO;
    let mut state = StubState::new(CHAIN as u64, 100, Vec::new());
    state.v4_pools = vec![pool.clone()];
    let stub = StubNode::spawn(state);
    let dir = TempDir::new().unwrap();
    let (path, exchange_id) = seeded_v4_db(dir.path(), "v4-zero-slot0.db", V4_MANAGER);
    let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
    let registry = write_v4_registry(dir.path(), std::slice::from_ref(&pool), 100);

    let error = run_pool_bootstrap_with_registry(
        &PoolUpdaterDb::borrow_fixture(&db),
        bootstrap_spec(Some(100), 1024, None, provider(&stub)),
        &registry,
    )
    .expect_err("V4 Initialize has no deployed-uninitialized shape");
    assert!(error.to_string().contains("zero Slot0"), "{error}");
    assert_eq!(marker(&path, exchange_id), base_claim());
    assert_eq!(
        scalar(&path, "SELECT COUNT(*) FROM uniswap_v4_pools", []),
        0
    );
}

/// Three replay pools and their `ModifyLiquidity` history in block order:
/// A mints twice and partly burns, B mints once, C mints then fully burns
/// (its final book is empty). Final per-tick `(gross, net)`:
/// A `-60:(600,600) 0:(500,500) 60:(600,-600) 120:(500,-500)` (active 1100
/// through tick 0), B `-120:(300,300) 120:(300,-300)` (active 300), C none.
fn replay_pools_and_logs() -> (Vec<StubV4Pool>, Vec<serde_json::Value>) {
    let key = |c0: u8, c1: u8| V4PoolKey {
        currency0: Address::repeat_byte(c0),
        currency1: Address::repeat_byte(c1),
        fee: 500,
        tick_spacing: 60,
        hooks: Address::ZERO,
    };
    let mut a = StubV4Pool::new(V4_MANAGER, key(0x81, 0x82));
    a.liquidity = 1100;
    a.ticks = vec![
        (-60, 600, 600),
        (0, 500, 500),
        (60, 600, -600),
        (120, 500, -500),
    ];
    let mut b = StubV4Pool::new(V4_MANAGER, key(0x83, 0x84));
    b.liquidity = 300;
    b.ticks = vec![(-120, 300, 300), (120, 300, -300)];
    let c = StubV4Pool::new(V4_MANAGER, key(0x85, 0x86));
    let logs = vec![
        v4_modify_liquidity_log(V4_MANAGER, a.pool_id, -60, 60, 1_000, 50, 0),
        v4_modify_liquidity_log(V4_MANAGER, c.pool_id, -60, 60, 700, 50, 1),
        v4_modify_liquidity_log(V4_MANAGER, b.pool_id, -120, 120, 300, 55, 0),
        v4_modify_liquidity_log(V4_MANAGER, a.pool_id, 0, 120, 500, 60, 0),
        v4_modify_liquidity_log(V4_MANAGER, a.pool_id, -60, 60, -400, 70, 0),
        v4_modify_liquidity_log(V4_MANAGER, c.pool_id, -60, 60, -700, 80, 0),
    ];
    (vec![a, b, c], logs)
}

/// The committed `(tick, gross, net)` rows for one pool id at the pin.
fn committed_replay_map(
    handle: &PoolUpdaterDb<'_>,
    pool: &StubV4Pool,
) -> Vec<(i32, String, String)> {
    let state = handle
        .v4_pool_update_state(&pool.pool_id.to_string(), CHAIN)
        .expect("the V4 update state reads")
        .expect("the V4 row exists");
    assert_eq!(state.snapshot_block(), 100);
    let mut rows: Vec<(i32, String, String)> = handle
        .v4_liquidity_map(state.pool_id, 100)
        .expect("the committed map reads")
        .into_iter()
        .map(|(tick, at)| {
            (
                tick,
                at.liquidity_gross.to_string(),
                at.liquidity_net.to_string(),
            )
        })
        .collect();
    rows.sort_by_key(|(tick, _, _)| *tick);
    rows
}

/// REAL stub-node replay bootstrap: archive logs scan into the sidecar, the
/// pre-phase verifies every pool against pruned scalars, and the writer
/// commits exact rows/maps/cursor in batches of two. A rerun skips the
/// scan on the complete sidecar; a marker reset refreshes with no new rows.
#[test]
fn v4_replay_stub_bootstrap_commits_exact_rows_maps_and_cursor() {
    let (pools, logs) = replay_pools_and_logs();
    let mut state = StubState::new(CHAIN as u64, 100, Vec::new());
    state.v4_pools = pools.clone();
    state.logs = logs;
    state.honor_log_address_filter = true;
    let stub = StubNode::spawn(state);
    let dir = TempDir::new().unwrap();
    let (path, exchange_id) = seeded_v4_db(dir.path(), "v4-replay.db", V4_MANAGER);
    let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
    let registry = write_v4_registry(dir.path(), &pools, 100);
    let mut options = V4ReplayOptions::new(provider(&stub));
    options.batch_size = 2;
    options.workers = 1;
    options.max_requests_per_second = None;

    let outcome = run_pool_update_with_v4_replay(
        &PoolUpdaterDb::borrow_fixture(&db),
        CHAIN,
        Some(100),
        500,
        1_000,
        provider(&stub),
        options,
        Arc::new(AtomicBool::new(false)),
        Arc::new(NoProgress) as Arc<dyn ProgressSink>,
        None,
        false,
        &registry,
    )
    .expect("the replay scan, verification, and bootstrap complete");
    let V4ReplayRunOutcome::Bootstrapped {
        scan,
        bootstrap,
        forward,
    } = outcome
    else {
        panic!("expected a bootstrapped replay outcome, got {outcome:?}");
    };
    let scan = scan.expect("the first run scans");
    assert_eq!(scan.logs, 6);
    assert_eq!(scan.ranges_committed, 1, "one 1..=100 tile");
    let bootstrap = bootstrap.expect("the first run bootstraps");
    assert_eq!(bootstrap.outcome, BootstrapStop::Complete);
    assert_eq!(
        bootstrap.block,
        Some(100),
        "the run pins the registry target"
    );
    assert_eq!(bootstrap.pools_committed, 3);
    assert_eq!(bootstrap.committed_through, Some(100));
    assert!(
        forward.is_none(),
        "a target at the pin needs no forward chunk"
    );
    assert_eq!(
        marker(&path, exchange_id),
        (
            Some(100),
            Some("continuous".to_string()),
            Some(block_hash(100))
        )
    );
    assert_eq!(
        scalar(&path, "SELECT COUNT(*) FROM uniswap_v4_pools", []),
        3
    );
    assert!(
        stub.state().get_logs_count() >= 1,
        "archive scan traffic; digest audit refetches may share a keep-alive connection"
    );
    let handle = PoolUpdaterDb::borrow_fixture(&db);
    assert_eq!(
        committed_replay_map(&handle, &pools[0]),
        vec![
            (-60, "600".to_string(), "600".to_string()),
            (0, "500".to_string(), "500".to_string()),
            (60, "600".to_string(), "-600".to_string()),
            (120, "500".to_string(), "-500".to_string()),
        ]
    );
    assert_eq!(
        committed_replay_map(&handle, &pools[1]),
        vec![
            (-120, "300".to_string(), "300".to_string()),
            (120, "300".to_string(), "-300".to_string()),
        ]
    );
    assert_eq!(
        committed_replay_map(&handle, &pools[2]),
        Vec::<(i32, String, String)>::new(),
        "the drained pool commits its row with an empty map"
    );
    assert_eq!(
        scalar(
            &path,
            "SELECT COUNT(*) FROM managed_pool_liquidity_positions",
            []
        ),
        6
    );

    // Rerun: the complete sidecar skips scanning and the pin marker skips
    // the bootstrap; only the digest audit is refetched.
    let mut options = V4ReplayOptions::new(provider(&stub));
    options.batch_size = 2;
    let rerun = run_pool_update_with_v4_replay(
        &PoolUpdaterDb::borrow_fixture(&db),
        CHAIN,
        Some(100),
        500,
        1_000,
        provider(&stub),
        options,
        Arc::new(AtomicBool::new(false)),
        Arc::new(NoProgress) as Arc<dyn ProgressSink>,
        None,
        false,
        &registry,
    )
    .expect("the complete-sidecar rerun is a no-op");
    let V4ReplayRunOutcome::Bootstrapped {
        scan, bootstrap, ..
    } = rerun
    else {
        panic!("expected a bootstrapped rerun outcome, got {rerun:?}");
    };
    assert!(scan.is_none(), "a complete sidecar is never rescanned");
    assert!(
        bootstrap.is_none(),
        "the pin marker needs no second bootstrap"
    );
    assert!(
        stub.state().get_logs_count() >= 1,
        "the keep-alive stub may record only one request per connection"
    );

    // Refresh at the same pin: reset the marker claim, rerun. Verification
    // runs again, but current rows need no new pools or maps.
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute(
        "UPDATE exchanges SET last_update_block = NULL, last_update_block_hash = NULL, cursor_origin = 'cold_boot' WHERE id = ?1",
        [exchange_id],
    )
    .unwrap();
    drop(conn);
    let mut options = V4ReplayOptions::new(provider(&stub));
    options.batch_size = 2;
    let refreshed = run_pool_update_with_v4_replay(
        &PoolUpdaterDb::borrow_fixture(&db),
        CHAIN,
        Some(100),
        500,
        1_000,
        provider(&stub),
        options,
        Arc::new(AtomicBool::new(false)),
        Arc::new(NoProgress) as Arc<dyn ProgressSink>,
        None,
        false,
        &registry,
    )
    .expect("the same-pin refresh completes");
    let V4ReplayRunOutcome::Bootstrapped { bootstrap, .. } = refreshed else {
        panic!("expected a bootstrapped refresh outcome, got {refreshed:?}");
    };
    let bootstrap = bootstrap.expect("the reset marker bootstraps again");
    assert_eq!(bootstrap.outcome, BootstrapStop::Complete);
    assert_eq!(bootstrap.pools_committed, 0);
    assert_eq!(bootstrap.exchanges[0].already_committed, 3);
    assert_eq!(
        scalar(&path, "SELECT COUNT(*) FROM uniswap_v4_pools", []),
        3
    );
    assert_eq!(
        scalar(
            &path,
            "SELECT COUNT(*) FROM managed_pool_liquidity_positions",
            []
        ),
        6
    );
    assert_eq!(
        marker(&path, exchange_id),
        (
            Some(100),
            Some("continuous".to_string()),
            Some(block_hash(100))
        )
    );
    assert!(
        stub.state().get_logs_count() >= 1,
        "archive traffic persists across reruns; exact keep-alive request counts are not asserted"
    );
}

/// A bounded soak scan stops explicitly incomplete: committed ranges stay in
/// the sidecar, gaps remain, and no bootstrap batch or marker lands.
#[test]
fn v4_replay_scan_limit_reports_incomplete_without_bootstrap() {
    let (pools, logs) = replay_pools_and_logs();
    let mut state = StubState::new(CHAIN as u64, 100, Vec::new());
    state.v4_pools = pools.clone();
    state.logs = logs;
    state.honor_log_address_filter = true;
    let stub = StubNode::spawn(state);
    let dir = TempDir::new().unwrap();
    let (path, exchange_id) = seeded_v4_db(dir.path(), "v4-replay-limit.db", V4_MANAGER);
    let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
    let registry = write_v4_registry(dir.path(), &pools, 100);
    let mut options = V4ReplayOptions::new(provider(&stub));
    options.workers = 1;
    options.max_requests_per_second = None;
    options.initial_tile_blocks = 50;
    options.scan_range_limit = Some(1);

    let outcome = run_pool_update_with_v4_replay(
        &PoolUpdaterDb::borrow_fixture(&db),
        CHAIN,
        Some(100),
        500,
        1_000,
        provider(&stub),
        options,
        Arc::new(AtomicBool::new(false)),
        Arc::new(NoProgress) as Arc<dyn ProgressSink>,
        None,
        false,
        &registry,
    )
    .expect("the bounded scan reports instead of bootstrapping");
    let V4ReplayRunOutcome::ScanIncomplete {
        from_block,
        pin_block,
        committed_ranges,
        gaps,
        cancelled,
    } = outcome
    else {
        panic!("expected an incomplete scan outcome, got {outcome:?}");
    };
    assert_eq!(from_block, 1);
    assert_eq!(pin_block, 100);
    assert_eq!(committed_ranges, 1);
    assert_eq!(gaps, 1);
    assert!(!cancelled, "the bounded limit is not a cancel");
    assert_eq!(marker(&path, exchange_id), base_claim());
    assert_eq!(
        scalar(&path, "SELECT COUNT(*) FROM uniswap_v4_pools", []),
        0
    );
}
