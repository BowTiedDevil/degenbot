//! Acceptance for the continuous block engine and its journal-free catch-up
//! (ADR-111 D5/D6, ADR-112 D5/D7).
//!
//! Every test drives the production surfaces against a real file-backed database
//! and a real [`AlloyProvider`] over an alloy `Transport`: the run registry, the
//! market cursor, and the fence are the production head's, and only the node's
//! answers are scripted. The scripted chain serves a coherent header per height
//! and no logs, so a block is either empty (every test here) or unresolvable.

#![expect(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use alloy::network::Ethereum;
use alloy::primitives::{Address, B256, U256};
use alloy::providers::{Provider, ProviderBuilder};
use alloy::rpc::client::ClientBuilder;
use degenbot_core::address_utils::address_to_checksum_string;
use degenbot_core::canonical_head::ChainAnchor;
use degenbot_core::runtime::get_runtime;
use degenbot_db::fixture::FixtureDb;
use degenbot_db::read_session::Observation;
use degenbot_db::sync::{
    ContinuousWriter, Mode, ProjectionId, ProjectionWriterGuard, ResumeVerdict, RunId, RunRegistry,
    RunStart, StartingWriter, StartupObservation, StartupOutcome,
};
use degenbot_db::AaveUpdaterDb;
use degenbot_rpc::block_target::{BlockTargetRequest, DEFAULT_REORG_HORIZON};
use degenbot_rpc::chain_evidence::resolve_anchor_at;
use degenbot_rpc::observation::AlloyObservationProvider;
use degenbot_rpc::provider::AlloyProvider;
use rusqlite::{params, Connection};
use tempfile::TempDir;

use super::*;
use crate::updater::test_chain::ScriptedChain;
use crate::updater::BackfillSpec;

mod cap;
mod recovery;
mod runner;
mod stopping;

const CHAIN: i64 = 1;
const MARKET_ID: i64 = 1;
/// The block the fixture's stored cursor names: inside the scripted header
/// window and away from the chain's own published head, so every later height
/// resolves to a coherent synthetic identity.
const BASE: u64 = 120;

const POOL: Address = Address::repeat_byte(0x11);
const CONFIGURATOR: Address = Address::repeat_byte(0x22);
const ADDRESS_PROVIDER: Address = Address::repeat_byte(0x33);
const ORACLE: Address = Address::repeat_byte(0x44);

fn hash_at(number: u64) -> B256 {
    B256::from(U256::from(number))
}

fn rendered(hash: B256) -> String {
    alloy::hex::encode_prefixed(hash)
}

/// A file-backed market whose stored forward cursor names [`BASE`], the
/// contracts the fetch plan requires, and the chain the tests script.
struct Fixture {
    db: FixtureDb,
    path: PathBuf,
    chain: ScriptedChain,
    provider: AlloyProvider,
    _dir: TempDir,
}

impl Fixture {
    /// The fixture whose stored cursor is [`BASE`] and whose chain publishes
    /// `finalized` at `finalized`.
    fn new(finalized: u64) -> Self {
        Self::with_head(finalized, finalized)
    }

    /// The same fixture over a chain whose `latest` and `finalized` tags sit at
    /// the given heights.
    fn with_head(latest: u64, finalized: u64) -> Self {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("continuous.db");
        let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
        {
            let conn = db.lock();
            conn.execute(
                "INSERT INTO aave_v3_markets (id, chain_id, name, active, last_update_block) \
                 VALUES (?1, ?2, 'market', 1, NULL)",
                params![MARKET_ID, CHAIN],
            )
            .unwrap();
            for (name, address, revision) in [
                ("POOL", POOL, Some(1)),
                ("POOL_CONFIGURATOR", CONFIGURATOR, Some(1)),
                ("POOL_ADDRESS_PROVIDER", ADDRESS_PROVIDER, None),
                ("PRICE_ORACLE", ORACLE, None),
            ] {
                FixtureDb::apply_contract_inserted_if_absent_on_conn(
                    &conn,
                    MARKET_ID,
                    name,
                    &address_to_checksum_string(&address),
                    revision,
                )
                .unwrap();
            }
            conn.execute(
                "UPDATE aave_v3_markets SET last_update_block = ?2, last_update_block_hash = ?3, \
                 cursor_origin = 'forward' WHERE id = ?1",
                params![
                    MARKET_ID,
                    i64::try_from(BASE).unwrap(),
                    rendered(hash_at(BASE))
                ],
            )
            .unwrap();
        }
        let chain = ScriptedChain::new()
            .headers_over(BASE - 1, BASE + 40)
            .head(latest, finalized);
        let provider = get_runtime().block_on(chain.provider());
        Self {
            db,
            path,
            chain,
            provider,
            _dir: dir,
        }
    }

    /// The validated observation this chain's head and finalized watermark state.
    fn observation(&self) -> Observation {
        get_runtime()
            .block_on(Observation::acquire(&AlloyObservationProvider::new(
                self.provider.clone(),
            )))
            .expect("the scripted chain states a head and a finalized watermark")
    }

    fn anchor(&self, number: u64) -> ChainAnchor {
        get_runtime()
            .block_on(resolve_anchor_at(&self.provider, number))
            .expect("the scripted chain serves this height's header")
    }

    fn finalized(&self) -> ChainAnchor {
        self.anchor(
            self.observation()
                .finalized()
                .expect("a finalized watermark"),
        )
    }

    /// A read connection on the fixture's own file, opened fresh: the assertions
    /// below read committed state and hold no lock of the writer's.
    fn reader(&self) -> Connection {
        Connection::open(&self.path).unwrap()
    }

    /// The market's stored continuous observation: the eligibility a run claimed
    /// and the finalized block it claimed beside.
    fn continuous_observation(&self) -> (Option<String>, Option<i64>, Option<i64>) {
        self.reader()
            .query_row(
                "SELECT continuous_eligibility, continuous_observed_finalized, \
                 continuous_observed_at_ms FROM aave_v3_markets WHERE id = ?1",
                params![MARKET_ID],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap()
    }

    /// The market's committed numeric stamp.
    fn stamp(&self) -> Option<i64> {
        self.reader()
            .query_row(
                "SELECT last_update_block FROM aave_v3_markets WHERE id = ?1",
                params![MARKET_ID],
                |row| row.get(0),
            )
            .unwrap()
    }

    /// The market's committed origin.
    fn origin(&self) -> String {
        self.reader()
            .query_row(
                "SELECT cursor_origin FROM aave_v3_markets WHERE id = ?1",
                params![MARKET_ID],
                |row| row.get(0),
            )
            .unwrap()
    }

    /// The stored branch cursor's `(block_number, block_hash)` pair.
    fn branch(&self) -> Option<(i64, String)> {
        self.reader()
            .query_row(
                "SELECT block_number, block_hash FROM aave_v3_continuous_cursor \
                 WHERE market_id = ?1",
                params![MARKET_ID],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .ok()
    }

    /// The market's continuous checkpoint heights, ascending.
    fn checkpoint_heights(&self) -> Vec<i64> {
        let conn = self.reader();
        let mut statement = conn
            .prepare(
                "SELECT block_number FROM aave_v3_continuous_checkpoints \
                 WHERE market_id = ?1 ORDER BY block_number ASC",
            )
            .unwrap();
        statement
            .query_map(params![MARKET_ID], |row| row.get(0))
            .unwrap()
            .collect::<Result<Vec<i64>, _>>()
            .unwrap()
    }

    /// The market's frame heights, ascending.
    fn frame_heights(&self) -> Vec<i64> {
        let conn = self.reader();
        let mut statement = conn
            .prepare(
                "SELECT block_number FROM aave_v3_continuous_frames \
                 WHERE market_id = ?1 ORDER BY block_number ASC",
            )
            .unwrap();
        statement
            .query_map(params![MARKET_ID], |row| row.get(0))
            .unwrap()
            .collect::<Result<Vec<i64>, _>>()
            .unwrap()
    }

    /// The delta rows this market stores, by frame hash and sequence.
    fn delta_rows(&self) -> Vec<(String, i64)> {
        let conn = self.reader();
        let mut statement = conn
            .prepare(
                "SELECT frame_hash, delta_sequence FROM aave_v3_continuous_deltas \
                 WHERE market_id = ?1 ORDER BY frame_hash ASC, delta_sequence ASC",
            )
            .unwrap();
        statement
            .query_map(params![MARKET_ID], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    }
}

/// The startup observation the fixture's chain states, plus the verdict its
/// stored `Forward` anchor earns: the header at [`BASE`] is the stored hash.
fn startup(fixture: &Fixture) -> StartupObservation {
    StartupObservation::new(
        fixture.observation(),
        fixture.finalized(),
        ResumeVerdict::Canonical,
    )
    .expect("the finalized anchor is the watermark's own block")
}

fn run_request() -> RunStart {
    RunStart {
        mode: Mode::Continuous,
        target_spec: Some("finalized".to_string()),
        family: Some("aave".to_string()),
        pending_action_resolved: false,
        now_ms: 1_000,
    }
}

/// The classified catch-up the fixture's stored state admits, with the run
/// identity it already holds.
fn catching_up<'a>(handle: &'a AaveUpdaterDb<'a>, fixture: &Fixture) -> (CatchUpWriter<'a>, RunId) {
    let registry = RunRegistry::new(&fixture.path).unwrap();
    let projection = ProjectionId::aave_market(&fixture.path, MARKET_ID).unwrap();
    let guard = ProjectionWriterGuard::acquire(&fixture.path, &[projection]).unwrap();
    let starting = StartingWriter::acquire(handle, &registry, guard, &run_request()).unwrap();
    match starting.start(startup(fixture), 1_000).unwrap() {
        StartupOutcome::CatchUp(writer) => {
            let run_id = writer.run().run_id();
            (writer, run_id)
        }
        other => panic!("a forward cursor below its finalized block catches up: {other:?}"),
    }
}

fn catch_up_spec(fixture: &Fixture, chunk_size: u64, sink: Arc<dyn ProgressSink>) -> CatchUpSpec {
    CatchUpSpec {
        chunk_size,
        max_block_range: 10_000,
        max_chunks: None,
        verify: VerifyPolicy::default(),
        cancel: Arc::new(AtomicBool::new(false)),
        progress: sink,
        provider: erased(&fixture.chain),
        now_ms: 1_000,
    }
}

/// A sink that collects every chunk report and, at each boundary, proves the
/// continuous evidence tables are still empty.
#[derive(Default)]
struct BeforeBaseline {
    path: PathBuf,
    reports: Mutex<Vec<AaveChunkProgress>>,
}

impl ProgressSink for BeforeBaseline {
    fn report_chunk(&self, progress: &AaveChunkProgress) {
        let conn = Connection::open(&self.path).unwrap();
        for table in [
            "aave_v3_continuous_frames",
            "aave_v3_continuous_deltas",
            "aave_v3_continuous_checkpoints",
            "aave_v3_continuous_cursor",
        ] {
            let count: i64 = conn
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(
                count, 0,
                "a catch-up chunk writes no {table} row before the baseline"
            );
        }
        self.reports.lock().unwrap().push(progress.clone());
    }
}

/// A sink that collects the chunk reports and writes nothing.
#[derive(Default)]
struct Collector {
    reports: Mutex<Vec<AaveChunkProgress>>,
}

impl ProgressSink for Collector {
    fn report_chunk(&self, progress: &AaveChunkProgress) {
        self.reports.lock().unwrap().push(progress.clone());
    }
}

impl Collector {
    fn take(&self) -> Vec<AaveChunkProgress> {
        std::mem::take(&mut *self.reports.lock().unwrap())
    }
}

/// The continuous writer the fixture's baseline mints: the catch-up reaches the
/// finalized block and commits the baseline.
fn baselined<'a>(
    handle: &'a AaveUpdaterDb<'a>,
    fixture: &Fixture,
) -> (ContinuousWriter<'a>, RunId) {
    let (writer, run_id) = catching_up(handle, fixture);
    let sink = Arc::new(Collector::default());
    let established = run_aave_catch_up(handle, writer, catch_up_spec(fixture, 1, sink))
        .unwrap_or_else(|refusal| panic!("the catch-up reaches its baseline: {}", refusal.error()));
    (established.writer, run_id)
}

fn engine_spec(
    fixture: &Fixture,
    cadence: u64,
    verify: VerifyPolicy,
    sink: Arc<dyn ProgressSink>,
) -> ContinuousEngineSpec {
    ContinuousEngineSpec {
        max_block_range: 10_000,
        verify,
        cadence: CheckpointCadence::every(cadence).unwrap(),
        limits: EvidenceLimits::DEFAULT,
        progress: sink,
        provider: erased(&fixture.chain),
        now_ms: 1_000,
    }
}

/// The erased provider the engine and the catch-up resolve over: the production
/// wiring over the scripted transport.
fn erased(chain: &ScriptedChain) -> Arc<dyn Provider<Ethereum>> {
    let client = ClientBuilder::default().transport(chain.clone(), true);
    Arc::new(ProviderBuilder::new().connect_client(client).erased())
}

#[test]
fn a_catch_up_reaches_its_baseline_and_preserves_the_run_identity() {
    let fixture = Fixture::new(BASE + 6);
    let handle = AaveUpdaterDb::borrow_fixture(&fixture.db);
    let (writer, run_id) = catching_up(&handle, &fixture);
    let sink = Arc::new(BeforeBaseline {
        path: fixture.path.clone(),
        reports: Mutex::new(Vec::new()),
    });
    let established = run_aave_catch_up(&handle, writer, catch_up_spec(&fixture, 2, sink.clone()))
        .unwrap_or_else(|refusal| panic!("the catch-up reaches its baseline: {}", refusal.error()));

    assert_eq!(established.report.from_block, BASE + 1);
    assert_eq!(established.report.to_block, BASE + 6);
    assert_eq!(established.report.chunks_committed, 3);
    assert_eq!(established.report.total_events_applied, 0);
    assert_eq!(
        established.writer.run().run_id(),
        run_id,
        "the catch-up and the baseline are one run"
    );

    let reports = sink.reports.lock().unwrap();
    assert_eq!(
        reports
            .iter()
            .map(|report| report.chunk_end)
            .collect::<Vec<_>>(),
        vec![BASE + 2, BASE + 4, BASE + 6],
        "the shared loop commits the span in the requested width"
    );
    assert!(
        reports
            .iter()
            .all(|report| report.committed && report.events_applied == 0),
        "every catch-up chunk commits and reports its empty apply"
    );
    drop(reports);

    let target = i64::try_from(BASE + 6).unwrap();
    assert_eq!(fixture.origin(), "continuous");
    assert_eq!(fixture.stamp(), Some(target));
    assert_eq!(
        fixture.branch(),
        Some((target, rendered(hash_at(BASE + 6))))
    );
    assert_eq!(
        fixture.checkpoint_heights(),
        vec![target],
        "the baseline captures exactly one checkpoint, at its finalized block"
    );
    assert!(
        fixture.frame_heights().is_empty(),
        "a catch-up writes no frame"
    );
    assert!(
        fixture.delta_rows().is_empty(),
        "a catch-up writes no delta"
    );
}

#[test]
fn an_empty_block_commits_its_frame_with_zero_deltas_and_exact_range_end_progress() {
    let fixture = Fixture::new(BASE);
    let handle = AaveUpdaterDb::borrow_fixture(&fixture.db);
    let (writer, _run) = baselined(&handle, &fixture);
    let sink = Arc::new(Collector::default());
    let spec = engine_spec(&fixture, 32, VerifyPolicy::default(), sink.clone());
    let mut engine = get_runtime()
        .block_on(ContinuousBlockEngine::new(&handle, writer, spec))
        .expect("the engine opens over the baseline");

    let report = get_runtime()
        .block_on(engine.process_block(fixture.anchor(BASE + 1), fixture.observation()))
        .expect("an empty block commits")
        .committed()
        .expect("the candidate commits inside the run's evidence policy");

    assert_eq!(report.block, BASE + 1);
    assert!(report.deltas.is_empty(), "an empty block applies no delta");
    assert_eq!(report.events_applied(), 0);
    assert_eq!(report.cursor.height(), BASE + 1);
    assert_eq!(report.cursor.hash(), hash_at(BASE + 1));
    assert_eq!(report.progress.chunk_start, BASE + 1);
    assert_eq!(report.progress.chunk_end, BASE + 1);
    assert_eq!(report.progress.events_applied, 0);
    assert!(report.progress.committed);
    assert_eq!(
        report.checkpoint, None,
        "the cadence does not select this block"
    );

    assert_eq!(
        fixture.frame_heights(),
        vec![i64::try_from(BASE + 1).unwrap()]
    );
    assert_eq!(fixture.delta_rows().len(), 0);
    assert_eq!(fixture.stamp(), Some(i64::try_from(BASE + 1).unwrap()));
    assert_eq!(
        fixture.branch(),
        Some((
            i64::try_from(BASE + 1).unwrap(),
            rendered(hash_at(BASE + 1))
        ))
    );
    assert_eq!(
        fixture.checkpoint_heights(),
        vec![i64::try_from(BASE).unwrap()],
        "the baseline's checkpoint is the only one"
    );
    assert_eq!(sink.take().len(), 1, "one block reports one chunk");
}

#[test]
fn consecutive_blocks_extend_the_branch_in_order() {
    let fixture = Fixture::new(BASE);
    let handle = AaveUpdaterDb::borrow_fixture(&fixture.db);
    let (writer, _run) = baselined(&handle, &fixture);
    let spec = engine_spec(
        &fixture,
        32,
        VerifyPolicy::default(),
        Arc::new(Collector::default()),
    );
    let mut engine = get_runtime()
        .block_on(ContinuousBlockEngine::new(&handle, writer, spec))
        .expect("the engine opens over the baseline");

    for number in BASE + 1..=BASE + 3 {
        assert_eq!(engine.branch().height(), number - 1);
        let report = get_runtime()
            .block_on(engine.process_block(fixture.anchor(number), fixture.observation()))
            .expect("each consecutive block extends the branch")
            .committed()
            .expect("the candidate commits inside the run's evidence policy");
        assert_eq!(report.cursor.height(), number);
    }

    assert_eq!(
        fixture.frame_heights(),
        (BASE + 1..=BASE + 3)
            .map(|number| i64::try_from(number).unwrap())
            .collect::<Vec<_>>()
    );
    assert_eq!(
        fixture.branch(),
        Some((
            i64::try_from(BASE + 3).unwrap(),
            rendered(hash_at(BASE + 3))
        ))
    );
    assert_eq!(fixture.stamp(), Some(i64::try_from(BASE + 3).unwrap()));
}

#[test]
fn the_cadence_captures_a_checkpoint_at_its_boundary_only() {
    let fixture = Fixture::new(BASE);
    let handle = AaveUpdaterDb::borrow_fixture(&fixture.db);
    let (writer, _run) = baselined(&handle, &fixture);
    let spec = engine_spec(
        &fixture,
        2,
        VerifyPolicy::default(),
        Arc::new(Collector::default()),
    );
    let mut engine = get_runtime()
        .block_on(ContinuousBlockEngine::new(&handle, writer, spec))
        .expect("the engine opens over the baseline");

    let off_boundary = get_runtime()
        .block_on(engine.process_block(fixture.anchor(BASE + 1), fixture.observation()))
        .expect("a block below the boundary commits")
        .committed()
        .expect("the candidate commits inside the run's evidence policy");
    assert_eq!(off_boundary.checkpoint, None);

    let boundary = get_runtime()
        .block_on(engine.process_block(fixture.anchor(BASE + 2), fixture.observation()))
        .expect("the boundary block commits")
        .committed()
        .expect("the candidate commits inside the run's evidence policy");
    let checkpoint = boundary
        .checkpoint
        .expect("the cadence selects the boundary block");
    assert_eq!(checkpoint.height(), BASE + 2);
    assert_eq!(checkpoint.hash(), hash_at(BASE + 2));
    assert!(
        boundary.deltas.is_empty(),
        "an empty boundary block still captures its checkpoint"
    );

    let above = get_runtime()
        .block_on(engine.process_block(fixture.anchor(BASE + 3), fixture.observation()))
        .expect("a block above the boundary commits")
        .committed()
        .expect("the candidate commits inside the run's evidence policy");
    assert_eq!(above.checkpoint, None);

    assert_eq!(
        fixture.checkpoint_heights(),
        vec![
            i64::try_from(BASE).unwrap(),
            i64::try_from(BASE + 2).unwrap()
        ],
        "the baseline's checkpoint and the one boundary capture"
    );
}

#[test]
fn a_refused_block_leaves_the_branch_and_its_evidence_unchanged() {
    let fixture = Fixture::new(BASE);
    let handle = AaveUpdaterDb::borrow_fixture(&fixture.db);
    let (writer, _run) = baselined(&handle, &fixture);
    let spec = engine_spec(
        &fixture,
        32,
        VerifyPolicy::default(),
        Arc::new(Collector::default()),
    );
    let mut engine = get_runtime()
        .block_on(ContinuousBlockEngine::new(&handle, writer, spec))
        .expect("the engine opens over the baseline");

    let error = get_runtime()
        .block_on(engine.process_block(fixture.anchor(BASE + 2), fixture.observation()))
        .expect_err("a block that skips its predecessor does not extend the branch");
    assert!(
        matches!(error, RunError::ContinuousEvidence(_)),
        "the evidence names the parent disagreement: {error}"
    );

    assert!(
        fixture.frame_heights().is_empty(),
        "a refused block appends no frame"
    );
    assert_eq!(fixture.stamp(), Some(i64::try_from(BASE).unwrap()));
    assert_eq!(
        fixture.branch(),
        Some((i64::try_from(BASE).unwrap(), rendered(hash_at(BASE))))
    );
    assert_eq!(
        fixture.checkpoint_heights(),
        vec![i64::try_from(BASE).unwrap()]
    );
    assert_eq!(
        engine.branch().height(),
        BASE,
        "the writer keeps the branch the refusal left it on"
    );

    let retry = get_runtime()
        .block_on(engine.process_block(fixture.anchor(BASE + 1), fixture.observation()))
        .expect("the retry extends the same branch")
        .committed()
        .expect("the candidate commits inside the run's evidence policy");
    assert_eq!(retry.cursor.height(), BASE + 1);
    assert_eq!(
        fixture.frame_heights(),
        vec![i64::try_from(BASE + 1).unwrap()],
        "the retry is the only frame the branch retains"
    );
}

#[test]
fn an_ordinary_block_is_not_a_completion_boundary() {
    let fixture = Fixture::new(BASE);
    let handle = AaveUpdaterDb::borrow_fixture(&fixture.db);
    let (writer, _run) = baselined(&handle, &fixture);
    let spec = engine_spec(
        &fixture,
        32,
        VerifyPolicy {
            verify_chunk: false,
            verify_all_interval: None,
            verify_all_at_completion: true,
        },
        Arc::new(Collector::default()),
    );
    let mut engine = get_runtime()
        .block_on(ContinuousBlockEngine::new(&handle, writer, spec))
        .expect("the engine opens over the baseline");

    let report = get_runtime()
        .block_on(engine.process_block(fixture.anchor(BASE + 1), fixture.observation()))
        .expect("an ordinary block commits")
        .committed()
        .expect("the candidate commits inside the run's evidence policy");
    assert!(
        !report.progress.is_final,
        "an ordinary block implies no completion verification"
    );
    assert_eq!(report.progress.verify_time, std::time::Duration::ZERO);
}

#[test]
fn a_zero_cadence_selects_no_block() {
    assert!(
        CheckpointCadence::every(0).is_err(),
        "a checkpoint cadence is a nonzero width"
    );
    let cadence = CheckpointCadence::every(3).expect("three blocks is a cadence");
    assert!(!cadence.selects(121));
    assert!(cadence.selects(123));
    assert_eq!(cadence.blocks(), 3);
}

#[test]
fn a_cancelled_catch_up_returns_its_writer_and_commits_no_baseline() {
    let fixture = Fixture::new(BASE + 6);
    let handle = AaveUpdaterDb::borrow_fixture(&fixture.db);
    let (writer, _run_id) = catching_up(&handle, &fixture);
    let mut spec = catch_up_spec(&fixture, 2, Arc::new(Collector::default()));
    spec.cancel = Arc::new(AtomicBool::new(true));

    let refusal = run_aave_catch_up(&handle, writer, spec)
        .expect_err("a cancelled catch-up does not reach its baseline");
    assert!(
        matches!(refusal.error(), RunError::Cancelled),
        "the refusal names the cancel: {}",
        refusal.error()
    );
    let (writer, _error) = refusal.into_parts();

    assert_eq!(fixture.origin(), "forward", "no baseline was installed");
    assert_eq!(fixture.branch(), None);
    assert_eq!(fixture.checkpoint_heights().len(), 0);
    assert_eq!(fixture.frame_heights().len(), 0);

    writer
        .stop(
            degenbot_db::sync::RunOutcome {
                reason: degenbot_db::sync::StopReason::AdministrativeStop,
                last_error: None,
            },
            1_000,
        )
        .expect("an abandoned catch-up records its terminal outcome and frees its fence");
}

#[test]
fn a_refused_engine_construction_hands_back_its_writer() {
    let fixture = Fixture::new(BASE);
    let handle = AaveUpdaterDb::borrow_fixture(&fixture.db);
    let (writer, run_id) = baselined(&handle, &fixture);
    let mut spec = engine_spec(
        &fixture,
        32,
        VerifyPolicy::default(),
        Arc::new(Collector::default()),
    );
    spec.max_block_range = 0;

    let Err((mut writer, error)) =
        get_runtime().block_on(ContinuousBlockEngine::try_new(&handle, writer, spec))
    else {
        panic!("a zero log range refuses the engine");
    };
    assert!(matches!(error, RunError::Provider(_)), "{error}");
    assert_eq!(
        writer.run().run_id(),
        run_id,
        "the refused construction keeps the writer and its run identity"
    );

    let requested = writer
        .request_stop(StopReason::ObservationUnavailable, None, 2_000)
        .expect("the recovered writer requests a stop");
    assert!(!requested.is_terminal());
    let stop = writer
        .finish(2_000)
        .expect("the recovered writer releases its fence with the outcome");
    assert_eq!(stop.reason(), StopReason::ObservationUnavailable);

    let record = RunRegistry::new(&fixture.path)
        .unwrap()
        .load(
            &fixture.reader(),
            &ProjectionId::aave_market(&fixture.path, MARKET_ID).unwrap(),
        )
        .unwrap()
        .expect("the market's run record");
    assert_eq!(record.stop_reason, Some(StopReason::ObservationUnavailable));
    assert!(
        !record.is_active(),
        "a refused engine construction leaves no active record behind"
    );
}

#[test]
fn the_catch_up_and_the_backfill_drive_the_same_forward_chunks() {
    let target = BASE + 4;
    let catch_up_fixture = Fixture::new(target);
    let catch_up_handle = AaveUpdaterDb::borrow_fixture(&catch_up_fixture.db);
    let (writer, _run) = catching_up(&catch_up_handle, &catch_up_fixture);
    let catch_up_sink = Arc::new(Collector::default());
    let established = run_aave_catch_up(
        &catch_up_handle,
        writer,
        catch_up_spec(&catch_up_fixture, 2, catch_up_sink.clone()),
    )
    .unwrap_or_else(|refusal| panic!("the catch-up reaches its baseline: {}", refusal.error()));
    drop(established);

    let backfill_fixture = Fixture::with_head(target + DEFAULT_REORG_HORIZON + 10, target);
    let backfill_sink = Arc::new(Collector::default());
    let report = crate::updater::run_aave_backfill(
        &AaveUpdaterDb::borrow_fixture(&backfill_fixture.db),
        BackfillSpec {
            chain_id: CHAIN,
            market_id: MARKET_ID,
            target: BlockTargetRequest::parse(Some(&target.to_string()))
                .expect("a numeric target parses"),
            target_text: Some(target.to_string()),
            chunk_size: 2,
            max_block_range: 10_000,
            max_chunks: None,
            verify: VerifyPolicy::default(),
            cancel: Arc::new(AtomicBool::new(false)),
            progress: backfill_sink.clone(),
            provider: erased(&backfill_fixture.chain),
            now_ms: 1_000,
        },
    )
    .unwrap_or_else(|error| panic!("the backfill commits the same span: {error}"));

    let span = |reports: &[AaveChunkProgress]| {
        reports
            .iter()
            .map(|report| (report.chunk_start, report.chunk_end, report.events_applied))
            .collect::<Vec<_>>()
    };
    assert_eq!(report.to_block, target);
    assert_eq!(
        span(&catch_up_sink.take()),
        span(&backfill_sink.take()),
        "the catch-up and the backfill commit the same forward chunks"
    );
    assert_eq!(catch_up_fixture.stamp(), backfill_fixture.stamp());
}

/// The run record the market's registry holds, read on a fresh connection.
fn registered(fixture: &Fixture) -> degenbot_db::sync::RunRecord {
    RunRegistry::new(&fixture.path)
        .unwrap()
        .load(
            &fixture.reader(),
            &ProjectionId::aave_market(&fixture.path, MARKET_ID).unwrap(),
        )
        .unwrap()
        .expect("the market's run record")
}

#[test]
fn an_idle_reap_states_the_observation_and_commits_no_block() {
    let fixture = Fixture::new(BASE);
    let handle = AaveUpdaterDb::borrow_fixture(&fixture.db);
    let (writer, _run) = baselined(&handle, &fixture);
    let spec = engine_spec(
        &fixture,
        32,
        VerifyPolicy::default(),
        Arc::new(Collector::default()),
    );
    let mut engine = get_runtime()
        .block_on(ContinuousBlockEngine::new(&handle, writer, spec))
        .expect("the engine opens over the baseline");
    get_runtime()
        .block_on(engine.process_block(fixture.anchor(BASE + 1), fixture.observation()))
        .expect("the first block establishes the run's lifecycle")
        .committed()
        .expect("the candidate commits inside the run's evidence policy");
    let branch = engine.branch();
    let frames = fixture.frame_heights();

    let reaped = engine
        .reap_idle(fixture.observation())
        .expect("a caught-up run reaps its own finalized watermark");

    assert_eq!(reaped.observed_finalized(), BASE);
    assert_eq!(
        reaped.recovery_base(),
        Some(BASE),
        "the baseline checkpoint is the only eligible base"
    );
    assert_eq!(reaped.removed_rows(), 0);
    assert_eq!(
        reaped.retained().frames(),
        1,
        "the frame above the base survives the reap"
    );
    assert_eq!(
        reaped.retained().checkpoint().map(|(height, _)| height),
        Some(BASE)
    );
    assert!(
        reaped.retained().bytes() > 0,
        "the retained evidence occupies measured storage"
    );

    assert_eq!(engine.branch(), branch, "a reap moves no branch cursor");
    assert_eq!(
        fixture.frame_heights(),
        frames,
        "a reap writes no frame of its own"
    );
    assert_eq!(fixture.stamp(), Some(i64::try_from(BASE + 1).unwrap()));
    let record = registered(&fixture);
    assert_eq!(
        record.observed_finalized,
        Some(i64::try_from(BASE).unwrap())
    );
    assert_eq!(record.observed_head, Some(i64::try_from(BASE).unwrap()));
    assert_eq!(
        record.evidence.rows,
        Some(i64::try_from(reaped.retained().rows()).unwrap())
    );
    assert_eq!(
        record.evidence.checkpoint,
        Some(format!("{BASE}:{}", rendered(hash_at(BASE))))
    );
    assert!(record.heartbeat_at_ms.is_some(), "a reap heartbeats");
}

#[test]
fn an_idle_reap_prunes_by_advancing_finality_with_no_block_commit() {
    let fixture = Fixture::new(BASE);
    let handle = AaveUpdaterDb::borrow_fixture(&fixture.db);
    let (writer, _run) = baselined(&handle, &fixture);
    let spec = engine_spec(
        &fixture,
        2,
        VerifyPolicy::default(),
        Arc::new(Collector::default()),
    );
    let mut engine = get_runtime()
        .block_on(ContinuousBlockEngine::new(&handle, writer, spec))
        .expect("the engine opens over the baseline");
    for number in [BASE + 1, BASE + 2] {
        get_runtime()
            .block_on(engine.process_block(fixture.anchor(number), fixture.observation()))
            .expect("the block commits")
            .committed()
            .expect("the candidate commits inside the run's evidence policy");
    }
    assert_eq!(
        fixture.checkpoint_heights(),
        vec![
            i64::try_from(BASE).unwrap(),
            i64::try_from(BASE + 2).unwrap()
        ],
        "the cadence captured a checkpoint at the boundary block"
    );
    let frames_before = fixture.frame_heights();
    let branch = engine.branch();

    fixture.chain.clone().head(BASE + 20, BASE + 2);
    let reaped = engine
        .reap_idle(fixture.observation())
        .expect("finality advancing bounds the evidence with no block");

    assert_eq!(reaped.observed_finalized(), BASE + 2);
    assert_eq!(reaped.recovery_base(), Some(BASE + 2));
    assert_eq!(
        reaped.removed_frames(),
        u64::try_from(frames_before.len()).unwrap(),
        "every frame at or below the new base is dropped"
    );
    assert_eq!(reaped.removed_checkpoints(), 1);
    assert_eq!(reaped.retained().frames(), 0);
    assert_eq!(reaped.retained().checkpoints(), 1);
    assert!(
        fixture.frame_heights().is_empty(),
        "the pruned frames are gone with no block commit"
    );
    assert_eq!(
        fixture.checkpoint_heights(),
        vec![i64::try_from(BASE + 2).unwrap()],
        "the recovery base is the only checkpoint left"
    );
    assert_eq!(engine.branch(), branch, "the branch stayed where it was");
    assert_eq!(
        fixture.stamp(),
        Some(i64::try_from(BASE + 2).unwrap()),
        "the numeric mirror is untouched"
    );

    let after = get_runtime()
        .block_on(engine.process_block(fixture.anchor(BASE + 3), fixture.observation()))
        .expect("the reaped branch still extends")
        .committed()
        .expect("the candidate commits inside the run's evidence policy");
    assert_eq!(after.cursor.height(), BASE + 3);
    assert_eq!(
        fixture.frame_heights(),
        vec![i64::try_from(BASE + 3).unwrap()],
        "the next block's frame is the only frame above the recovery base"
    );
    assert_eq!(
        after.retained.frames(),
        1,
        "a block's own report states what survives beside it"
    );
}
