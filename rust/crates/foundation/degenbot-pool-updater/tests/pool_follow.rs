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
use std::sync::Arc;

use alloy::primitives::{keccak256, B256};
use degenbot_db::fixture::FixtureDb;
use degenbot_db::sync::{CursorOrigin, Lifecycle, StopReason, StoppingPolicy, TerminalDisposition};
use degenbot_db::PoolUpdaterDb;
use degenbot_pool_updater::{
    run_pool_sync, ChunkProgress, PoolBackfillReport, PoolSyncSpec, ProgressSink,
};
use degenbot_rpc::cassette::{entry_digest, entry_key, Cassette, CassetteEntry, CassetteResponse};
use degenbot_rpc::cassette_replay::CassetteReplayTransport;
use serde_json::{json, Value};
use tempfile::TempDir;

use common::forward;

const CHAIN: i64 = 1;
const WATERMARK: u64 = 100;
const HEAD: u64 = 103;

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
) -> Result<PoolBackfillReport, degenbot_pool_updater::PoolBackfillError> {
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
