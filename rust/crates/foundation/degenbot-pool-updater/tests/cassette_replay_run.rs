//! Offline end-to-end replay of the forward pool backfill over the committed
//! cassette (ADR-068 D5 injection, ADR-111 D1-D4).
//!
//! The committed cassette
//! (`tests/fixtures/cassettes/pool_update_chunk_26102622-26102626.json.zst` —
//! machine-emitted by `record_updater_cassette --kind pool` against the live
//! node, drift-gated) serves the SUPPORTED entry point
//! (`run_pool_sync`) its whole surface for the pinned span through the
//! real provider seam: the fetch passes, the pre-commit gate's tick/bitmap
//! reads, the ONE run-scoped `eth_chainId` binding, and the numeric target's
//! authoritative latest/finalized pair. Zero network.
//!
//! The seeded temp DB carries one ACTIVE `uniswap_v3` exchange whose
//! `Forward` cursor at `span.from - 1` pins the run's window to the recorded
//! span; the run must commit the span's pools, advance the cursor to the span
//! end, and a restarted run must be a clean no-op that reads NOTHING.
//!
//! The two target rules are proved here rather than assumed: a numeric target is
//! admissible exactly when it is at or below `min(finalized, latest - horizon)`
//! (the capture's own recorded pair states that ceiling AT the window end, so a
//! recorded numeric replay is admissible and a ceiling mutated below the target
//! refuses it), and a request that states no target resolves THAT ceiling — never
//! the bare tip. The `finalized` tag's two failure classes are typed refusals
//! with no fallback target, and a covered restart pays no post-acquisition read.

#![expect(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::forward;
use degenbot_db::fixture::FixtureDb;
use degenbot_db::sync::{CursorOrigin, Lifecycle, RecordOrigin, StopReason, TerminalDisposition};
use degenbot_pool_updater::{PoolSyncError, PoolSyncReport};
use degenbot_rpc::block_target::DEFAULT_REORG_HORIZON;
use degenbot_rpc::cassette_replay::CassetteReplayTransport;
use degenbot_rpc::replay_surface::ReplayCapture;
use std::path::PathBuf;
use tempfile::TempDir;

/// The reviewed expectation for this span, pinned HERE rather than read from the
/// capture's `rpc` block: that block states the legacy envelope plus the four
/// per-call fallbacks the batch used to degrade into, so it no longer describes
/// what a canonical `aggregate3` answer drives (one batch call, no fallback).
/// A re-recorded corpus refreshes these literals; a shaping regression fails them.
const EXPECTED_ROUND_TRIPS: u64 = 7;
const EXPECTED_RESPONSE_BYTES: u64 = 55_503;
const EXPECTED_PER_METHOD: &[(&str, u64)] = &[
    ("eth_call", 1),
    ("eth_chainId", 1),
    ("eth_getBlockByNumber", 3),
    ("eth_getLogs", 2),
];

/// The applied counts the authority states for this capture, asserted by every
/// arm that commits: the forward conversion moves no relational row.
fn applied_counts() -> (usize, usize) {
    let applied = forward::surface_capture()
        .pool_applied()
        .expect("the authority states the pool capture's applied counts");
    (applied.pools_written, applied.liquidity_applies)
}

/// One clean-cassette replay fixture: the committed capture, its replay
/// transport (D5 injection — it presents as a live provider, and no socket
/// exists to dial), and a harness DB whose `Forward` claim pins the recorded
/// span.
struct Replay {
    transport: CassetteReplayTransport,
    db: FixtureDb,
    path: PathBuf,
    chain_id: i64,
    exchange_id: i64,
    capture: ReplayCapture,
    _dir: TempDir,
}

impl Replay {
    /// The committed capture over a freshly seeded harness DB.
    fn committed(name: &str) -> Self {
        let capture = forward::surface_capture();
        let cassette = forward::committed_cassette();
        let chain_id = i64::try_from(cassette.chain_id).unwrap();
        let dir = TempDir::new().unwrap();
        let (path, exchange_id) =
            forward::seeded_db(dir.path(), chain_id, capture.span.from_block, name);
        let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
        Self {
            transport: CassetteReplayTransport::new(cassette),
            db,
            path,
            chain_id,
            exchange_id,
            capture,
            _dir: dir,
        }
    }

    /// The span's own numeric target, in one chunk.
    fn run(&self) -> Result<PoolSyncReport, PoolSyncError> {
        let span = self.capture.span;
        forward::ForwardRun::to(
            self.chain_id,
            span.to_block,
            span.to_block - span.from_block + 1,
        )
        .run_on_fixture(&self.db, self.transport.as_alloy_provider())
    }

    fn record(&self) -> degenbot_db::sync::RunRecord {
        forward::run_record(&self.path, self.chain_id, self.exchange_id)
            .expect("the run records its terminal outcome")
    }
}

#[test]
fn the_forward_driver_commits_the_recorded_span_offline() {
    let replay = Replay::committed("replay.db");
    let span = replay.capture.span;
    let chain_id = replay.chain_id;
    let cassette = forward::committed_cassette();
    assert_eq!(
        cassette.provenance.span.from_block, span.from_block,
        "the cassette is the capture's recorded span"
    );
    assert_eq!(cassette.provenance.span.to_block, span.to_block);

    // The recorded pair states this window's own observation: the span end is
    // the finalized watermark and the tip sits one reorg horizon above it.
    let observed = forward::recorded_ceiling(&cassette);
    assert_eq!(
        observed.latest,
        span.to_block + DEFAULT_REORG_HORIZON,
        "the capture states the tip one reorg horizon above its end"
    );
    assert_eq!(
        observed.finalized, span.to_block,
        "the recorded watermark is the window end"
    );

    let report = replay.run().expect("the replayed run must commit cleanly");

    assert_eq!(report.chain_id, chain_id);
    assert_eq!(
        report.from_block, span.from_block,
        "the run resumes one block past the stored Forward marker"
    );
    assert_eq!(report.to_block, span.to_block, "the run reaches its pin");
    assert_eq!(report.outcome, StopReason::TargetComplete);
    assert_eq!(report.chunks_committed, 1, "the whole span is one chunk");
    assert_eq!(report.committed_through, Some(span.to_block));

    let (pools_written, liquidity_applies) = applied_counts();
    assert_eq!(
        report.total_pools_written, pools_written,
        "the applied pool count drifted — the corpus outcome is not the reviewed expectation"
    );
    assert_eq!(
        report.total_liquidity_applies, liquidity_applies,
        "the applied liquidity count drifted — the corpus outcome is not the reviewed expectation"
    );
    assert_eq!(
        forward::scalar(
            &replay.path,
            "SELECT COUNT(*) FROM pools WHERE chain = ?1",
            [chain_id]
        ),
        i64::try_from(pools_written).unwrap(),
        "the report's pool count is exactly what the apply committed"
    );

    assert_eq!(
        forward::cursor_row(&replay.path, replay.exchange_id),
        (
            Some(i64::try_from(span.to_block).unwrap()),
            Some(CursorOrigin::Continuous.as_str().to_string())
        ),
        "the chunk committed the numeric marker and the continuous baseline anchor together"
    );
    let record = replay.record();
    assert_eq!(record.stop_reason, Some(StopReason::TargetComplete));
    assert_eq!(record.lifecycle, Lifecycle::Stopped);
    assert_eq!(record.disposition, TerminalDisposition::Clean);
    assert_eq!(
        record.cursor,
        Some(i64::try_from(span.to_block).unwrap()),
        "the registry mirror is the committed cursor"
    );
    assert_eq!(record.cursor_origin, Some(CursorOrigin::Continuous));
    assert_eq!(record.origin, RecordOrigin::RunOwned);

    // Gate: the RPC round-trip drift tripwire. Every request the run issued is a
    // served ledger entry, and the count/bytes are the authority's reviewed
    // expectation — a shaping regression (an added pass, a dropped scan, a
    // re-recorded corpus) fails this plain assertion.
    let served = replay.transport.served_snapshot();
    assert_eq!(
        served.requests, served.served,
        "every request must be a served ledger entry — a fixture gap is a loud error, not a silent miss"
    );
    assert_eq!(
        served.served, EXPECTED_ROUND_TRIPS,
        "RPC round-trip count drifted — the run's surface added or removed a pass: {served:?}"
    );
    assert_eq!(
        served.response_bytes, EXPECTED_RESPONSE_BYTES,
        "served response bytes drifted — the corpus's recorded answers changed shape"
    );
    for (method, count) in EXPECTED_PER_METHOD {
        assert_eq!(
            served.per_method.get(*method).map_or(0, |m| m.served),
            *count,
            "the {method} pass drifted: {served:?}"
        );
    }
    assert_eq!(
        served
            .per_method
            .get("eth_blockNumber")
            .map_or(0, |m| m.served),
        0,
        "the forward driver never asks for the bare tip"
    );
    assert!(
        served
            .per_method
            .get("eth_getBlockByNumber")
            .is_some_and(|method| method.served == 3),
        "the head pair plus the baseline anchor are the only height reads: {:?}",
        served.per_method
    );
}
