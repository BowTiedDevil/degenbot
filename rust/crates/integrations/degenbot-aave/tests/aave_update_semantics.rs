//! The unified engine's update semantics, pinned on a committed corpus.
//!
//! The card's core contract: `update` is `sync` with a stopping policy, so a
//! bounded catch-up from a stored cursor BELOW its target advances that cursor
//! to the target AND reports the chunks it committed. The report is the one
//! surface every host renders (console, `PyO3`, recorder, bench, soak), so a
//! catch-up's work must be visible there and not only in the follow loop's
//! tally — a run that commits and then classifies itself as a no-op reports
//! nothing while the cursor moves.

#![expect(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use degenbot_aave::updater::{
    run_aave_sync, AaveChunkProgress, AaveSyncSpec, CheckpointCadence, PollPolicy, ProgressSink,
    VerifyPolicy,
};
use degenbot_db::fixture::FixtureDb;
use degenbot_db::sql_ledger::restore_aave_seed_json;
use degenbot_db::sync::{EvidenceLimits, StopReason, StoppingPolicy};
use degenbot_rpc::cassette::{read_artifact, verify_cassette_bytes, Cassette};
use degenbot_rpc::cassette_replay::CassetteReplayTransport;
use degenbot_rpc::observation::AlloyObservationProvider;
use degenbot_rpc::replay_surface::{ReplayCapture, ReplaySurface};
use tempfile::TempDir;

mod common;
use common::forward;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../..")
}

const CAPTURE_ID: &str = "aave_gho_first_mint_17699253";
const SEED_GOLDEN: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../../../tests/fixtures/cassettes/aave_gho_first_mint_17699253.seed.json"
);
const BLOCK: u64 = 17_699_253;
const PARENT: u64 = 17_699_252;

fn surface_capture() -> ReplayCapture {
    ReplaySurface::load_committed(&repo_root())
        .expect("the committed replay-surface authority must load")
        .capture(CAPTURE_ID)
        .unwrap_or_else(|error| panic!("the authority governs capture {CAPTURE_ID}: {error}"))
        .clone()
}

fn capture_cassette(capture: &ReplayCapture) -> Cassette {
    let path = repo_root().join(&capture.cassette);
    let bytes = read_artifact(&path)
        .unwrap_or_else(|e| panic!("capture {}: cassette {}: {e}", capture.id, path.display()));
    verify_cassette_bytes(&bytes).expect("the committed cassette must pass the drift gate");
    Cassette::from_json_bytes(&bytes).unwrap()
}

fn restored_seed_db(seed_path: &str, dir: &Path, file_name: &str) -> (PathBuf, i64) {
    let seed = std::fs::read_to_string(seed_path)
        .unwrap_or_else(|e| panic!("the committed seed {seed_path} must exist: {e}"));
    let path = dir.join(file_name);
    let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
    let market_id = {
        {
            let conn = db.lock();
            restore_aave_seed_json(&conn, &seed)
                .expect("the committed seed restores through the case-preserving codec");
        }
        let markets = db.fetch_active_aave_markets().unwrap();
        let [market] = markets.as_slice() else {
            panic!(
                "the committed seed carries one active market, got {}",
                markets.len()
            );
        };
        market.id
    };
    (path, market_id)
}

#[derive(Default)]
struct ProgressCollector {
    chunks: Mutex<Vec<AaveChunkProgress>>,
}

impl ProgressSink for ProgressCollector {
    fn report_chunk(&self, progress: &AaveChunkProgress) {
        self.chunks.lock().unwrap().push(progress.clone());
    }
}

#[test]
fn an_update_from_a_stored_cursor_advances_the_span_and_reports_its_chunks() {
    let capture = surface_capture();
    let cassette = capture_cassette(&capture);
    let chain_id = i64::try_from(cassette.chain_id).unwrap();
    let dir = TempDir::new().unwrap();
    let (path, market_id) = restored_seed_db(SEED_GOLDEN, dir.path(), "advance.db");
    {
        let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
        forward::point_market_forward(&db, market_id, &cassette, PARENT);
    }
    let transport = CassetteReplayTransport::new(cassette);
    let provider = transport.as_alloy_provider();
    let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();

    let report = run_aave_sync(
        &degenbot_db::AaveUpdaterDb::borrow_fixture(&db),
        AaveSyncSpec {
            chain_id,
            market_id,
            stopping: StoppingPolicy::update_at(BLOCK),
            observe: Arc::new(AlloyObservationProvider::with_clock(
                provider.clone(),
                1_000,
            )),
            provider,
            cancel: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            poll: PollPolicy::production(),
            chunk_size: BLOCK - PARENT,
            max_block_range: 10_000,
            max_chunks: None,
            cadence: CheckpointCadence::every(32)
                .unwrap_or_else(|_| unreachable!("32 is non-zero")),
            limits: EvidenceLimits::DEFAULT,
            verify: VerifyPolicy::default(),
            progress: Arc::new(ProgressCollector::default()),
            now_ms: 1_000,
        },
    )
    .expect("the bounded catch-up reaches its target");

    assert_eq!(report.outcome, StopReason::TargetComplete);
    assert_eq!(
        report.to_block,
        Some(BLOCK),
        "the run stops at the block its policy names"
    );
    assert_eq!(
        report.chunks_committed, 1,
        "the catch-up's committed chunk is reported, not only followed blocks"
    );
    assert_eq!(
        report.total_events_applied,
        capture
            .aave_applied()
            .expect("the authority states the applied events")
            .events_applied,
        "the reported events are the chunk the corpus applied"
    );

    let (number, hash): (Option<i64>, Option<String>) = {
        let conn = db.lock();
        conn.query_row(
            "SELECT last_update_block, last_update_block_hash FROM aave_v3_markets WHERE id = ?1",
            [market_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("the market row is readable")
    };
    assert_eq!(
        number,
        Some(i64::try_from(BLOCK).unwrap()),
        "the durable cursor advanced from the stored parent to the target"
    );
    assert!(
        hash.is_some(),
        "the committed cursor carries its hash-bearing baseline anchor"
    );
}
