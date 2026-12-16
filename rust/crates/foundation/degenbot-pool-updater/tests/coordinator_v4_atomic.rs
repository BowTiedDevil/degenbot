//! A V4 batch's family rows, receipts and sync cursor are one commit
//! (ADR-119 D2/D4/D9), proven against a real `SQLite` file rather than a fake:
//! the coordinator drives the production [`DbPoolSyncStore`], the adapter
//! writes the managed pool's liquidity map and its decoded event deltas
//! through the transaction connection, and the test reads the rows back to
//! check that a commit landed every half and a refusal landed none.
#![expect(clippy::expect_used)]

use alloy::primitives::{Address, B256};
use degenbot_db::fixture::FixtureDb;
use degenbot_db::pool_updater::PoolUpdaterDb;
use degenbot_db::sync::pool_sync::{ScanFrontierAdvance, ScanFrontierOrigin};
use degenbot_db::sync::{BlockCoordinate, EventPosition, PoolSubject};
use degenbot_db::{ApplyLiquidityAtTick, BlockLog, LiquidityWriteSet};
use degenbot_pool_updater::{
    apply_v4_delta, persist_v4_snapshot, AdapterError, CoordinatorError, CoverageAdvance,
    DbPoolSyncStore, PoolSyncAdapter, PoolSyncCoordinator, PoolSyncEvent, PoolSyncStore,
    ScanReceipt, SnapshotRead, StepOutcome, V4SnapshotWrite,
};
use hashbrown::HashMap;
use rusqlite::{params, Connection};
use tempfile::TempDir;

const CHAIN: i64 = 1;
const MANAGED_ONE: PoolSubject = PoolSubject::ManagedPool { id: 1 };
const MANAGED_TWO: PoolSubject = PoolSubject::ManagedPool { id: 2 };

fn hash(seed: u8) -> B256 {
    B256::repeat_byte(seed)
}

/// The canonical coordinate at `block`: the hash `canonical_hash_at` reports
/// for that block, so a pin is canonical by construction.
fn pin(block: u64) -> BlockCoordinate {
    BlockCoordinate::new(block, hash(u8::try_from(block % 251).unwrap_or(1)))
}

/// A temp DB with one exchange, one V4 `PoolManager` and `pools` managed
/// pools (1, and 2 when requested), each with a `uniswap_v4_pools` row.
fn seeded_with(pools: i64) -> (TempDir, std::path::PathBuf, i64) {
    let dir = TempDir::new().expect("temp dir");
    let path = dir.path().join("v4-batch.db");
    let exchange_id = {
        let (db, _state) = FixtureDb::open_for_writes(&path).expect("fixture");
        let exchange = db
            .upsert_exchange(CHAIN, "uniswap_v4", Address::repeat_byte(0xf1), None)
            .expect("exchange");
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
        .expect("tokens");
        conn.execute(
            "INSERT INTO pool_managers (id, address, chain, kind, exchange_id) \
             VALUES (1, ?1, ?2, 'uniswap_v4', ?3)",
            params![
                Address::repeat_byte(0xcc).to_checksum(None),
                CHAIN,
                exchange.id
            ],
        )
        .expect("manager");
        for id in 1..=pools {
            conn.execute(
                "INSERT INTO managed_pools (id, kind, manager_id) VALUES (?1, 'uniswap_v4', 1)",
                params![id],
            )
            .expect("managed pool");
            conn.execute(
                "INSERT INTO uniswap_v4_pools (managed_pool_id, pool_hash, hooks, \
                 currency0_id, currency1_id, fee_currency0, fee_currency1, \
                 fee_denominator, tick_spacing) \
                 VALUES (?1, ?2, ?3, 1, 2, 0, 0, 1_000_000, 60)",
                params![
                    id,
                    hash(u8::try_from(0x40 + id).unwrap_or(0x44)).to_string(),
                    Address::repeat_byte(0xdd).to_checksum(None)
                ],
            )
            .expect("v4 row");
        }
        exchange.id
    };
    (dir, path, exchange_id)
}

fn seeded() -> (TempDir, std::path::PathBuf, i64) {
    seeded_with(1)
}

fn seeded_two_pools() -> (TempDir, std::path::PathBuf, i64) {
    seeded_with(2)
}

fn tick_map(ticks: &[i32]) -> HashMap<i32, ApplyLiquidityAtTick> {
    ticks
        .iter()
        .map(|tick| {
            (
                *tick,
                ApplyLiquidityAtTick {
                    liquidity_net: 1_000i128,
                    liquidity_gross: alloy::primitives::U128::from(1_000u64),
                    block: 0,
                },
            )
        })
        .collect()
}

/// One decoded V4 liquidity event: the pool the EVENT names (its cursor is
/// what coverage advances) and the managed pool its decoded delta targets,
/// so a test can refuse the family write without hiding the event.
///
/// `creates_pool` marks an `Initialize`-style discovery: the event's apply
/// writes the managed pool's own family row, which is what makes the pool
/// registrable at all (B4-C3).
#[derive(Debug, Clone, Copy)]
struct V4Event {
    subject_id: i64,
    delta_pool_id: i64,
    tick: i32,
    block: u64,
    log_index: u64,
    creates_pool: bool,
}

impl V4Event {
    fn for_pool(id: i64, tick: i32, block: u64, log_index: u64) -> Self {
        Self {
            subject_id: id,
            delta_pool_id: id,
            tick,
            block,
            log_index,
            creates_pool: false,
        }
    }

    /// An `Initialize` that creates managed pool `id`, which has no row yet.
    fn discovering(id: i64, tick: i32, block: u64, log_index: u64) -> Self {
        Self {
            creates_pool: true,
            ..Self::for_pool(id, tick, block, log_index)
        }
    }
}

/// The address the fixture registers as the V4 `PoolManager` for `CHAIN`.
fn manager_address() -> String {
    Address::repeat_byte(0xcc).to_checksum(None)
}

/// A V4 adapter whose family writes go to the real database through the
/// coordinator's transaction connection. The knobs inject the refusals the
/// rollback cases need.
struct V4Adapter {
    heads: std::collections::VecDeque<BlockCoordinate>,
    head: BlockCoordinate,
    ticks: Vec<i32>,
    refuse_persist: bool,
    hash_override: Option<(u64, B256)>,
    hash_error: bool,
    hash_error_at: Option<u64>,
    events: Vec<V4Event>,
}

impl degenbot_pool_updater::ScanSpoolCodec for V4Event {
    fn encode(&self) -> Vec<u8> {
        let mut out = degenbot_pool_updater::SpoolEncoder::new();
        out.i64(self.subject_id);
        out.i64(self.delta_pool_id);
        out.i32(self.tick);
        out.u64(self.block);
        out.u64(self.log_index);
        out.bool(self.creates_pool);
        out.finish()
    }

    fn decode(bytes: &[u8]) -> Result<Self, String> {
        let mut input = degenbot_pool_updater::SpoolDecoder::new(bytes);
        let decoded = Self {
            subject_id: input.i64()?,
            delta_pool_id: input.i64()?,
            tick: input.i32()?,
            block: input.u64()?,
            log_index: input.u64()?,
            creates_pool: input.bool()?,
        };
        input.finish()?;
        Ok(decoded)
    }
}

impl V4Adapter {
    fn new(head: BlockCoordinate, ticks: &[i32]) -> Self {
        Self {
            heads: std::collections::VecDeque::new(),
            head,
            ticks: ticks.to_vec(),
            refuse_persist: false,
            hash_override: None,
            hash_error: false,
            hash_error_at: None,
            events: Vec::new(),
        }
    }
}

impl PoolSyncAdapter for V4Adapter {
    type EventPayload = V4Event;
    type SnapshotPayload = V4SnapshotWrite;

    fn scanned_from(&self) -> Option<u64> {
        None
    }

    fn canonical_head(&mut self) -> Result<BlockCoordinate, AdapterError> {
        if let Some(head) = self.heads.pop_front() {
            self.head = head;
        }
        Ok(self.head)
    }

    fn canonical_hash_at(&mut self, block_number: u64) -> Result<B256, AdapterError> {
        if self.hash_error || self.hash_error_at == Some(block_number) {
            return Err(AdapterError::Other("hash read failed".to_string()));
        }
        if let Some((block, over)) = self.hash_override {
            if block == block_number {
                return Ok(over);
            }
        }
        Ok(hash(u8::try_from(block_number % 251).unwrap_or(1)))
    }

    fn scan_events(
        &mut self,
        after_block: u64,
        _through: BlockCoordinate,
    ) -> Result<ScanReceipt<V4Event>, AdapterError> {
        let events = self.events.clone();
        let events = events
            .into_iter()
            .map(|event| {
                let subject = PoolSubject::ManagedPool {
                    id: event.subject_id,
                };
                let delivered = PoolSyncEvent::new(subject, event.block, event.log_index, event);
                if event.creates_pool {
                    delivered.with_discovery(subject)
                } else {
                    delivered
                }
            })
            .collect();
        Ok(ScanReceipt::new(events, Some(after_block)))
    }

    fn read_snapshot(
        &mut self,
        pin: BlockCoordinate,
        subjects: &[PoolSubject],
    ) -> Result<Vec<SnapshotRead<V4SnapshotWrite>>, AdapterError> {
        let subject_id = subjects.first().map_or(1, |subject| subject.id());
        let write = V4SnapshotWrite::new(
            subject_id,
            tick_map(&self.ticks),
            BlockLog {
                block: pin.block_number(),
                log_index: 0,
            },
        );
        Ok(subjects
            .iter()
            .map(|subject| SnapshotRead::new(*subject, pin, write.clone()))
            .collect())
    }

    fn persist_snapshot(
        &mut self,
        _pin: BlockCoordinate,
        reads: &[SnapshotRead<V4SnapshotWrite>],
        family: Option<&Connection>,
    ) -> Result<(), AdapterError> {
        if self.refuse_persist {
            return Err(AdapterError::Other("family write refused".to_string()));
        }
        for read in reads {
            persist_v4_snapshot(read.payload(), family)?;
        }
        Ok(())
    }

    fn apply_event(
        &mut self,
        event: &PoolSyncEvent<V4Event>,
        family: Option<&Connection>,
    ) -> Result<(), AdapterError> {
        let payload = event.payload();
        if payload.creates_pool {
            let row = degenbot_db::discovery::V4PoolRowInput {
                pool_hash: hash(u8::try_from(payload.subject_id).unwrap_or(0x40)).to_string(),
                hooks: Address::repeat_byte(0xdd),
                currency0_address: Address::repeat_byte(0x01),
                currency1_address: Address::repeat_byte(0x02),
                fee: 0,
                tick_spacing: 60,
            };
            let connection = family.ok_or_else(|| {
                AdapterError::Other("a V4 creation needs the transaction connection".to_string())
            })?;
            let created = degenbot_db::sync::pool_sync_family::upsert_v4_pools(
                connection,
                CHAIN,
                &manager_address(),
                1_000_000,
                &[row],
            )
            .map_err(|error| AdapterError::Other(format!("creation refused: {error}")))?;
            if created != [payload.subject_id] {
                return Err(AdapterError::Other(format!(
                    "the creation answered ids {created:?} instead of the discovered pool"
                )));
            }
        }
        let mut ticks: HashMap<i32, ApplyLiquidityAtTick> = HashMap::new();
        ticks.insert(
            payload.tick,
            ApplyLiquidityAtTick {
                liquidity_net: 500i128,
                liquidity_gross: alloy::primitives::U128::from(500u64),
                block: payload.block,
            },
        );
        let delta = LiquidityWriteSet {
            pool_id: payload.delta_pool_id,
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

fn live_ticks(path: &std::path::Path) -> Vec<i64> {
    let conn = Connection::open(path).expect("open");
    let mut statement = conn
        .prepare("SELECT tick FROM managed_pool_liquidity_positions ORDER BY tick")
        .expect("prepare");
    let ticks = statement
        .query_map([], |row| row.get::<_, i64>(0))
        .expect("query")
        .map(|row| row.expect("row"))
        .collect();
    ticks
}

fn receipt_count(path: &std::path::Path) -> i64 {
    let conn = Connection::open(path).expect("open");
    conn.query_row("SELECT COUNT(*) FROM pool_sync_event_receipts", [], |row| {
        row.get(0)
    })
    .expect("receipt count")
}

fn cursor_row(path: &std::path::Path) -> (String, Option<i64>) {
    cursor_row_of(path, 1)
}

fn cursor_row_of(path: &std::path::Path, id: i64) -> (String, Option<i64>) {
    let conn = Connection::open(path).expect("open");
    conn.query_row(
        "SELECT state, snapshot_block FROM pool_sync_cursors \
         WHERE subject_kind = 'managed_pool' AND subject_id = ?1",
        params![id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .expect("cursor row")
}

/// The `managed_pools` ids the database holds, ordered.
fn managed_pool_rows(path: &std::path::Path) -> Vec<i64> {
    let conn = Connection::open(path).expect("open");
    let mut statement = conn
        .prepare("SELECT id FROM managed_pools ORDER BY id")
        .expect("prepare");
    statement
        .query_map([], |row| row.get::<_, i64>(0))
        .expect("query")
        .map(|row| row.expect("row"))
        .collect()
}

/// The ticks the committed map holds for one managed pool, ordered.
fn tick_rows(path: &std::path::Path, managed_pool_id: i64) -> Vec<i64> {
    let conn = Connection::open(path).expect("open");
    let mut statement = conn
        .prepare(
            "SELECT tick FROM managed_pool_liquidity_positions \
             WHERE managed_pool_id = ?1 ORDER BY tick",
        )
        .expect("prepare");
    statement
        .query_map(params![managed_pool_id], |row| row.get::<_, i64>(0))
        .expect("query")
        .map(|row| row.expect("row"))
        .collect()
}

fn synced_through(path: &std::path::Path) -> Option<i64> {
    synced_through_of(path, 1)
}

fn synced_through_of(path: &std::path::Path, id: i64) -> Option<i64> {
    let conn = Connection::open(path).expect("open");
    conn.query_row(
        "SELECT synced_through_block FROM pool_sync_cursors \
         WHERE subject_kind = 'managed_pool' AND subject_id = ?1",
        params![id],
        |row| row.get(0),
    )
    .expect("synced through")
}

/// Snapshot one pool at `block` with `ticks`, through the production store.
fn snapshot_pool(
    path: &std::path::Path,
    exchange_id: i64,
    subject: PoolSubject,
    block: u64,
    ticks: &[i32],
) {
    let (fixture, _state) = FixtureDb::open_for_writes(path).expect("reopen");
    let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
    let store = DbPoolSyncStore::new(&updater, exchange_id);
    let mut coordinator = PoolSyncCoordinator::new(
        V4Adapter::new(pin(block), ticks),
        store,
        exchange_id,
        1,
        &[subject],
    )
    .expect("coordinator");
    coordinator.step().expect("snapshot step");
}

/// Record one durable receipt through the production store's atomic door
/// WITHOUT advancing coverage, so a test can place duplicate evidence above a
/// pool's coverage.
fn seed_receipt(
    path: &std::path::Path,
    exchange_id: i64,
    subject: PoolSubject,
    position: EventPosition,
) {
    let (fixture, _state) = FixtureDb::open_for_writes(path).expect("reopen");
    let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
    let mut store = DbPoolSyncStore::new(&updater, exchange_id);
    let mut noop = |_family: Option<&Connection>| Ok(());
    store
        .apply_events_atomically(
            &mut noop,
            &[(subject, vec![position])],
            &CoverageAdvance::none(pin(position.block_number())),
            &[],
            None,
        )
        .expect("receipt seeded");
}

/// Put one pool on a committed cursor at `block` WITHOUT running a
/// catch-up, so a test can arrange a coordinate ahead of a later head.
fn force_snapshot_ahead(
    path: &std::path::Path,
    exchange_id: i64,
    subject: PoolSubject,
    block: u64,
) {
    let (fixture, _state) = FixtureDb::open_for_writes(path).expect("reopen");
    let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
    let store = DbPoolSyncStore::new(&updater, exchange_id);
    let mut store = store;
    store.register(&[subject]).expect("register");
    store.begin_snapshot(&[subject]).expect("begin");
    store
        .commit_snapshot(pin(block), &[subject])
        .expect("commit");
}

/// A committed V4 batch states its pin in the family rows AND the cursor:
/// one transaction, both halves (ADR-119 D2).
#[test]
fn a_v4_batch_commits_its_map_and_its_cursor_together() {
    let (_dir, path, exchange_id) = seeded();
    {
        let (fixture, _state) = FixtureDb::open_for_writes(&path).expect("reopen");
        let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
        let store = DbPoolSyncStore::new(&updater, exchange_id);
        let mut coordinator = PoolSyncCoordinator::new(
            V4Adapter::new(pin(100), &[120, 180, 240]),
            store,
            exchange_id,
            16,
            &[MANAGED_ONE],
        )
        .expect("coordinator");

        let outcome = coordinator.step().expect("snapshot step");
        assert!(matches!(outcome, StepOutcome::Snapshotted { .. }));
    }
    assert_eq!(live_ticks(&path), vec![120, 180, 240]);
    let (state, block) = cursor_row(&path);
    assert_eq!(state, "catching_up");
    assert_eq!(block, Some(100));
}

/// A refused family write lands neither the map nor the cursor: the batch
/// returns to pending and nothing is certified (ADR-119 D2/D9).
#[test]
fn a_refused_v4_family_write_lands_neither_map_nor_cursor() {
    let (_dir, path, exchange_id) = seeded();
    {
        let (fixture, _state) = FixtureDb::open_for_writes(&path).expect("reopen");
        let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
        let store = DbPoolSyncStore::new(&updater, exchange_id);
        let mut adapter = V4Adapter::new(pin(100), &[120, 180]);
        adapter.refuse_persist = true;
        let mut coordinator =
            PoolSyncCoordinator::new(adapter, store, exchange_id, 16, &[MANAGED_ONE])
                .expect("coordinator");

        let error = coordinator.step().expect_err("persist refusal surfaces");
        assert!(matches!(
            error,
            degenbot_pool_updater::CoordinatorError::Adapter(_)
        ));
    }
    assert!(live_ticks(&path).is_empty(), "no map row survives");
    let (state, block) = cursor_row(&path);
    assert_eq!(state, "resnapshot_required");
    assert_eq!(block, None, "no snapshot coordinate is certified");
}

/// A resnapshot that later succeeds writes the fresh map and drops the
/// ticks the new pin omits, and its cursor names that pin.
#[test]
fn a_later_pin_replaces_the_map_and_restates_the_cursor() {
    let (_dir, path, exchange_id) = seeded();
    snapshot_pool(&path, exchange_id, MANAGED_ONE, 100, &[120, 180, 240]);
    assert_eq!(live_ticks(&path), vec![120, 180, 240]);

    {
        let (fixture, _state) = FixtureDb::open_for_writes(&path).expect("reopen");
        let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
        let store = DbPoolSyncStore::new(&updater, exchange_id);
        let mut coordinator = PoolSyncCoordinator::new(
            V4Adapter::new(pin(140), &[120, 240]),
            store,
            exchange_id,
            16,
            &[MANAGED_ONE],
        )
        .expect("coordinator");
        coordinator
            .store_mut()
            .mark_resnapshot_required(&[MANAGED_ONE])
            .expect("force resnapshot");
        let outcome = coordinator.step().expect("resnapshot step");
        assert!(matches!(
            outcome,
            StepOutcome::Snapshotted { pin: committed, .. } if committed == pin(140)
        ));
    }
    assert_eq!(
        live_ticks(&path),
        vec![120, 240],
        "the omitted tick is gone"
    );
    let (state, block) = cursor_row(&path);
    assert_eq!(state, "catching_up");
    assert_eq!(block, Some(140), "the cursor names the new pin");
}

/// Boundary-1 finding B2-SC1 (preferred outcome) plus B2-S1: one catch-up
/// chunk's V4 event delta, its receipt AND the coverage advance commit
/// together, so a committing chunk states all three.
#[test]
fn v4_event_delta_receipt_and_coverage_commit_together() {
    let (_dir, path, exchange_id) = seeded();
    snapshot_pool(&path, exchange_id, MANAGED_ONE, 90, &[]);
    assert_eq!(synced_through(&path), Some(90));
    assert_eq!(receipt_count(&path), 0);

    {
        let (fixture, _state) = FixtureDb::open_for_writes(&path).expect("reopen");
        let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
        let store = DbPoolSyncStore::new(&updater, exchange_id);
        let mut adapter = V4Adapter::new(pin(100), &[]);
        adapter.events = vec![V4Event::for_pool(1, 120, 95, 1)];
        let mut coordinator =
            PoolSyncCoordinator::new(adapter, store, exchange_id, 16, &[MANAGED_ONE])
                .expect("coordinator");
        coordinator.step().expect("catch-up with a delta");
    }
    assert_eq!(live_ticks(&path), vec![120], "the V4 delta was applied");
    assert_eq!(receipt_count(&path), 1, "its receipt committed beside it");
    assert_eq!(
        synced_through(&path),
        Some(100),
        "coverage advanced with it"
    );
    let (frontier_block, frontier_hash, frontier_origin): (i64, String, String) =
        Connection::open(&path)
            .expect("open")
            .query_row(
                "SELECT scanned_block, scanned_hash, scanned_origin \
                 FROM exchange_discovery_state WHERE exchange_id = ?1",
                params![exchange_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("the scan frontier committed beside the chunk");
    assert_eq!(frontier_block, 100);
    assert_eq!(frontier_hash, pin(100).block_hash().to_string());
    assert_eq!(
        frontier_origin, "genesis",
        "a genesis-anchored frontier remains genesis across later scans"
    );
}

/// B4-S1 (ADR-119 acceptance example 15): failing to READ the new head's
/// canonical hash is an uncommitted chunk abort. It invalidates no existing
/// evidence — the pool keeps its durable receipt, its cursor state, its
/// synced-through coordinate and its family rows — so a transient node
/// failure cannot fleet every pool into a fresh snapshot and destroy every
/// duplicate-detection window.
#[test]
fn a_head_hash_read_error_leaves_receipt_cursor_and_family_rows_untouched() {
    let (_dir, path, exchange_id) = seeded();
    snapshot_pool(&path, exchange_id, MANAGED_ONE, 100, &[150]);
    seed_receipt(&path, exchange_id, MANAGED_ONE, EventPosition::new(105, 3));
    assert_eq!(receipt_count(&path), 1);

    {
        let (fixture, _state) = FixtureDb::open_for_writes(&path).expect("reopen");
        let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
        let store = DbPoolSyncStore::new(&updater, exchange_id);
        let mut adapter = V4Adapter::new(pin(110), &[]);
        adapter.events = vec![V4Event::for_pool(1, 120, 106, 1)];
        // Only the HEAD's block fails to answer: the pool's own stored
        // coordinate at 100 is still canonical.
        adapter.hash_error_at = Some(110);
        let mut coordinator =
            PoolSyncCoordinator::new(adapter, store, exchange_id, 16, &[MANAGED_ONE])
                .expect("coordinator");
        let error = coordinator
            .step()
            .expect_err("the head read failure surfaces");
        assert!(matches!(error, CoordinatorError::Adapter(_)));
        assert!(
            !coordinator.trace().iter().any(|entry| matches!(
                entry,
                degenbot_pool_updater::CoordinatorTrace::PoolsMarkedResnapshotRequired { .. }
            )),
            "a failed head verification marks no pool for a resnapshot"
        );
    }
    assert_eq!(receipt_count(&path), 1, "the receipt survives the abort");
    assert_eq!(live_ticks(&path), vec![150], "no delta row landed");
    assert_eq!(synced_through(&path), Some(100), "coverage did not move");
    let (state, block) = cursor_row(&path);
    assert_eq!(state, "catching_up", "the pool is not sent to resnapshot");
    assert_eq!(block, Some(100), "the snapshot coordinate is unchanged");
}

/// B4-S1: a head-ONLY hash mismatch (the pool's own stored coordinates are
/// canonical) writes nothing and marks nothing; the next pass's
/// stored-coordinate scan finds no orphan and the canonical chunk applies its
/// event exactly once.
#[test]
fn a_head_only_hash_mismatch_leaves_receipt_cursor_and_family_rows_untouched() {
    let (_dir, path, exchange_id) = seeded();
    snapshot_pool(&path, exchange_id, MANAGED_ONE, 100, &[150]);
    seed_receipt(&path, exchange_id, MANAGED_ONE, EventPosition::new(105, 3));

    {
        let (fixture, _state) = FixtureDb::open_for_writes(&path).expect("reopen");
        let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
        let store = DbPoolSyncStore::new(&updater, exchange_id);
        let mut adapter = V4Adapter::new(pin(110), &[]);
        adapter.events = vec![V4Event::for_pool(1, 120, 106, 1)];
        adapter.hash_override = Some((110, B256::repeat_byte(0xEE)));
        let mut coordinator =
            PoolSyncCoordinator::new(adapter, store, exchange_id, 16, &[MANAGED_ONE])
                .expect("coordinator");
        let outcome = coordinator
            .step()
            .expect("a head-only mismatch is a scoped outcome, not an error");
        assert_eq!(outcome, StepOutcome::CaughtUpOnly { head: pin(110) });
        assert!(
            !coordinator.trace().iter().any(|entry| matches!(
                entry,
                degenbot_pool_updater::CoordinatorTrace::PoolsMarkedResnapshotRequired { .. }
            )),
            "no family, receipt or cursor state is invalidated"
        );
    }
    assert_eq!(receipt_count(&path), 1, "the receipt is untouched");
    assert_eq!(live_ticks(&path), vec![150], "no delta row landed");
    assert_eq!(synced_through(&path), Some(100), "coverage did not move");
    let (state, block) = cursor_row(&path);
    assert_eq!(state, "catching_up");
    assert_eq!(block, Some(100));

    // Recovery: the next pass at a verified canonical head applies the chunk's
    // event once, and the receipt set only grows by that applied position.
    {
        let (fixture, _state) = FixtureDb::open_for_writes(&path).expect("reopen");
        let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
        let store = DbPoolSyncStore::new(&updater, exchange_id);
        let mut adapter = V4Adapter::new(pin(120), &[]);
        adapter.events = vec![V4Event::for_pool(1, 120, 106, 1)];
        let mut coordinator =
            PoolSyncCoordinator::new(adapter, store, exchange_id, 16, &[MANAGED_ONE])
                .expect("coordinator");
        coordinator.step().expect("the recovery chunk commits");
    }
    assert_eq!(synced_through(&path), Some(120), "coverage advanced once");
    assert_eq!(live_ticks(&path), vec![120, 150], "the event applied once");
    assert_eq!(
        receipt_count(&path),
        2,
        "the applied position added its receipt"
    );
}

/// B2-S1: a canonical-hash READ failure also leaves family rows, receipts
/// and coverage untouched.
#[test]
fn canonical_hash_error_writes_no_delta_receipt_or_coverage() {
    let (_dir, path, exchange_id) = seeded();
    snapshot_pool(&path, exchange_id, MANAGED_ONE, 90, &[150]);

    {
        let (fixture, _state) = FixtureDb::open_for_writes(&path).expect("reopen");
        let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
        let store = DbPoolSyncStore::new(&updater, exchange_id);
        let mut adapter = V4Adapter::new(pin(100), &[]);
        adapter.events = vec![V4Event::for_pool(1, 120, 95, 1)];
        adapter.hash_error = true;
        let mut coordinator =
            PoolSyncCoordinator::new(adapter, store, exchange_id, 16, &[MANAGED_ONE])
                .expect("coordinator");
        let error = coordinator.step().expect_err("the read failure surfaces");
        assert!(matches!(
            error,
            degenbot_pool_updater::CoordinatorError::Adapter(_)
        ));
    }
    assert_eq!(live_ticks(&path), vec![150], "no new delta row");
    assert_eq!(receipt_count(&path), 0, "no receipt");
    assert_eq!(synced_through(&path), Some(90), "coverage did not move");
}

/// B2-S1 at the door: a COVERAGE refusal inside the atomic door rolls the
/// chunk's family rows and receipts back with it. A coordinator run can no
/// longer produce this regression — a coordinate above the selected head is
/// classified as orphaned first (B4-C1) — so the door is exercised directly:
/// pool 1's delta and receipt commit in the same transaction as a coverage
/// advance for pool 2, which is snapshotted ahead of it.
#[test]
fn coverage_refusal_rolls_back_family_rows_and_receipts() {
    let (_dir, path, exchange_id) = seeded_two_pools();
    snapshot_pool(&path, exchange_id, MANAGED_ONE, 90, &[150]);
    force_snapshot_ahead(&path, exchange_id, MANAGED_TWO, 200);

    {
        let (fixture, _state) = FixtureDb::open_for_writes(&path).expect("reopen");
        let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
        let mut store = DbPoolSyncStore::new(&updater, exchange_id);
        let mut ticks: HashMap<i32, ApplyLiquidityAtTick> = HashMap::new();
        ticks.insert(
            120,
            ApplyLiquidityAtTick {
                liquidity_net: 500i128,
                liquidity_gross: alloy::primitives::U128::from(500u64),
                block: 95,
            },
        );
        let delta = LiquidityWriteSet {
            pool_id: 1,
            tick_spacing: 60,
            tick_data: ticks,
            drained_ticks: Vec::new(),
            drained_pool: false,
            last_event: Some(BlockLog {
                block: 95,
                log_index: 1,
            }),
        };
        let mut apply = |family: Option<&Connection>| -> Result<(), AdapterError> {
            apply_v4_delta(&delta, family)
        };
        let frontier_before = store.scan_frontier().expect("frontier");
        let frontier = ScanFrontierAdvance::rewind(pin(100), ScanFrontierOrigin::Windowed);
        let error = store
            .apply_events_atomically(
                &mut apply,
                &[(MANAGED_ONE, vec![EventPosition::new(95, 1)])],
                &CoverageAdvance::new(vec![MANAGED_ONE, MANAGED_TWO], pin(100), pin(100)),
                &[],
                Some(&frontier),
            )
            .expect_err("the coverage refusal surfaces");
        assert!(matches!(
            error,
            CoordinatorError::Store(degenbot_db::sync::PoolSyncError::CoverageRegression { .. })
        ));
        assert_eq!(
            store.scan_frontier().expect("frontier"),
            frontier_before,
            "the frontier stays unchanged with the rolled-back chunk"
        );
    }
    assert_eq!(live_ticks(&path), vec![150], "the delta was rolled back");
    assert_eq!(receipt_count(&path), 0, "the receipt was rolled back");
    assert_eq!(
        synced_through_of(&path, 1),
        Some(90),
        "pool 1 coverage did not move"
    );
    assert_eq!(
        synced_through_of(&path, 2),
        Some(200),
        "pool 2 coverage did not move"
    );
}

/// A refused family apply rolls its receipt and coverage back with it: the
/// decoded delta targets a managed pool that does not exist.
#[test]
fn a_refused_v4_delta_rolls_back_its_receipt_and_coverage() {
    let (_dir, path, exchange_id) = seeded();
    snapshot_pool(&path, exchange_id, MANAGED_ONE, 90, &[150]);

    {
        let (fixture, _state) = FixtureDb::open_for_writes(&path).expect("reopen");
        let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
        let store = DbPoolSyncStore::new(&updater, exchange_id);
        let mut adapter = V4Adapter::new(pin(100), &[]);
        let mut event = V4Event::for_pool(1, 120, 95, 1);
        event.delta_pool_id = 9_999;
        adapter.events = vec![event];
        let mut coordinator =
            PoolSyncCoordinator::new(adapter, store, exchange_id, 16, &[MANAGED_ONE])
                .expect("coordinator");
        let error = coordinator.step().expect_err("the delta refusal surfaces");
        assert!(matches!(
            error,
            degenbot_pool_updater::CoordinatorError::Adapter(_)
        ));
    }
    assert_eq!(live_ticks(&path), vec![150], "no delta row landed");
    assert_eq!(receipt_count(&path), 0, "no receipt landed");
    assert_eq!(synced_through(&path), Some(90), "coverage did not move");
}

/// RRR2AK: the scan frontier is part of the same atomic chunk. A frontier
/// refusal after the family delta, receipt and coverage writes roll all of
/// them back and leave the stored frontier unchanged.
#[test]
fn a_refused_frontier_update_rolls_back_family_receipt_and_coverage() {
    let (_dir, path, exchange_id) = seeded();
    snapshot_pool(&path, exchange_id, MANAGED_ONE, 90, &[150]);
    assert_eq!(synced_through(&path), Some(90));

    {
        let (fixture, _state) = FixtureDb::open_for_writes(&path).expect("reopen");
        let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
        let mut store = DbPoolSyncStore::new(&updater, exchange_id);
        let frontier_before = store.scan_frontier().expect("frontier");
        let mut ticks: HashMap<i32, ApplyLiquidityAtTick> = HashMap::new();
        ticks.insert(
            120,
            ApplyLiquidityAtTick {
                liquidity_net: 500i128,
                liquidity_gross: alloy::primitives::U128::from(500u64),
                block: 95,
            },
        );
        let delta = LiquidityWriteSet {
            pool_id: 1,
            tick_spacing: 60,
            tick_data: ticks,
            drained_ticks: Vec::new(),
            drained_pool: false,
            last_event: Some(BlockLog {
                block: 95,
                log_index: 1,
            }),
        };
        let mut apply = |family: Option<&Connection>| -> Result<(), AdapterError> {
            apply_v4_delta(&delta, family)
        };
        let frontier = ScanFrontierAdvance::advance(pin(80), ScanFrontierOrigin::Windowed);
        let error = store
            .apply_events_atomically(
                &mut apply,
                &[(MANAGED_ONE, vec![EventPosition::new(95, 1)])],
                &CoverageAdvance::new(vec![MANAGED_ONE], pin(100), pin(100)),
                &[],
                Some(&frontier),
            )
            .expect_err("the frontier regression surfaces last");
        assert!(matches!(
            error,
            CoordinatorError::Store(
                degenbot_db::sync::PoolSyncError::ScanFrontierRegression { .. }
            )
        ));
        assert_eq!(
            store.scan_frontier().expect("frontier"),
            frontier_before,
            "the frontier stays unchanged"
        );
    }
    assert_eq!(
        live_ticks(&path),
        vec![150],
        "the delta was rolled back with the frontier refusal"
    );
    assert_eq!(receipt_count(&path), 0, "the receipt was rolled back");
    assert_eq!(synced_through(&path), Some(90), "coverage did not move");
}

/// B4-C1 (and B4-C2 at the same seam): a committed coordinate ABOVE the
/// newly selected head is a rewind of the branch that wrote it. The pass
/// classifies it as orphaned without asking the adapter for a hash it cannot
/// answer, clears the abandoned branch's receipts, and resnapshots at the
/// lower fresh pin — instead of aborting the whole step or leaving a coverage
/// conflict for the next pass.
#[test]
fn a_coordinate_above_the_new_head_resnapshots_at_the_lower_pin() {
    let (_dir, path, exchange_id) = seeded();
    force_snapshot_ahead(&path, exchange_id, MANAGED_ONE, 150);
    seed_receipt(&path, exchange_id, MANAGED_ONE, EventPosition::new(152, 1));
    assert_eq!(synced_through(&path), Some(150));
    assert_eq!(receipt_count(&path), 1);

    {
        let (fixture, _state) = FixtureDb::open_for_writes(&path).expect("reopen");
        let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
        let store = DbPoolSyncStore::new(&updater, exchange_id);
        let mut coordinator = PoolSyncCoordinator::new(
            V4Adapter::new(pin(120), &[120, 180]),
            store,
            exchange_id,
            16,
            &[MANAGED_ONE],
        )
        .expect("coordinator");

        let report = coordinator
            .run_until_complete(4)
            .expect("the rewind recovers instead of aborting");

        assert!(report.is_complete_for(pin(120)));
        assert!(coordinator.trace().iter().any(|entry| matches!(
            entry,
            degenbot_pool_updater::CoordinatorTrace::PoolsMarkedResnapshotRequired {
                reason: degenbot_pool_updater::ResnapshotReason::OrphanedAboveHead,
                subjects,
            } if subjects == &vec![MANAGED_ONE]
        )));
    }
    assert_eq!(
        synced_through(&path),
        Some(120),
        "coverage restarts at the lower canonical pin"
    );
    let (state, block) = cursor_row(&path);
    assert_eq!(state, "ready");
    assert_eq!(block, Some(120), "the cursor names the lower pin");
    assert_eq!(
        receipt_count(&path),
        0,
        "the abandoned branch's receipt is gone"
    );
    assert_eq!(
        live_ticks(&path),
        vec![120, 180],
        "the map is restated at the lower pin"
    );
}

/// B4-C3: a newly discovered managed pool has NO `managed_pools` row, so the
/// db's registration door would refuse a registration issued before that row
/// exists. The creation row and the `Discovered` cursor are therefore ONE
/// commit: the event's apply writes the row through the transaction
/// connection and the same transaction registers the subject behind it. The
/// pool then snapshots at a fresh pin and reaches `Ready` with no
/// out-of-band pre-upsert anywhere in the test.
#[test]
fn a_discovered_pool_commits_its_family_row_and_its_cursor_together() {
    let (_dir, path, exchange_id) = seeded_two_pools();
    let discovered = PoolSubject::ManagedPool { id: 3 };
    // Pool 1 is snapshot-committed at 90; pool 2 is registered and still
    // pending. Pool 3 does not exist in the database at all.
    snapshot_pool(&path, exchange_id, MANAGED_ONE, 90, &[]);
    assert_eq!(managed_pool_rows(&path), vec![1, 2]);

    {
        let (fixture, _state) = FixtureDb::open_for_writes(&path).expect("reopen");
        let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
        let store = DbPoolSyncStore::new(&updater, exchange_id);
        let mut adapter = V4Adapter::new(pin(110), &[120, 180]);
        adapter.events = vec![V4Event::discovering(3, 120, 95, 1)];
        // One pool per batch, so pool 2 snapshots before pool 3 and the
        // discovered pool's `Pending` state is observable.
        let mut coordinator =
            PoolSyncCoordinator::new(adapter, store, exchange_id, 1, &[MANAGED_ONE, MANAGED_TWO])
                .expect("coordinator");

        coordinator
            .step()
            .expect("the Initialize creates and registers the new pool");

        let cursors = coordinator
            .store()
            .cursors_among(&[discovered])
            .expect("the new pool's cursor committed with its row");
        assert_eq!(cursors.len(), 1);
        assert_eq!(
            cursors[0].state(),
            degenbot_db::sync::PoolSyncState::Pending
        );
        assert_eq!(cursors[0].snapshot(), None);

        let report = coordinator
            .run_until_complete(6)
            .expect("the discovered pool completes");
        assert_eq!(report.incomplete_count(), 0);
        assert!(report.is_complete_for(pin(110)));
    }
    assert_eq!(managed_pool_rows(&path), vec![1, 2, 3]);
    let (state, block) = cursor_row_of(&path, 3);
    assert_eq!(state, "ready");
    assert_eq!(block, Some(110), "the discovered pool snapshotted at 110");
    assert_eq!(tick_rows(&path, 3), vec![120, 180]);
}
