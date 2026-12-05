//! The Aave updater's write handle is the run's only write authority: production
//! opens it, the `sql-ledger` lane borrows the capture suite's instrumented
//! handle, and the runner reads its market through the handle it is given.
//!
//! These are the shape tests beside the replay suites' behavioral ones: a
//! writer-owned handle reads the file it wrote and the runner refuses a market
//! that file does not carry, and a fixture borrow reads through the armed
//! statement ledger (the same connection a capture's SQL record comes from).

#![expect(clippy::expect_used, clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use degenbot_aave::updater::{run_aave_sync, AaveSyncSpec, NoProgress, RunError, VerifyPolicy};
use degenbot_db::fixture::FixtureDb;
use degenbot_db::sql_ledger::LedgerDb;
use degenbot_db::sync::{EvidenceLimits, StoppingPolicy};
use degenbot_db::AaveUpdaterDb;
use degenbot_rpc::cassette::{Cassette, CassetteProvenance, CassetteSpan};
use degenbot_rpc::cassette_replay::CassetteReplayTransport;
use degenbot_rpc::observation::AlloyObservationProvider;
use degenbot_rpc::provider::AlloyProvider;
use tempfile::TempDir;

const CHAIN_ID: i64 = 1;
const MARKET_ID: i64 = 7;

fn seed_market(path: &std::path::Path, market_id: i64) {
    let (db, _state) = FixtureDb::open_for_writes(path).expect("the fixture database opens");
    db.lock()
        .execute(
            "INSERT INTO aave_v3_markets \
             (id, chain_id, name, active, last_update_block, cursor_origin) \
             VALUES (?1, ?2, 'market', 1, NULL, 'cold_boot')",
            rusqlite::params![market_id, CHAIN_ID],
        )
        .expect("the fixture market is writable");
}

/// A capture with no recorded answers: a run that reaches the wire against it
/// is a loud miss, which is how this test proves the refusal happens before any
/// chain read.
fn empty_cassette() -> Cassette {
    Cassette {
        schema: degenbot_rpc::cassette::CASSETTE_SCHEMA_V1.to_string(),
        chain_id: u64::try_from(CHAIN_ID).expect("the fixture chain fits u64"),
        provenance: CassetteProvenance {
            source: "fixture".to_string(),
            recorded_at: "1970-01-01T00:00:00Z".to_string(),
            span: CassetteSpan {
                from_block: 0,
                to_block: 0,
            },
        },
        entries: BTreeMap::new(),
    }
}

fn spec(
    market_id: i64,
    provider: Arc<dyn alloy::providers::Provider<alloy::network::Ethereum>>,
) -> AaveSyncSpec {
    let provider = AlloyProvider::from_provider(provider);
    AaveSyncSpec {
        chain_id: CHAIN_ID,
        market_id,
        stopping: StoppingPolicy::update_at(1),
        observe: Arc::new(AlloyObservationProvider::new(provider.clone())),
        poll: degenbot_aave::updater::PollPolicy::production(),
        cadence: degenbot_aave::updater::CheckpointCadence::every(32)
            .unwrap_or_else(|_| unreachable!("32 is non-zero")),
        limits: EvidenceLimits::DEFAULT,
        chunk_size: 1,
        max_block_range: 10_000,
        max_chunks: None,
        verify: VerifyPolicy::default(),
        cancel: Arc::new(AtomicBool::new(false)),
        progress: Arc::new(NoProgress),
        provider,
        now_ms: 1_000,
    }
}

fn offline_provider() -> Arc<dyn alloy::providers::Provider<alloy::network::Ethereum>> {
    CassetteReplayTransport::new(empty_cassette())
        .as_alloy_provider()
        .provider_arc()
}

#[test]
fn the_runner_reads_its_market_through_the_handle_it_is_given() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("updater.db");
    seed_market(&path, MARKET_ID);

    let (handle, _state) = AaveUpdaterDb::open(&path).expect("the updater handle opens");
    assert_eq!(
        handle
            .fetch_aave_market_row(MARKET_ID)
            .expect("the handle reads its own file")
            .expect("the seeded market row")
            .id,
        MARKET_ID
    );

    let error = run_aave_sync(&handle, spec(MARKET_ID + 1, offline_provider()))
        .expect_err("a market the file does not carry is refused");
    assert!(
        matches!(
            error,
            degenbot_aave::updater::ContinuousSyncError::Run {
                error: RunError::MarketNotFound(missing),
                ..
            } if missing == MARKET_ID + 1
        ),
        "the run's market read is the handle's, got {error:?}"
    );
}

/// The fixture borrow is the capture suite's shape: the handle's statements run
/// on the ledger's instrumented connection, so a recorded cassette holds the
/// SQL the run issues.
#[test]
fn a_fixture_borrow_reads_through_the_armed_statement_ledger() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("capture.db");
    seed_market(&path, MARKET_ID);

    let (ledger, _state) = LedgerDb::open_for_writes(&path).expect("the ledger opens");
    let handle = AaveUpdaterDb::borrow_fixture(ledger.db());

    assert_eq!(
        handle.main_database_file(),
        Some(path.canonicalize().unwrap().as_path()),
        "the borrowed handle names the file the ledger armed"
    );
    assert_eq!(
        handle
            .fetch_aave_market_row(MARKET_ID)
            .expect("the borrowed handle reads")
            .expect("the seeded market row")
            .id,
        MARKET_ID
    );

    let recorded = ledger.records().expect("the capture session is armed");
    assert!(
        recorded
            .iter()
            .any(|record| record.normalized_sql.contains("aave_v3_markets")),
        "the handle's read is the ledger's record: {recorded:?}"
    );

    let error = run_aave_sync(&handle, spec(MARKET_ID + 1, offline_provider()))
        .expect_err("a market the file does not carry is refused");
    assert!(
        matches!(
            error,
            degenbot_aave::updater::ContinuousSyncError::Run {
                error: RunError::MarketNotFound(_),
                ..
            }
        ),
        "got {error:?}"
    );
}
