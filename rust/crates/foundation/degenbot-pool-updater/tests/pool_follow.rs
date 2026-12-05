//! The pool family's follow phase: sync follows the head past the finalized
//! watermark, one evidence-backed frame per block, and a branch discontinuity rewinds
//! through the retained evidence and continues (ADR-111 D1/D2/D5/D6).
//!
//! Every arm replays a scripted cassette through the real provider seam: the committed
//! capture's recorded answer shapes, rekeyed to the followed blocks with empty log
//! answers, so the run pays its chain binding, its head/finalized pair, its per-block
//! headers, and its log fetches exactly as a live run does — no socket exists to dial.

#![expect(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use alloy::primitives::{keccak256, Address, B256};
use degenbot_db::fixture::FixtureDb;
use degenbot_db::sync::{
    CursorOrigin, DeclaredClear, Lifecycle, Mode, PoolChunkEvidence, PoolChunkWriter, ProjectionId,
    ProjectionWriterGuard, RunOutcome, RunRegistry, RunStart, StopReason, StoppingPolicy,
    TerminalDisposition,
};
use degenbot_db::PoolUpdaterDb;
use degenbot_pool_updater::{
    run_pool_sync, ChunkProgress, PoolSyncReport, PoolSyncSpec, ProgressSink,
};
use degenbot_rpc::cassette::{entry_digest, entry_key, Cassette, CassetteEntry, CassetteResponse};
use degenbot_rpc::cassette_replay::CassetteReplayTransport;
use serde_json::{json, Value};
use tempfile::TempDir;

use common::forward;

const CHAIN: i64 = 1;
const WATERMARK: u64 = 100;
const HEAD: u64 = 103;
/// The second exchange's factory: a distinct address on the same V3 family, so its
/// pool-created filter is the recorded one with its own address.
const SECOND_FACTORY: &str = "0x68b3465833fb72A70ecDF485E0e4C7bD8665Fc45";

fn hash_at(branch: u8, height: u64) -> B256 {
    keccak256(format!("pool-follow:{branch}:{height}"))
}

fn rendered(hash: B256) -> String {
    alloy::hex::encode_prefixed(hash)
}

/// One block header, built from the recorded capture's own shape.
fn header(cassette: &Cassette, height: u64, hash: B256, parent: B256) -> Value {
    let CassetteResponse::Success { result } = forward::tag_response(cassette, "latest") else {
        panic!("the recorded latest answer is a block");
    };
    let mut header = result;
    header["number"] = Value::String(format!("0x{height:x}"));
    header["hash"] = Value::String(rendered(hash));
    header["parentHash"] = Value::String(rendered(parent));
    header
}

fn insert(cassette: &mut Cassette, key: String, result: Value) {
    let response = CassetteResponse::Success { result };
    cassette.entries.insert(
        key,
        CassetteEntry {
            digest: entry_digest(&response),
            response,
        },
    );
}

/// The same entry under both spellings of a numeric block parameter: the canonical
/// form the ledger stores and the hex form the request states.
fn insert_block(
    cassette: &mut Cassette,
    method: &str,
    params_at: impl Fn(u64) -> Value,
    height: u64,
    result: &Value,
) {
    insert(
        cassette,
        entry_key(method, &params_at(height)),
        result.clone(),
    );
}

/// The committed capture with a scripted chain from `finalized` through `head`: one
/// branch hash per block, every followed block's header, and an empty answer for each
/// log filter the chunk loop asks for at that block.
///
/// The scripted chain keeps the tag answers and the per-block headers on ONE lineage,
/// so the baseline the run mints at the watermark is the parent the next followed block
/// names. `forked_at` replaces every block at or above that height with `branch`'s own
/// hashes — a reorg the retained frames below it survive.
fn scripted(finalized: u64, head: u64, forked_at: Option<(u64, u8)>) -> Cassette {
    let base = forward::committed_cassette();
    let mut cassette = base.clone();
    let recorded: Vec<(String, CassetteResponse)> = base
        .entries
        .iter()
        .map(|(key, entry)| (key.clone(), entry.response.clone()))
        .collect();
    let branch = 0_u8;
    let hash_of = |height: u64| match forked_at {
        Some((from, forked)) if height >= from => hash_at(forked, height),
        _ => hash_at(branch, height),
    };
    for (tag, height) in [("finalized", finalized), ("latest", head)] {
        let value = header(&base, height, hash_of(height), hash_of(height - 1));
        insert(&mut cassette, forward::tag_key(tag), value);
    }
    for height in finalized..=head {
        let header = header(&base, height, hash_of(height), hash_of(height - 1));
        insert_block(
            &mut cassette,
            "eth_getBlockByNumber",
            |height| json!([format!("{height}"), false]),
            height,
            &header,
        );
        insert(
            &mut cassette,
            entry_key(
                "eth_getBlockByNumber",
                &json!([format!("0x{height:x}"), false]),
            ),
            header,
        );
        for (key, response) in &recorded {
            let Ok(Value::Array(parts)) = serde_json::from_str::<Value>(key) else {
                continue;
            };
            let Some(Value::String(method)) = parts.first() else {
                continue;
            };
            if method != "eth_getLogs" {
                continue;
            }
            let Some(Value::Array(params)) = parts.get(1) else {
                continue;
            };
            let Some(Value::Object(filter)) = params.first() else {
                continue;
            };
            let mut filter = filter.clone();
            filter.insert(
                "fromBlock".to_string(),
                Value::String(format!("0x{height:x}")),
            );
            filter.insert(
                "toBlock".to_string(),
                Value::String(format!("0x{height:x}")),
            );
            insert(
                &mut cassette,
                entry_key(
                    "eth_getLogs",
                    &Value::Array(vec![Value::Object(filter.clone())]),
                ),
                json!([]),
            );
            let mut decimal = filter;
            decimal.insert("fromBlock".to_string(), Value::String(format!("{height}")));
            decimal.insert("toBlock".to_string(), Value::String(format!("{height}")));
            insert(
                &mut cassette,
                entry_key("eth_getLogs", &Value::Array(vec![Value::Object(decimal)])),
                json!([]),
            );
            let _ = response;
        }
    }
    cassette
}

/// A sink that stops the run once it has committed `blocks` blocks.
struct StopAfter {
    cancel: Arc<AtomicBool>,
    blocks: usize,
    seen: AtomicUsize,
}

impl ProgressSink for StopAfter {
    fn report_chunk(&self, progress: &ChunkProgress) {
        if !progress.committed {
            return;
        }
        if self.seen.fetch_add(1, Ordering::Relaxed) + 1 >= self.blocks {
            self.cancel.store(true, Ordering::Release);
        }
    }
}

struct Fixture {
    db: FixtureDb,
    path: std::path::PathBuf,
    exchange_id: i64,
    _dir: TempDir,
}

/// One exchange at the watermark's own marker: the catch-up owes nothing, so the run
/// mints its baseline there and follows from it.
fn fixture(dir: &TempDir, name: &str) -> Fixture {
    let (path, exchange_id) = forward::seeded_db(dir.path(), CHAIN, WATERMARK + 1, name);
    let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
    Fixture {
        db,
        path,
        exchange_id,
        _dir: TempDir::new().unwrap(),
    }
}

fn spec(
    cassette: Cassette,
    cancel: Arc<AtomicBool>,
    progress: Arc<dyn ProgressSink>,
) -> PoolSyncSpec {
    let _ = cassette;
    PoolSyncSpec {
        chain_id: CHAIN,
        stopping: StoppingPolicy::sync(),
        chunk_size: 10,
        max_block_range: 10_000,
        max_chunks: None,
        verify_all_interval: None,
        verify_all_at_completion: false,
        cancel,
        progress,
        provider: CassetteReplayTransport::new(cassette)
            .as_alloy_provider()
            .provider_arc(),
        now_ms: forward::RUN_NOW_MS,
        poll_ms: 10,
        checkpoint_cadence: 0,
    }
}

fn anchor(fixture: &Fixture) -> (Option<i64>, Option<String>, Option<String>) {
    let conn = forward::read_only(&fixture.path);
    conn.query_row(
        "SELECT last_update_block, last_update_block_hash, cursor_origin FROM exchanges \
         WHERE id = ?1",
        rusqlite::params![fixture.exchange_id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )
    .unwrap()
}

fn frames(fixture: &Fixture) -> Vec<i64> {
    let conn = forward::read_only(&fixture.path);
    let mut statement = conn
        .prepare(
            "SELECT block_number FROM pool_exchange_continuous_frames \
             WHERE exchange_id = ?1 ORDER BY block_number",
        )
        .unwrap();
    statement
        .query_map(rusqlite::params![fixture.exchange_id], |row| row.get(0))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
}

fn record(fixture: &Fixture) -> degenbot_db::sync::RunRecord {
    forward::run_record(&fixture.path, CHAIN, fixture.exchange_id)
        .expect("the run records its terminal outcome")
}

fn follow(
    fixture: &Fixture,
    cassette: Cassette,
    blocks: usize,
) -> Result<PoolSyncReport, degenbot_pool_updater::PoolSyncError> {
    let cancel = Arc::new(AtomicBool::new(false));
    let progress: Arc<dyn ProgressSink> = Arc::new(StopAfter {
        cancel: Arc::clone(&cancel),
        blocks,
        seen: AtomicUsize::new(0),
    });
    run_pool_sync(
        &PoolUpdaterDb::borrow_fixture(&fixture.db),
        spec(cassette, cancel, progress),
    )
}

/// The `RunStart` one supervisor restart states.
fn run_start(target: &str) -> RunStart {
    RunStart {
        mode: Mode::Continuous,
        target_spec: Some(target.to_string()),
        family: Some(degenbot_pool_updater::POOL_SYNC_FAMILY.to_string()),
        pending_action_resolved: false,
        now_ms: forward::RUN_NOW_MS,
    }
}

#[test]
fn a_restart_adopts_the_stored_marker_and_never_declares_the_pool_reset() {
    let dir = TempDir::new().unwrap();
    let fixture = fixture(&dir, "restart.db");
    let projection = ProjectionId::pool_exchange(&fixture.path, CHAIN, fixture.exchange_id)
        .expect("the scope's identity");
    {
        // The restored image's marker, and an anchor a pre-adoption writer stated at a
        // height the marker does not name.
        let conn = rusqlite::Connection::open(&fixture.path).unwrap();
        conn.execute(
            "UPDATE exchanges SET last_update_block_hash = ?1 WHERE id = ?2",
            rusqlite::params![rendered(hash_at(0, WATERMARK - 5)), fixture.exchange_id],
        )
        .expect("the restored image states an anchor");
    }

    // ── the supervision's first run: one catch-up chunk, then the run stops ──
    let handle = PoolUpdaterDb::borrow_fixture(&fixture.db);
    let registry = RunRegistry::new(&fixture.path).expect("the registry opens beside the database");
    let guard = ProjectionWriterGuard::acquire(&fixture.path, std::slice::from_ref(&projection))
        .expect("the scope is free");
    let mut writer = PoolChunkWriter::acquire(
        &handle,
        &registry,
        guard,
        &run_start(&WATERMARK.to_string()),
    )
    .expect("the restored marker is adopted at acquisition");
    writer
        .chunk(PoolChunkEvidence::new(WATERMARK + 1).starting(projection.clone(), WATERMARK + 1))
        .expect("the chunk continues the stored marker")
        .commit(|_apply| Ok(()), forward::RUN_NOW_MS)
        .expect("the catch-up chunk commits");
    writer
        .stop(
            RunOutcome {
                reason: StopReason::AnchorUnavailable,
                last_error: None,
            },
            forward::RUN_NOW_MS,
        )
        .expect("the run records its own stop");

    assert_eq!(
        anchor(&fixture),
        (
            Some(i64::try_from(WATERMARK + 1).unwrap()),
            None,
            Some(CursorOrigin::Continuous.as_str().to_string())
        ),
        "a unified run's own chunk states the origin it crossed, and no unproven anchor"
    );

    // ── the supervised restart ──
    let report = follow(&fixture, scripted(WATERMARK, HEAD, None), 2)
        .expect("the restart adopts the stored claim instead of refusing it");

    assert_eq!(report.outcome, StopReason::AdministrativeStop);
    assert_eq!(report.committed_through, Some(HEAD));
    assert_eq!(
        anchor(&fixture),
        (
            Some(i64::try_from(HEAD).unwrap()),
            Some(rendered(hash_at(0, HEAD))),
            Some(CursorOrigin::Continuous.as_str().to_string())
        ),
        "the restart states the followed branch's own anchor"
    );
    let record = record(&fixture);
    assert_ne!(
        record.stop_reason,
        Some(StopReason::ResetRequired),
        "an adopted marker never demands a reset"
    );
    assert_eq!(
        record
            .declared_clear()
            .expect("the record declares its clear"),
        DeclaredClear::ClearUpdater,
        "the pool reset is the clear for an unknown origin, never for a stored marker"
    );
    assert_eq!(record.disposition, TerminalDisposition::Clean);
}

#[test]
fn a_stored_forward_marker_beside_a_stale_anchor_adopts_at_its_marker() {
    let dir = TempDir::new().unwrap();
    let fixture = fixture(&dir, "adopt.db");
    {
        // The state a pre-adoption catch-up chunk left on the live image: the marker a
        // journal-free chunk advanced, and an anchor an earlier baseline stated below it.
        let conn = rusqlite::Connection::open(&fixture.path).unwrap();
        conn.execute(
            "UPDATE exchanges SET last_update_block_hash = ?1 WHERE id = ?2",
            rusqlite::params![rendered(hash_at(0, WATERMARK - 5)), fixture.exchange_id],
        )
        .expect("the stored claim carries a stale anchor");
    }

    let report = follow(&fixture, scripted(WATERMARK, HEAD, None), 3)
        .expect("the stored marker adopts through the canonical check at its own height");

    assert_eq!(report.outcome, StopReason::AdministrativeStop);
    assert_eq!(report.committed_through, Some(HEAD));
    assert_eq!(
        anchor(&fixture),
        (
            Some(i64::try_from(HEAD).unwrap()),
            Some(rendered(hash_at(0, HEAD))),
            Some(CursorOrigin::Continuous.as_str().to_string())
        ),
        "the adoption restates the marker's canonical anchor and the followed branch's own"
    );
    let record = record(&fixture);
    assert_ne!(
        record.stop_reason,
        Some(StopReason::ResetRequired),
        "a stored marker is adopted, never reset"
    );
    assert_eq!(
        record
            .declared_clear()
            .expect("the record declares its clear"),
        DeclaredClear::ClearUpdater,
        "the pool reset is the clear for an unadoptable origin, never for a stored marker"
    );
}

#[test]
fn a_sync_run_follows_live_blocks_past_the_watermark() {
    let dir = TempDir::new().unwrap();
    let fixture = fixture(&dir, "follow.db");

    let report =
        follow(&fixture, scripted(WATERMARK, HEAD, None), 3).expect("sync follows the head");

    assert_eq!(report.outcome, StopReason::AdministrativeStop);
    assert_eq!(report.chunks_committed, 3, "one frame per followed block");
    assert_eq!(report.committed_through, Some(HEAD));
    assert_eq!(
        frames(&fixture),
        vec![
            i64::try_from(WATERMARK + 1).unwrap(),
            i64::try_from(WATERMARK + 2).unwrap(),
            i64::try_from(HEAD).unwrap()
        ],
        "every followed block retains its frame"
    );
    assert_eq!(
        anchor(&fixture),
        (
            Some(i64::try_from(HEAD).unwrap()),
            Some(rendered(hash_at(0, HEAD))),
            Some(CursorOrigin::Continuous.as_str().to_string())
        ),
        "the anchor advances with the followed branch's own hash"
    );
}

#[test]
fn an_interrupt_mid_follow_is_the_one_clean_stop_and_never_owes_the_tail() {
    let dir = TempDir::new().unwrap();
    let fixture = fixture(&dir, "interrupt.db");

    let report =
        follow(&fixture, scripted(WATERMARK, HEAD, None), 1).expect("a cancelled follow is clean");

    assert_eq!(report.outcome, StopReason::AdministrativeStop);
    assert_eq!(report.chunks_committed, 1);
    let record = record(&fixture);
    assert_eq!(record.lifecycle, Lifecycle::Stopped);
    assert_eq!(record.stop_reason, Some(StopReason::AdministrativeStop));
    assert_eq!(record.disposition, TerminalDisposition::Clean);
    assert_ne!(
        record.stop_reason,
        Some(StopReason::FollowPhaseOwed),
        "sync follows the head, so it never owes the tail"
    );
}

#[test]
fn a_branch_discontinuity_rewinds_the_loop_and_continues_without_a_reset() {
    let dir = TempDir::new().unwrap();
    let fixture = fixture(&dir, "reorg.db");

    // The committed tail: three followed blocks on the first branch.
    let first =
        follow(&fixture, scripted(WATERMARK, HEAD, None), 3).expect("the first run follows");
    assert_eq!(first.committed_through, Some(HEAD));
    assert_eq!(
        anchor(&fixture).1,
        Some(rendered(hash_at(0, HEAD))),
        "the first branch's own hash"
    );

    // The chain replaced every block above the watermark: the run meets a parent that
    // is not the anchor it holds, rewinds through the retained evidence to the
    // baseline's own anchor, and follows the replacement branch.
    let head = HEAD + 2;
    let report = follow(
        &fixture,
        scripted(WATERMARK, head, Some((WATERMARK + 1, 1))),
        5,
    )
    .expect("a discontinuity recovers through the retained evidence, not a reset");

    assert_eq!(report.outcome, StopReason::AdministrativeStop);
    assert_eq!(report.committed_through, Some(head));
    assert_eq!(
        anchor(&fixture),
        (
            Some(i64::try_from(head).unwrap()),
            Some(rendered(hash_at(1, head))),
            Some(CursorOrigin::Continuous.as_str().to_string())
        ),
        "the anchor states the replacement branch's own hash"
    );
    assert_eq!(
        frames(&fixture),
        ((WATERMARK + 1)..=head)
            .map(|height| i64::try_from(height).unwrap())
            .collect::<Vec<_>>(),
        "the abandoned branch's frames are gone and the replacement's are retained"
    );
    let record = record(&fixture);
    assert_ne!(
        record.stop_reason,
        Some(StopReason::ResetRequired),
        "the rewind never asks for the reset door"
    );
    assert_eq!(record.disposition, TerminalDisposition::Clean);
}

#[test]
fn a_follow_pass_captures_its_checkpoint_on_the_cadence() {
    let dir = TempDir::new().unwrap();
    let fixture = fixture(&dir, "cadence.db");
    let cancel = Arc::new(AtomicBool::new(false));
    let progress: Arc<dyn ProgressSink> = Arc::new(StopAfter {
        cancel: Arc::clone(&cancel),
        blocks: 2,
        seen: AtomicUsize::new(0),
    });
    let mut spec = spec(scripted(WATERMARK, HEAD, None), cancel, progress);
    spec.checkpoint_cadence = 2;

    run_pool_sync(&PoolUpdaterDb::borrow_fixture(&fixture.db), spec)
        .expect("a sync run captures its checkpoints");

    let conn = forward::read_only(&fixture.path);
    let mut statement = conn
        .prepare(
            "SELECT block_number FROM pool_exchange_continuous_checkpoints \
             WHERE exchange_id = ?1 ORDER BY block_number",
        )
        .unwrap();
    let checkpoints: Vec<i64> = statement
        .query_map(rusqlite::params![fixture.exchange_id], |row| row.get(0))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(
        checkpoints,
        vec![
            i64::try_from(WATERMARK).unwrap(),
            i64::try_from(WATERMARK + 2).unwrap()
        ],
        "the baseline's checkpoint, then the cadence's"
    );
}

/// A second ACTIVE exchange beside the seeded one: the same V3 family at its own
/// factory, at the watermark's predecessor, so the run owes the watermark itself and
/// reaches the follow boundary with every scope held.
fn two_exchange_fixture(dir: &TempDir, name: &str) -> (Fixture, i64) {
    let (path, first) = forward::seeded_db(dir.path(), CHAIN, WATERMARK, name);
    let second = {
        let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let factory: Address = SECOND_FACTORY.parse().expect("the second factory parses");
        let row = db
            .upsert_exchange(CHAIN, "sushiswap_v3", factory, None)
            .expect("the second exchange row is writable");
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute(
            "UPDATE exchanges SET active = 1, last_update_block = ?1, cursor_origin = 'forward' \
             WHERE id = ?2",
            rusqlite::params![i64::try_from(WATERMARK - 1).unwrap(), row.id],
        )
        .expect("the seed states the resume claim");
        row.id
    };
    let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
    (
        Fixture {
            db,
            path,
            exchange_id: first,
            _dir: TempDir::new().unwrap(),
        },
        second,
    )
}

/// The same scripted chain with every address-filtered log request recorded again
/// for a second factory: the pool-created filter is the recorded one with its own
/// address, so a second scope's fetch pays an answer the capture already shaped.
fn for_factory(mut cassette: Cassette, factory: Address) -> Cassette {
    let rendered = alloy::hex::encode_prefixed(factory);
    let copies: Vec<(String, CassetteEntry)> = cassette
        .entries
        .iter()
        .filter_map(|(key, entry)| {
            let Value::Array(parts) = serde_json::from_str::<Value>(key).ok()? else {
                return None;
            };
            if parts.first().and_then(Value::as_str) != Some("eth_getLogs") {
                return None;
            }
            let Value::Array(params) = parts.get(1)? else {
                return None;
            };
            let Value::Object(filter) = params.first()? else {
                return None;
            };
            filter.get("address")?;
            let mut filter = filter.clone();
            filter.insert("address".to_string(), Value::String(rendered.clone()));
            Some((
                entry_key("eth_getLogs", &Value::Array(vec![Value::Object(filter)])),
                entry.clone(),
            ))
        })
        .collect();
    for (key, entry) in copies {
        cassette.entries.insert(key, entry);
    }
    cassette
}

/// The lifecycles every held scope's record states at each committed chunk's
/// boundary: the operator's status view, sampled while the run is live. A record
/// read after the run only states its terminal lifecycle, so the transition itself
/// is only observable at the chunk boundary.
struct WatchLifecycles {
    path: std::path::PathBuf,
    exchange_ids: Vec<i64>,
    seen: Mutex<Vec<(u64, Vec<Lifecycle>)>>,
    cancel: Arc<AtomicBool>,
    blocks: usize,
    committed: AtomicUsize,
}

impl ProgressSink for WatchLifecycles {
    fn report_chunk(&self, progress: &ChunkProgress) {
        if !progress.committed {
            return;
        }
        let lifecycles = self
            .exchange_ids
            .iter()
            .map(|exchange_id| {
                forward::run_record(&self.path, CHAIN, *exchange_id)
                    .expect("the scope's run record")
                    .lifecycle
            })
            .collect();
        self.seen
            .lock()
            .expect("the observation lock")
            .push((progress.chunk_end, lifecycles));
        if self.committed.fetch_add(1, Ordering::Relaxed) + 1 >= self.blocks {
            self.cancel.store(true, Ordering::Release);
        }
    }
}

#[test]
fn a_multi_exchange_sync_run_passes_catch_up_into_following() {
    let dir = TempDir::new().unwrap();
    let (fixture, second) = two_exchange_fixture(&dir, "boundary.db");
    let cancel = Arc::new(AtomicBool::new(false));
    let sink = Arc::new(WatchLifecycles {
        path: fixture.path.clone(),
        exchange_ids: vec![fixture.exchange_id, second],
        seen: Mutex::new(Vec::new()),
        cancel: Arc::clone(&cancel),
        blocks: 4,
        committed: AtomicUsize::new(0),
    });
    let progress: Arc<dyn ProgressSink> = sink.clone();
    let factory: Address = SECOND_FACTORY.parse().unwrap();

    let report = run_pool_sync(
        &PoolUpdaterDb::borrow_fixture(&fixture.db),
        spec(
            for_factory(scripted(WATERMARK, HEAD, None), factory),
            cancel,
            progress,
        ),
    )
    .expect("a run that holds every scope passes catch-up into follow");

    assert_eq!(report.outcome, StopReason::AdministrativeStop);
    assert_eq!(
        report.chunks_committed, 4,
        "the watermark's own chunk, then one per followed block"
    );
    assert_eq!(report.committed_through, Some(HEAD));
    for exchange_id in [fixture.exchange_id, second] {
        let conn = forward::read_only(&fixture.path);
        let row: (Option<i64>, Option<String>, Option<String>) = conn
            .query_row(
                "SELECT last_update_block, last_update_block_hash, cursor_origin FROM exchanges \
                 WHERE id = ?1",
                rusqlite::params![exchange_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(
            row,
            (
                Some(i64::try_from(HEAD).unwrap()),
                Some(rendered(hash_at(0, HEAD))),
                Some(CursorOrigin::Continuous.as_str().to_string())
            ),
            "every held scope states the followed branch's own anchor"
        );
        let mut statement = conn
            .prepare(
                "SELECT block_number FROM pool_exchange_continuous_frames \
                 WHERE exchange_id = ?1 ORDER BY block_number",
            )
            .unwrap();
        let frames: Vec<i64> = statement
            .query_map(rusqlite::params![exchange_id], |row| row.get(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(
            frames,
            ((WATERMARK + 1)..=HEAD)
                .map(|height| i64::try_from(height).unwrap())
                .collect::<Vec<_>>(),
            "every held scope retains every followed block's frame"
        );
        let record =
            forward::run_record(&fixture.path, CHAIN, exchange_id).expect("the scope's run record");
        assert_eq!(record.lifecycle, Lifecycle::Stopped);
        assert_eq!(record.stop_reason, Some(StopReason::AdministrativeStop));
        assert_eq!(record.disposition, TerminalDisposition::Clean);
    }
    let seen = sink.seen.lock().expect("the observation lock").clone();
    let expected: Vec<(u64, Vec<Lifecycle>)> = vec![
        (
            WATERMARK,
            vec![Lifecycle::CatchingUp, Lifecycle::CatchingUp],
        ),
        (
            WATERMARK + 1,
            vec![Lifecycle::Following, Lifecycle::Following],
        ),
        (
            WATERMARK + 2,
            vec![Lifecycle::Following, Lifecycle::Following],
        ),
        (HEAD, vec![Lifecycle::Following, Lifecycle::Following]),
    ];
    assert_eq!(
        seen, expected,
        "the catch-up's own chunk is catching up and the follow boundary places every \
         held scope in following"
    );
}
