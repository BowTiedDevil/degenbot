//! Offline end-to-end replay of the forward pool backfill over the committed
//! cassette (ADR-068 D5 injection, ADR-111 D1-D4).
//!
//! The committed cassette
//! (`tests/fixtures/cassettes/pool_update_chunk_26102622-26102626.json.zst` —
//! machine-emitted by `record_updater_cassette --kind pool` against the live
//! node, drift-gated) serves the SUPPORTED entry point
//! (`run_pool_backfill`) its whole surface for the pinned span through the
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

#![expect(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use common::forward;
use degenbot_db::fixture::FixtureDb;
use degenbot_db::sync::{CursorOrigin, Lifecycle, RecordOrigin, StopReason, TerminalDisposition};
use degenbot_pool_updater::{PoolBackfillError, PoolBackfillReport};
use degenbot_rpc::block_target::{BlockTargetError, DEFAULT_REORG_HORIZON};
use degenbot_rpc::cassette_replay::CassetteReplayTransport;
use degenbot_rpc::replay_surface::ReplayCapture;
use std::path::PathBuf;
use tempfile::TempDir;

/// The applied counts the authority states for this capture, asserted by every
/// arm that commits: the forward conversion moves no relational row.
fn applied_counts() -> (usize, usize) {
    let applied = forward::surface_capture()
        .pool_applied()
        .expect("the authority states the pool capture's applied counts");
    (applied.pools_written, applied.liquidity_applies)
}

/// The exchange's seeded `Forward` claim: the state no refusal may move.
fn seeded_claim(span_from: u64) -> (Option<i64>, Option<String>) {
    (
        Some(i64::try_from(span_from - 1).unwrap()),
        Some(CursorOrigin::Forward.as_str().to_string()),
    )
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
    fn run(&self) -> Result<PoolBackfillReport, PoolBackfillError> {
        let span = self.capture.span;
        forward::ForwardRun::to(
            self.chain_id,
            span.to_block,
            span.to_block - span.from_block + 1,
        )
        .run_on_fixture(&self.db, self.transport.as_alloy_provider().provider_arc())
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

    // The recorded pair states this window's own ceiling: the span end is
    // finalized and the tip sits one reorg horizon above it.
    let ceiling = forward::recorded_ceiling(&cassette);
    assert_eq!(
        ceiling.latest,
        span.to_block + DEFAULT_REORG_HORIZON,
        "the capture states the tip one reorg horizon above its end"
    );
    assert_eq!(
        ceiling.ceiling(),
        span.to_block,
        "the recorded ceiling is the window end, so the span's own numeric target is admissible"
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
            Some(CursorOrigin::Forward.as_str().to_string())
        ),
        "the chunk committed the numeric marker and the Forward origin together"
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
    assert_eq!(record.cursor_origin, Some(CursorOrigin::Forward));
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
        served.served, replay.capture.rpc.round_trips,
        "RPC round-trip count drifted — the run's surface added or removed a pass"
    );
    assert_eq!(
        served.response_bytes, replay.capture.rpc.response_bytes,
        "served response bytes drifted — the corpus's recorded answers changed shape"
    );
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
            .is_some_and(|method| method.served == 2),
        "the authoritative latest/finalized pair is the only height read: {:?}",
        served.per_method
    );
}

#[test]
fn a_restart_of_the_covered_span_is_a_no_op_that_reads_no_ceiling() {
    let replay = Replay::committed("restart.db");
    let span = replay.capture.span;
    replay.run().expect("the first run commits the span");
    let served = replay.transport.served_snapshot();
    let before_restart = replay.record();

    // The committed cursor roots the second run past the pin, so it commits
    // nothing, advances nothing, and serves NOTHING — the coverage judgment
    // precedes the chain binding and the ceiling read, and an all-covered run is
    // never admitted at all.
    let restart = replay
        .run()
        .expect("the restarted run must be a clean no-op");

    assert_eq!(restart.chunks_committed, 0, "nothing left to commit");
    assert_eq!(restart.total_pools_written, 0);
    assert_eq!(restart.outcome, StopReason::AlreadyAdvanced);
    assert_eq!(
        forward::cursor_row(&replay.path, replay.exchange_id).0,
        Some(i64::try_from(span.to_block).unwrap()),
        "the cursor did not move past the pin"
    );
    let after_restart = replay.transport.served_snapshot();
    assert_eq!(
        after_restart.requests - served.requests,
        0,
        "an already-covered numeric restart performs no post-acquisition ceiling read"
    );
    let after_restart_record = replay.record();
    assert_eq!(
        after_restart_record.record_version, before_restart.record_version,
        "an all-covered restart admits no run, so it writes no record"
    );
    assert_eq!(
        after_restart_record.stop_reason,
        Some(StopReason::TargetComplete),
        "the last admitted run's clean outcome stands"
    );
}

#[test]
fn the_default_target_resolves_the_recorded_ceiling_not_the_tip() {
    let cassette = forward::committed_cassette();
    let chain_id = i64::try_from(cassette.chain_id).unwrap();
    let span = forward::surface_capture().span;
    let transport = CassetteReplayTransport::new(cassette);
    let provider = transport.as_alloy_provider();

    let dir = TempDir::new().unwrap();
    let (path, exchange_id) =
        forward::seeded_db(dir.path(), chain_id, span.from_block, "default.db");
    let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();

    let report =
        forward::ForwardRun::to_the_default_target(chain_id, span.to_block - span.from_block + 1)
            .run_on_fixture(&db, provider.provider_arc())
            .expect("the default-target run must commit cleanly");

    assert_eq!(
        report.to_block, span.to_block,
        "the default target is min(finalized, latest - horizon), never the bare tip"
    );
    assert_eq!(report.outcome, StopReason::TargetComplete);
    assert_eq!(report.chunks_committed, 1);
    assert_eq!(
        forward::cursor_row(&path, exchange_id).0,
        Some(i64::try_from(span.to_block).unwrap()),
        "the default run advanced the cursor to the ceiling it resolved"
    );
    let served = transport.served_snapshot();
    assert_eq!(
        served
            .per_method
            .get("eth_blockNumber")
            .map_or(0, |m| m.served),
        0,
        "the default target never reads the bare tip"
    );
    assert_eq!(
        served
            .per_method
            .get("eth_getBlockByNumber")
            .map_or(0, |m| m.served),
        4,
        "the default request resolves its ceiling at the preview and re-observes the pair \
         authoritatively after acquisition, so neither read is skipped or tripled"
    );
}

#[test]
fn a_numeric_target_above_the_recorded_ceiling_is_refused_and_moves_nothing() {
    let cassette = forward::committed_cassette();
    let chain_id = i64::try_from(cassette.chain_id).unwrap();
    let span = forward::surface_capture().span;

    // The recorded pair mutated so the ceiling sits one block below the pin.
    let mutated = forward::with_ceiling_pair(&cassette, span.to_block - 1, span.to_block + 64);
    let transport = CassetteReplayTransport::new(mutated);
    let provider = transport.as_alloy_provider();

    let dir = TempDir::new().unwrap();
    let (path, exchange_id) = forward::seeded_db(dir.path(), chain_id, span.from_block, "above.db");
    let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();

    let error =
        forward::ForwardRun::to(chain_id, span.to_block, span.to_block - span.from_block + 1)
            .run_on_fixture(&db, provider.provider_arc())
            .expect_err("a target above the observed ceiling has no fallback");

    match error {
        PoolBackfillError::Target(BlockTargetError::TargetAboveAllowedCeiling {
            target,
            ceiling,
        }) => {
            assert_eq!(target, span.to_block);
            assert_eq!(
                ceiling,
                span.to_block - 1,
                "the ceiling is min(finalized, latest - horizon) over the recorded pair"
            );
        }
        other => panic!("an above-ceiling numeric target is a typed refusal, got {other:?}"),
    }

    assert_eq!(
        forward::scalar(
            &path,
            "SELECT COUNT(*) FROM pools WHERE chain = ?1",
            [chain_id]
        ),
        0,
        "a refused target writes no pool state"
    );
    assert_eq!(
        forward::cursor_row(&path, exchange_id),
        seeded_claim(span.from_block),
        "a refused target moves no exchange cursor"
    );
    let record = forward::run_record(&path, chain_id, exchange_id)
        .expect("the refused run records its disposition");
    assert_eq!(
        record.stop_reason,
        Some(StopReason::TargetAboveAllowedCeiling)
    );
    assert_eq!(
        record.disposition,
        TerminalDisposition::OperatorActionRequired,
        "the operator selects an eligible target; no administrative clear is needed"
    );
    assert_eq!(
        record.cursor,
        Some(i64::try_from(span.from_block - 1).unwrap()),
        "the registry mirror never advanced"
    );
    assert_eq!(
        transport
            .served_snapshot()
            .per_method
            .get("eth_getLogs")
            .map_or(0, |method| method.served),
        0,
        "the refusal lands before any chunk evidence is fetched"
    );
}

#[test]
fn an_unsupported_finalized_tag_refuses_a_default_run_with_a_diagnostic() {
    let cassette = forward::committed_cassette();
    let chain_id = i64::try_from(cassette.chain_id).unwrap();
    let span = forward::surface_capture().span;
    let mutated =
        forward::with_tag_response(&cassette, "finalized", forward::unsupported_tag_response());
    let transport = CassetteReplayTransport::new(mutated);
    let provider = transport.as_alloy_provider();

    let dir = TempDir::new().unwrap();
    let (path, exchange_id) =
        forward::seeded_db(dir.path(), chain_id, span.from_block, "unsupported.db");
    let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();

    let error =
        forward::ForwardRun::to_the_default_target(chain_id, span.to_block - span.from_block + 1)
            .run_on_fixture(&db, provider.provider_arc())
            .expect_err("a chain that cannot answer finalized refuses the default target");

    match error {
        PoolBackfillError::Target(BlockTargetError::FinalizedUnsupported(detail)) => {
            assert!(
                detail.contains("unknown block tag"),
                "the refusal carries the node's own message: {detail}"
            );
        }
        other => panic!("an unsupported finalized tag is typed, got {other:?}"),
    }

    assert_eq!(
        forward::cursor_row(&path, exchange_id),
        seeded_claim(span.from_block),
        "a preview refusal moves no cursor"
    );
    assert_eq!(
        transport
            .served_snapshot()
            .per_method
            .get("eth_getLogs")
            .map_or(0, |method| method.served),
        0,
        "the refusal precedes any fence or chunk evidence"
    );
    let record = forward::run_record(&path, chain_id, exchange_id)
        .expect("a run-less refusal still leaves its diagnostic");
    assert_eq!(record.stop_reason, Some(StopReason::FinalizedUnsupported));
    assert_eq!(
        record.origin,
        RecordOrigin::Diagnostic,
        "the refusal is a diagnostic, not a run"
    );
    assert_eq!(record.run_id, None, "no run was admitted");
    assert_eq!(
        record.disposition,
        TerminalDisposition::InterventionRequired
    );
}

#[test]
fn a_null_finalized_answer_refuses_a_numeric_run_after_acquisition() {
    let cassette = forward::committed_cassette();
    let chain_id = i64::try_from(cassette.chain_id).unwrap();
    let span = forward::surface_capture().span;
    let mutated = forward::with_tag_response(&cassette, "finalized", forward::null_response());
    let transport = CassetteReplayTransport::new(mutated);
    let provider = transport.as_alloy_provider();

    let dir = TempDir::new().unwrap();
    let (path, exchange_id) =
        forward::seeded_db(dir.path(), chain_id, span.from_block, "failed.db");
    let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();

    let error =
        forward::ForwardRun::to(chain_id, span.to_block, span.to_block - span.from_block + 1)
            .run_on_fixture(&db, provider.provider_arc())
            .expect_err("a null finalized answer is a failed observation, not a fallback");

    match error {
        PoolBackfillError::Target(BlockTargetError::FinalizedObservationFailed(detail)) => {
            assert!(
                detail.contains("returned no block"),
                "the refusal names the failed observation: {detail}"
            );
        }
        other => panic!("a null finalized answer is a typed refusal, got {other:?}"),
    }

    assert_eq!(
        forward::scalar(
            &path,
            "SELECT COUNT(*) FROM pools WHERE chain = ?1",
            [chain_id]
        ),
        0,
        "a failed ceiling observation writes no pool state"
    );
    assert_eq!(
        forward::cursor_row(&path, exchange_id),
        seeded_claim(span.from_block),
        "no exchange cursor moved"
    );
    let record = forward::run_record(&path, chain_id, exchange_id)
        .expect("the admitted run records its terminal outcome");
    assert_eq!(
        record.stop_reason,
        Some(StopReason::FinalizedObservationFailed)
    );
    assert_eq!(
        record.disposition,
        TerminalDisposition::Retryable,
        "a transport-shaped finalized failure is retried after the endpoint answers"
    );
    assert_eq!(
        record.origin,
        RecordOrigin::RunOwned,
        "the numeric request was admitted before its ceiling observation failed"
    );
    assert!(record.last_error.is_some(), "the failure is recorded");
    let served = transport.served_snapshot();
    assert_eq!(
        served
            .per_method
            .get("eth_chainId")
            .map_or(0, |method| method.served),
        1,
        "the run bound its chain once before the failed observation"
    );
    assert_eq!(
        served
            .per_method
            .get("eth_getLogs")
            .map_or(0, |method| method.served),
        0,
        "the failure precedes any chunk evidence"
    );
}
