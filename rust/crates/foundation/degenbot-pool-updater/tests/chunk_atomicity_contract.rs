//! Contract artifact: divergent chunk -> full rollback -> clean retry, and the
//! typed capability's own refusals (`docs/architecture/chunk-atomicity.md`,
//! ADR-111 D3/D4, ADR-112 D5/D6).
//!
//! Three invariants, each stated over the SUPPORTED forward path
//! (`run_pool_backfill_on_db` and the typed `PoolBackfillWriter` /
//! `ProjectionWriterGuard` capability it drives):
//!
//! 1. **A divergent chunk rolls back completely.** The pre-commit on-chain-truth
//!    gate refuses the chunk BEFORE the chunk transaction opens, so no pool
//!    state, no liquidity state, no exchange cursor, and no registry cursor
//!    moves. A retry over clean truth then commits relational results IDENTICAL
//!    to the committed golden dump — the rollback left no partial state to
//!    duplicate, and the interference it recorded is cleared through the
//!    registry's own acknowledgement before the retry is admitted.
//! 2. **A competing scope fence refuses before any chain read.** The held
//!    `ProjectionWriterGuard` is the whole guard: the refused run serves no RPC
//!    at all and creates no partial run record, and the very same request
//!    commits once the fence is released.
//! 3. **The chunk commit is one typed transaction.** A marker moved behind the
//!    writer's back is `SyncError::CursorMoved` and an apply refusal keeps its
//!    own type as `BackfillCommitError::Apply` — in both cases every exchange
//!    and every registry mirror stays where the last commit left it.

#![expect(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use common::forward;
use degenbot_db::sync::{
    Acknowledge, BackfillCommitError, CursorOrigin, DeclaredClear, Lifecycle, Mode,
    PoolBackfillWriter, PoolChunkEvidence, PoolCursor, ProjectionId, ProjectionWriterGuard,
    RunRecord, RunRegistry, RunStart, StopReason, SyncError, TerminalDisposition,
};
use degenbot_db::{DegenbotDb, MaintenanceGuard};
use degenbot_pool_updater::{PoolBackfillError, RunError, POOL_BACKFILL_FAMILY};
use degenbot_rpc::cassette::{Cassette, CassetteResponse};
use degenbot_rpc::cassette_replay::CassetteReplayTransport;
use serde_json::Value;
use std::path::Path;
use tempfile::TempDir;

const CHAIN: i64 = 1;

/// The `ticks(int24)` selector — the gate's per-tick read.
const TICKS_SELECTOR: &str = "0xf30dba93";

/// The committed capture with ONE recorded verification answer replaced by a
/// one-ulp lie: the gate reads it back and diverges.
fn divergent_verification_cassette() -> Cassette {
    let cassette = forward::committed_cassette();
    let ticks_key = cassette
        .entries
        .keys()
        .find(|key| {
            let parsed: Value = serde_json::from_str(key).expect("a canonical ledger key");
            parsed[0].as_str() == Some("eth_call")
                && parsed[1][0]["input"]
                    .as_str()
                    .is_some_and(|input| input.starts_with(TICKS_SELECTOR))
        })
        .expect("the cassette records the gate's ticks() reads")
        .clone();
    forward::with_entry_response(&cassette, &ticks_key, |response| {
        let CassetteResponse::Success { result } = response else {
            panic!("the ticks() entry replays a success");
        };
        let hex = result.as_str().expect("hex result");
        assert_eq!(&hex[64..66], "4f", "corpus-pinned gross low byte");
        CassetteResponse::Success {
            result: Value::String(format!("{}e{}", &hex[..65], &hex[66..])),
        }
    })
}

/// The exchange's seeded `Forward` claim.
fn seeded_claim(span_from: u64) -> (Option<i64>, Option<String>) {
    (
        Some(i64::try_from(span_from - 1).unwrap()),
        Some(CursorOrigin::Forward.as_str().to_string()),
    )
}

/// The state a refused chunk must leave: no pool state, no liquidity state, the
/// seeded exchange claim, and a registry mirror that never advanced past the
/// acquisition's reading. Returns the record so the caller can clear it.
fn assert_nothing_advanced(
    path: &Path,
    chain_id: i64,
    exchange_id: i64,
    span_from: u64,
) -> RunRecord {
    assert_eq!(
        forward::scalar(
            path,
            "SELECT COUNT(*) FROM pools WHERE chain = ?1",
            [chain_id]
        ),
        0,
        "a refused chunk writes no pool state"
    );
    assert_eq!(
        forward::scalar(
            path,
            "SELECT COUNT(*) FROM liquidity_positions WHERE pool_id IN \
             (SELECT id FROM pools WHERE chain = ?1)",
            [chain_id]
        ),
        0,
        "a refused chunk writes no liquidity state"
    );
    assert_eq!(
        forward::cursor_row(path, exchange_id),
        seeded_claim(span_from),
        "a refused chunk moves no exchange cursor"
    );
    let record =
        forward::run_record(path, chain_id, exchange_id).expect("the run records its outcome");
    assert_eq!(
        record.cursor,
        Some(i64::try_from(span_from - 1).unwrap()),
        "a refused chunk moves no registry cursor"
    );
    assert_eq!(record.cursor_origin, Some(CursorOrigin::Forward));
    assert_eq!(record.lifecycle, Lifecycle::Failed);
    assert_eq!(
        record.disposition,
        TerminalDisposition::InterventionRequired
    );
    record
}

/// Clear an `InterventionRequired` record through the production path: an
/// acknowledgement under the maintenance fence. Without it, automatic restart
/// is refused (`SyncError::ClearRequired`).
fn clear_intervention(
    db: &DegenbotDb,
    path: &Path,
    chain_id: i64,
    exchange_id: i64,
    failed: &RunRecord,
) {
    let maintenance = MaintenanceGuard::acquire(path).expect("the maintenance fence is free");
    let projection =
        ProjectionId::pool_exchange(path, chain_id, exchange_id).expect("the scope's identity");
    let registry = RunRegistry::new(path).expect("the registry opens beside the database");
    let mut conn = db.lock();
    let cleared = registry
        .acknowledge(
            &mut conn,
            &maintenance,
            &projection,
            Acknowledge {
                expected_version: failed.record_version,
                reason: "replay the span over clean truth".to_string(),
                declared: DeclaredClear::ClearUpdater,
                now_ms: forward::RUN_NOW_MS,
            },
        )
        .expect("the operator's acknowledgement is admitted");
    assert!(cleared.clear_satisfied(), "the record is cleared");
}

#[test]
fn a_divergent_chunk_rolls_back_every_cursor_and_a_clean_retry_matches_the_golden() {
    let capture = forward::surface_capture();
    let committed = forward::committed_cassette();
    let chain_id = i64::try_from(committed.chain_id).unwrap();
    let span = capture.span;
    let chunk_size = span.to_block - span.from_block + 1;

    let dir = TempDir::new().unwrap();
    let (path, exchange_id) =
        forward::seeded_db(dir.path(), chain_id, span.from_block, "atomicity.db");
    let (db, _state) = DegenbotDb::open_for_writes(&path).unwrap();

    // ---- 1. The divergent chunk: refused, and every cursor stays put. ----
    let liar = CassetteReplayTransport::new(divergent_verification_cassette()).as_alloy_provider();
    let error = forward::ForwardRun::to(chain_id, span.to_block, chunk_size)
        .run(&db, liar.provider_arc())
        .expect_err("a lying chain answer MUST fail the gated chunk");
    let PoolBackfillError::Run(RunError::Verification {
        pool, divergences, ..
    }) = &error
    else {
        panic!("expected RunError::Verification, got {error:?}");
    };
    assert!(
        !divergences.is_empty(),
        "the divergence names the lie: {pool}"
    );

    let failed = assert_nothing_advanced(&path, chain_id, exchange_id, span.from_block);

    // ---- 2. The retry: cleared through the registry, then clean truth. ----
    clear_intervention(&db, &path, chain_id, exchange_id, &failed);

    let clean = CassetteReplayTransport::new(committed).as_alloy_provider();
    let retried = forward::ForwardRun::to(chain_id, span.to_block, chunk_size)
        .run(&db, clean.provider_arc())
        .expect("the retry over clean truth commits");
    let applied = capture
        .pool_applied()
        .expect("the authority states the pool capture's applied counts");
    assert_eq!(retried.total_pools_written, applied.pools_written);
    assert_eq!(retried.total_liquidity_applies, applied.liquidity_applies);
    assert_eq!(
        forward::cursor_row(&path, exchange_id),
        (
            Some(i64::try_from(span.to_block).unwrap()),
            Some(CursorOrigin::Forward.as_str().to_string())
        ),
        "the retry advanced the cursor to the span end"
    );

    // The retry's relational state IS the committed golden: identical rows, not
    // merely the same counts.
    assert_eq!(
        forward::dump_tables(&path),
        forward::committed_dump(),
        "the retry's relational results must be byte-identical to the golden dump"
    );

    let fk_violations = forward::scalar(&path, "SELECT COUNT(*) FROM pragma_foreign_key_check", []);
    assert_eq!(fk_violations, 0, "no orphaned FK rows survive the retry");
}

#[test]
fn a_competing_scope_fence_refuses_before_any_chain_read_and_records_no_partial_run() {
    let capture = forward::surface_capture();
    let cassette = forward::committed_cassette();
    let chain_id = i64::try_from(cassette.chain_id).unwrap();
    let span = capture.span;
    let chunk_size = span.to_block - span.from_block + 1;

    let dir = TempDir::new().unwrap();
    let (path, exchange_id) =
        forward::seeded_db(dir.path(), chain_id, span.from_block, "fenced.db");
    let (db, _state) = DegenbotDb::open_for_writes(&path).unwrap();
    let projection =
        ProjectionId::pool_exchange(&path, chain_id, exchange_id).expect("the scope's identity");
    let held_key = projection.key();
    let holder = ProjectionWriterGuard::acquire(&path, std::slice::from_ref(&projection))
        .expect("the competitor acquires first");

    let transport = CassetteReplayTransport::new(cassette);
    let error = forward::ForwardRun::to(chain_id, span.to_block, chunk_size)
        .run(&db, transport.as_alloy_provider().provider_arc())
        .expect_err("a held scope refuses the run");

    match error {
        PoolBackfillError::Sync(SyncError::MarketHeld {
            projection: refused,
            ..
        }) => {
            assert!(
                refused.contains(&held_key),
                "the refusal names the held scope: {refused}"
            );
        }
        other => panic!("a held scope is a typed coordination refusal, got {other:?}"),
    }
    assert_eq!(
        transport.served_snapshot().requests,
        0,
        "the fence refusal lands before any chain read"
    );
    assert_eq!(
        forward::scalar(
            &path,
            "SELECT COUNT(*) FROM pools WHERE chain = ?1",
            [chain_id]
        ),
        0,
        "the refused run writes no pool state"
    );
    assert_eq!(
        forward::cursor_row(&path, exchange_id),
        seeded_claim(span.from_block),
        "the refused run moves no cursor"
    );
    assert_eq!(
        forward::registry_rows(&path),
        0,
        "the refused run creates no partial run record"
    );

    // Releasing the fence admits the very same request.
    drop(holder);
    let committed = forward::ForwardRun::to(chain_id, span.to_block, chunk_size)
        .run(&db, transport.as_alloy_provider().provider_arc())
        .expect("the released scope admits the run");
    assert_eq!(committed.outcome, StopReason::TargetComplete);
    assert_eq!(
        forward::registry_rows(&path),
        1,
        "the admitted run records exactly one scoped outcome"
    );
}

/// The apply failure one test states: a type of its own, so the assertion can
/// only pass if the capability preserved it.
#[derive(Debug, PartialEq, Eq)]
struct ApplyRefusal;

impl std::fmt::Display for ApplyRefusal {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("the apply refused")
    }
}

/// A fresh v2 exchange stating a `Forward` marker at `marker`.
fn v2_exchange(path: &std::path::Path, marker: i64) -> (DegenbotDb, i64, ProjectionId) {
    let (db, _state) = DegenbotDb::open_for_writes(path).expect("the harness DB opens");
    let row = db
        .upsert_exchange(
            CHAIN,
            "uniswap_v2",
            alloy::primitives::Address::repeat_byte(0xf1),
            None,
        )
        .expect("the exchange row is writable");
    db.set_exchange_active(row.id, true)
        .expect("the exchange is active");
    {
        let conn = db.lock();
        conn.execute(
            "UPDATE exchanges SET last_update_block = ?1, cursor_origin = 'forward' WHERE id = ?2",
            rusqlite::params![marker, row.id],
        )
        .expect("the seed states the resume claim");
    }
    let projection =
        ProjectionId::pool_exchange(path, CHAIN, row.id).expect("the scope's identity");
    (db, row.id, projection)
}

fn run_start(target: &str) -> RunStart {
    RunStart {
        mode: Mode::Backfill,
        target_spec: Some(target.to_string()),
        family: Some(POOL_BACKFILL_FAMILY.to_string()),
        pending_action_resolved: false,
        now_ms: forward::RUN_NOW_MS,
    }
}

#[test]
fn the_chunk_commit_refuses_a_moved_marker_and_preserves_the_apply_refusal() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("typed-commit.db");
    let (db, exchange_id, projection) = v2_exchange(&path, 10);
    let registry = RunRegistry::new(&path).expect("the registry opens beside the database");

    let guard = ProjectionWriterGuard::acquire(&path, std::slice::from_ref(&projection))
        .expect("the scope is free");
    let mut writer = {
        let mut conn = db.lock();
        PoolBackfillWriter::acquire(&mut conn, &registry, guard, &run_start("20"))
            .expect("the run is admitted")
    };
    assert_eq!(
        writer.cursor(&projection).and_then(PoolCursor::height),
        Some(10),
        "the writer reads the authoritative marker at acquisition"
    );

    // A peer moves the row behind the writer's back: the chunk's expected
    // marker no longer continues.
    {
        let peer = rusqlite::Connection::open(&path).expect("the peer opens the same file");
        peer.execute(
            "UPDATE exchanges SET last_update_block = 12 WHERE id = ?1",
            rusqlite::params![exchange_id],
        )
        .expect("the peer moves the marker");
    }
    let refused = {
        let mut conn = db.lock();
        writer
            .chunk(PoolChunkEvidence::new(20).starting(projection.clone(), 11))
            .expect("the evidence names the held scope")
            .commit_with::<_, ApplyRefusal>(&mut conn, |_| Ok(()), forward::RUN_NOW_MS)
    };
    match refused {
        Err(BackfillCommitError::Sync(SyncError::CursorMoved(moved))) => {
            assert_eq!(moved.projection, projection.key());
            assert_eq!(moved.expected.height, Some(10));
            assert_eq!(moved.current.height, Some(12));
        }
        other => panic!("a moved marker is a typed coordination refusal, got {other:?}"),
    }
    assert_eq!(
        forward::scalar(&path, "SELECT COUNT(*) FROM pools", []),
        0,
        "the refused commit wrote no relational state"
    );
    assert_eq!(
        forward::cursor_row(&path, exchange_id).0,
        Some(12),
        "the peer's own write is the only one that landed"
    );
    let record: RunRecord = forward::run_record(&path, CHAIN, exchange_id).expect("one record");
    assert_eq!(
        record.cursor,
        Some(10),
        "the registry mirror still states the acquisition's reading"
    );

    // The peer's write restored, so the chunk this writer named is contiguous
    // again and the commit reaches the apply — the apply's own refusal keeps its
    // type, and rolls the chunk back.
    {
        let peer = rusqlite::Connection::open(&path).expect("the peer opens the same file");
        peer.execute(
            "UPDATE exchanges SET last_update_block = 10 WHERE id = ?1",
            rusqlite::params![exchange_id],
        )
        .expect("the peer restores the marker");
    }
    let apply_refused = {
        let mut conn = db.lock();
        writer
            .chunk(PoolChunkEvidence::new(20).starting(projection.clone(), 11))
            .expect("the chunk names the held scope")
            .commit_with(&mut conn, |_| Err(ApplyRefusal), forward::RUN_NOW_MS)
    };
    match apply_refused {
        Err(BackfillCommitError::Apply(ApplyRefusal)) => {}
        other => panic!("the capability preserves the apply's own failure type, got {other:?}"),
    }
    assert_eq!(
        forward::cursor_row(&path, exchange_id).0,
        Some(10),
        "a refused apply moves no cursor"
    );
    assert_eq!(
        forward::scalar(&path, "SELECT COUNT(*) FROM pools", []),
        0,
        "a refused apply leaves no relational state"
    );
}
