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

use common::forward;
use degenbot_db::fixture::FixtureDb;
use degenbot_db::sync::{
    CursorOrigin, Lifecycle, ProjectionId, RecordedMode, RunRegistry, StopReason, StoppingPolicy,
    TerminalDisposition,
};
use degenbot_db::PoolUpdaterDb;
use degenbot_pool_updater::{run_pool_sync, NoProgress, PoolSyncError, PoolSyncSpec};
use degenbot_rpc::block_target::DEFAULT_REORG_HORIZON;
use degenbot_rpc::cassette_replay::CassetteReplayTransport;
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
                provider: self.transport.as_alloy_provider().provider_arc(),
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
        "backfill coordination: mode has an unknown value \"backfill\"",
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
