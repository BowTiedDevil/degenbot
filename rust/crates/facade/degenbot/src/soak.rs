//! The concurrent continuous-sync acceptance soak driver (M2.6c).
//!
//! One on-demand run drives the REAL continuous Aave engine
//! ([`ContinuousBlockEngine`], its journal-free catch-up, its recovery
//! transaction, and its typed lifecycle contract) over a production capture's
//! market-scale state, CONCURRENTLY with the real `run_frame` work-admission
//! path (through the strategy plane's soak frame seam), and exercises — under a
//! seeded, explicit fault schedule — continuous Following, health loss blocking
//! NEW work while pinned in-flight work completes, pool-only Observe+live-feed
//! behavior, backup/shared-maintenance participation, WAL and checkpoint
//! bounds, updater restart, SIGKILL/free-fence stale detection, administrative
//! stop, and RPC/finality/reorg faults with atomicity and bounded resource
//! assertions.
//!
//! Nothing here is a status-only simulation: the run registry rows the gate
//! admits against are the rows the real engine's own fenced transactions write,
//! on one database file the strategy lanes read while the updater thread writes
//! it. The chain is the aave crate's scripted transport so faults and reorgs are
//! deterministic; its window splices onto the capture's own stored cursor hash,
//! so the stored production anchor is what the real startup check proves.
//!
//! This driver lives with the composition roots on purpose: the strategy plane
//! must never reach a lending integration (the architecture gates' rule), so
//! the engine half composes here and the frame half reaches in through the
//! strategy plane's own soak seam.
//!
//! Reproduce through the justfile recipe (on-demand only, never in a gate):
//!
//!   just concurrent-soak
//!   just concurrent-soak -- --seed 7 --blocks 128 --soak-seconds 30

#![expect(
    clippy::expect_used,
    clippy::print_stderr,
    clippy::too_many_lines,
    clippy::cast_precision_loss,
    reason = "the soak is a harness-free driver: its probes assert with expect where a test \
              assertion would, and its updater/child threads log failures to stderr so a \
              stalled phase is diagnosable from the run log; none of it is durable state"
)]

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::soak_measurement::{stage_heads, FrameLedger, PassHead};
use alloy::primitives::B256;
use degenbot_aave::updater::test_chain::{replacement_hash, ScriptedChain, TagAnswer};
use degenbot_aave::{
    run_aave_catch_up, AaveChunkProgress, CatchUpSpec, CheckpointCadence, ContinuousBlockEngine,
    ContinuousBlockOutcome, ContinuousEngineSpec, ContinuousRecovery, ProgressSink, VerifyPolicy,
};
use degenbot_core::runtime::get_runtime;
use degenbot_db::fixture::FixtureDb;
use degenbot_db::read_session::Observation;
use degenbot_db::sync::{
    CanonicalRound, EvidenceLimits, Mode, ObservationRound, ProjectionId, ProjectionWriterGuard,
    ResumeVerdict, RunRegistry, RunStart, StartingWriter, StopReason,
};
use degenbot_db::{AaveUpdaterDb, DegenbotDb};
use degenbot_rpc::chain_evidence::resolve_anchor_at;
use degenbot_rpc::observation::AlloyObservationProvider;
use degenbot_rpc::provider::AlloyProvider;
use degenbot_strategy::aave_state::{
    AaveStateDependency, AaveStateGate, HealthLossReason, PinnedAaveState,
};
use degenbot_strategy::backrun_driver::soak as seam;

/// The scripted block window above the capture's stored cursor: wide enough
/// that the 400ms chain pump outlasts the whole scenario.
const DEFAULT_BLOCKS: u64 = 320;

/// The checkpoint cadence the production derivations name.
const CADENCE: u64 = 32;

/// The unfinalized cap the cap-pressure phase installs: small on purpose, so the
/// REAL evidence-cap instrument fires inside one soak instead of after 256
/// unfinalized blocks of production traffic.
const CAP_PHASE_UNFINALIZED: u64 = 4;

/// The attempt budget one observation failure spends before the run records the
/// typed `Unavailable` round — the same bounded retry the console driver keeps.
const OBSERVE_ATTEMPTS: u32 = 3;

/// The polling granularity of every wait: deterministic outcomes, bounded waits.
const POLL: Duration = Duration::from_millis(20);

/// The chain pump's block cadence: the scripted head advances like a live
/// chain, one block per tick, never more than two ahead of the market's cursor.
const PUMP_INTERVAL: Duration = Duration::from_millis(400);

/// Every knob the soak runs under. Explicit and printed: the run is
/// reproducible from this configuration and the capture it names.
#[derive(Debug, Clone)]
pub struct SoakConfig {
    /// The v13 production capture (read-only source; the soak works on a copy).
    pub database: PathBuf,
    /// Where the copy, trace, backup, and report live.
    pub work_dir: PathBuf,
    /// The seed of the fault schedule.
    pub seed: u64,
    /// The scripted block window above the capture's stored cursor.
    pub blocks: u64,
    /// The wall-clock ceiling; exceeded is a failed soak, never a hang.
    pub max_seconds: u64,
    /// Where the machine-readable report is also written, when named.
    pub report: Option<PathBuf>,
    /// The declared WAL bound the resource verdict judges.
    pub wal_cap_bytes: u64,
    /// The declared whole-database growth bound the resource verdict judges.
    pub growth_cap_bytes: u64,
    /// The sustained concurrent-traffic window (Following + frames + backup)
    /// the resource bounds are measured across.
    pub soak_seconds: u64,
}

impl SoakConfig {
    /// The configuration with its explicit defaults, over `database`.
    #[must_use]
    pub fn standard(database: PathBuf, work_dir: PathBuf) -> Self {
        Self {
            database,
            work_dir,
            seed: 20_261_201,
            blocks: DEFAULT_BLOCKS,
            max_seconds: 300,
            report: None,
            wal_cap_bytes: 64 * 1024 * 1024,
            growth_cap_bytes: 256 * 1024 * 1024,
            soak_seconds: 60,
        }
    }
}

/// One named verdict the soak reached.
#[derive(Debug, Clone)]
pub struct Verdict {
    /// The verdict's stable name: the acceptance clause it closes.
    pub name: &'static str,
    /// Whether the clause held.
    pub passed: bool,
    /// The measured facts behind the verdict.
    pub detail: String,
}

/// The counts the report states.
#[derive(Debug, Default, Clone)]
pub struct Ops {
    /// Blocks the engine committed across every run.
    pub blocks_committed: u64,
    /// Events the engine applied.
    pub events_applied: u64,
    /// Checkpoints captured.
    pub checkpoints_captured: u64,
    /// Gated frames admitted by the work-admission seam.
    pub frames_admitted: u64,
    /// Gated frames refused at the seam.
    pub frames_refused: u64,
    /// Pool-only frames driven with no gate at all.
    pub frames_pool: u64,
    /// Backups completed.
    pub backups: u64,
    /// Branch recoveries committed.
    pub recoveries: u64,
    /// Updater runs started (restarts included).
    pub runs_started: u64,
    /// Updater children the parent killed with `SIGKILL`.
    pub sigkills: u64,
    /// Administrative stops.
    pub admin_stops: u64,
    /// Injected faults, by class.
    pub faults_rpc: u64,
    /// ... finality faults.
    pub faults_finality: u64,
    /// ... reorg faults (recoverable).
    pub faults_reorg: u64,
    /// ... reorg-at-watermark faults (typed reset).
    pub faults_reorg_watermark: u64,
    /// ... evidence-cap pauses the instrument produced.
    pub cap_pauses: u64,
}

/// The measured latency and resource summary.
#[derive(Debug, Default, Clone)]
pub struct Measured {
    /// Frame passes: one latency sample per valid driven pass, plus every pass
    /// a failed observation skipped and classified.
    frame: FrameLedger,
    /// Block commit wall time, milliseconds.
    pub commit_ms: Vec<f64>,
    /// Peak sampled WAL bytes.
    pub wal_max_bytes: u64,
    /// Peak sampled whole-database bytes (db + wal + shm).
    pub db_max_bytes: u64,
    /// Peak retained checkpoints observed.
    pub checkpoints_max: usize,
    /// Peak continuous evidence rows observed (frames + deltas).
    pub evidence_rows_max: usize,
    /// The health-loss telemetry labels emitted, with counts.
    pub health_loss: BTreeMap<String, usize>,
    /// Every lifecycle the run registry was observed in.
    pub lifecycles: Vec<String>,
}

impl Measured {
    /// One pass a valid observation drove: its wall time is the pass's sample.
    fn record_driven_frame(&mut self, elapsed: Duration) {
        self.frame.record_driven(elapsed);
    }

    /// One pass no valid observation could drive: classified, never sampled.
    fn record_skipped_frame(&mut self, reason: &str) {
        self.frame.record_skipped(reason);
    }

    /// The frame-pass latency samples: one per valid driven pass.
    #[must_use]
    pub fn frame_samples(&self) -> &[f64] {
        self.frame.samples()
    }

    /// The valid driven-pass count, equal to the latency sample count.
    #[must_use]
    pub fn frames_driven(&self) -> usize {
        self.frame.driven()
    }

    /// Every pass a failed observation skipped, by classification.
    #[must_use]
    pub fn frame_skips(&self) -> &BTreeMap<String, usize> {
        self.frame.skipped()
    }

    /// The passes a failed observation skipped.
    #[must_use]
    pub fn frames_skipped(&self) -> usize {
        self.frame.skipped_total()
    }
}

/// The soak's report: exact configuration, counts, measurements, verdicts.
#[derive(Debug, Clone)]
pub struct SoakReport {
    /// The configuration the run used.
    pub config: SoakConfig,
    /// Wall time of the whole soak.
    pub duration: Duration,
    /// The production-market scale facts of the capture.
    pub production: String,
    /// Operation and fault counts.
    pub ops: Ops,
    /// Latency and resource measurements.
    pub measured: Measured,
    /// Every named verdict.
    pub verdicts: Vec<Verdict>,
}

impl SoakReport {
    /// Whether every verdict held.
    #[must_use]
    pub fn passed(&self) -> bool {
        self.verdicts.iter().all(|verdict| verdict.passed)
    }

    /// The committed-report shape: one markdown block.
    #[must_use]
    pub fn render(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "# Concurrent continuous-sync acceptance soak (M2.6c)");
        let _ = writeln!(out);
        let _ = writeln!(
            out,
            "- configuration: seed {} · blocks {} · soak-seconds {} · max-seconds {} · wal-cap {} bytes · growth-cap {} bytes",
            self.config.seed, self.config.blocks, self.config.soak_seconds, self.config.max_seconds,
            self.config.wal_cap_bytes, self.config.growth_cap_bytes
        );
        let _ = writeln!(
            out,
            "- database source: {} (worked on a copy) · work dir: {}",
            self.config.database.display(),
            self.config.work_dir.display()
        );
        let _ = writeln!(out, "- production market scale: {}", self.production);
        let _ = writeln!(out, "- duration: {:.3}s", self.duration.as_secs_f64());
        let _ = writeln!(
            out,
            "- operations: {} blocks / {} events / {} checkpoints / {} admitted + {} refused gated frames / {} pool frames / {} backups / {} recoveries / {} runs / {} SIGKILLs / {} admin stops",
            self.ops.blocks_committed, self.ops.events_applied, self.ops.checkpoints_captured,
            self.ops.frames_admitted, self.ops.frames_refused, self.ops.frames_pool,
            self.ops.backups, self.ops.recoveries, self.ops.runs_started,
            self.ops.sigkills, self.ops.admin_stops
        );
        let _ = writeln!(
            out,
            "- faults: {} rpc · {} finality · {} reorg · {} reorg-at-watermark · {} evidence-cap pauses",
            self.ops.faults_rpc, self.ops.faults_finality, self.ops.faults_reorg,
            self.ops.faults_reorg_watermark, self.ops.cap_pauses
        );
        let _ = writeln!(
            out,
            "- latency: frame pass {} · block commit {}",
            summarize(self.measured.frame_samples()),
            summarize(&self.measured.commit_ms)
        );
        let _ = writeln!(
            out,
            "- frame passes: {} valid driven samples · {} skipped ({})",
            self.measured.frames_driven(),
            self.measured.frames_skipped(),
            if self.measured.frame_skips().is_empty() {
                String::from("none")
            } else {
                self.measured
                    .frame_skips()
                    .iter()
                    .map(|(reason, count)| format!("{reason}={count}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        );
        let _ = writeln!(
            out,
            "- resources: wal peak {} bytes · db peak {} bytes · checkpoints retained peak {} · evidence rows peak {}",
            self.measured.wal_max_bytes, self.measured.db_max_bytes,
            self.measured.checkpoints_max, self.measured.evidence_rows_max
        );
        let _ = writeln!(
            out,
            "- strategy-visible health-loss telemetry: {}",
            self.measured
                .health_loss
                .iter()
                .map(|(label, count)| format!("{label}={count}"))
                .collect::<Vec<_>>()
                .join(", ")
        );
        let _ = writeln!(
            out,
            "- lifecycles observed: {}",
            self.measured.lifecycles.join(", ")
        );
        let _ = writeln!(out);
        let _ = writeln!(out, "| verdict | result | evidence |");
        let _ = writeln!(out, "|---|---|---|");
        for verdict in &self.verdicts {
            let _ = writeln!(
                out,
                "| {} | {} | {} |",
                verdict.name,
                if verdict.passed { "PASS" } else { "FAIL" },
                verdict.detail
            );
        }
        out
    }
}

fn summarize(samples: &[f64]) -> String {
    if samples.is_empty() {
        return String::from("no samples");
    }
    let min = samples.iter().copied().fold(f64::INFINITY, f64::min);
    let max = samples.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    let mean = samples.iter().sum::<f64>() / samples.len() as f64;
    format!(
        "n={} min={:.3}ms mean={:.3}ms max={:.3}ms",
        samples.len(),
        min,
        mean,
        max
    )
}

/// The soak's failure: the report it reached, and the first unmet clause.
#[derive(Debug, Clone)]
pub struct SoakFailure {
    /// Everything the run measured before it failed.
    pub report: SoakReport,
    /// The unmet clause, or the setup/driver error.
    pub failure: String,
}

fn now_ms() -> i64 {
    i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("the clock is after the epoch")
            .as_millis(),
    )
    .expect("the wall clock fits i64")
}

/// The seeded schedule: one xorshift stream every scheduling choice draws from,
/// so the named seed fully determines the fault offsets.
struct Seed(u64);

impl Seed {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn below(&mut self, bound: u64) -> u64 {
        if bound == 0 {
            0
        } else {
            self.next() % bound
        }
    }
}

/// The state every lane shares: the copy, its one probe connection, the chain,
/// the gate, and the controls.
struct Shared {
    copy: PathBuf,
    /// The one long-lived read handle every probe loop reads through: opening a
    /// connection per poll churns the copy's WAL readers at sampling speed.
    probe: FixtureDb,
    market_id: i64,
    provider: AlloyProvider,
    chain: ScriptedChain,
    gate: Arc<AaveStateGate>,
    /// 0 = run, 1 = stop at the next boundary, 2 = hold (idle, no reads).
    control: AtomicU8,
    stop_frames: AtomicBool,
    /// Whether the chain pump advances the head tags with the cursor.
    pump_on: AtomicBool,
    ops: Mutex<Ops>,
    measured: Mutex<Measured>,
}

impl Shared {
    fn note_op(&self, f: impl FnOnce(&mut Ops)) {
        f(&mut self.ops.lock().expect("ops lock"));
    }

    fn note_measured(&self, f: impl FnOnce(&mut Measured)) {
        f(&mut self.measured.lock().expect("measured lock"));
    }

    fn note_driven_frame(&self, elapsed: Duration) {
        self.note_measured(|measured| measured.record_driven_frame(elapsed));
    }

    fn note_skipped_frame(&self, reason: &str) {
        self.note_measured(|measured| measured.record_skipped_frame(reason));
    }

    fn control(&self) -> u8 {
        self.control.load(Ordering::SeqCst)
    }

    fn set_control(&self, value: u8) {
        self.control.store(value, Ordering::SeqCst);
    }
}

/// The production facts of the capture, for the report and the scale floor.
struct Production {
    users: i64,
    collateral: i64,
    debt: i64,
    assets: i64,
    markets: i64,
    cursor_height: i64,
    cursor_hash: String,
    schema: i64,
}

impl Production {
    fn render(&self) -> String {
        format!(
            "schema v{} · {} markets · {} users · {} collateral + {} debt positions · {} assets · stored cursor {} @ {}",
            self.schema,
            self.markets,
            self.users,
            self.collateral,
            self.debt,
            self.assets,
            self.cursor_hash,
            self.cursor_height
        )
    }
}

fn fnv64(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn file_fingerprint(path: &Path) -> (u64, u64) {
    let bytes = std::fs::read(path).expect("the capture reads");
    (bytes.len() as u64, fnv64(&bytes))
}

/// A typed probe handle over the copy: the fixture's own read connection, so
/// every raw read goes through the database's declared capability and no
/// production source in this crate opens a database for writes (the
/// architecture gates' writer fence). A probe loop opens ONE of these and
/// reads through it for its whole life.
fn open_probe(path: &Path) -> FixtureDb {
    FixtureDb::open(path)
        .map(|(db, _state)| db)
        .expect("the copy opens for probes")
}

fn read_production(db: &FixtureDb) -> Production {
    let conn = db.lock();
    let schema: i64 = conn
        .query_row(
            "SELECT schema_version FROM _degenbot_db_schema_version",
            [],
            |row| row.get(0),
        )
        .expect("the schema version reads");
    let (users, collateral, debt, assets, markets): (i64, i64, i64, i64, i64) = conn
        .query_row(
            "SELECT (SELECT COUNT(*) FROM aave_v3_users),              (SELECT COUNT(*) FROM aave_v3_collateral_positions),              (SELECT COUNT(*) FROM aave_v3_debt_positions),              (SELECT COUNT(*) FROM aave_v3_assets),              (SELECT COUNT(*) FROM aave_v3_markets)",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
        )
        .expect("the market scale reads");
    let (cursor_height, cursor_hash): (i64, String) = conn
        .query_row(
            "SELECT last_update_block, last_update_block_hash FROM aave_v3_markets LIMIT 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("the capture stores a cursor");
    Production {
        users,
        collateral,
        debt,
        assets,
        markets,
        cursor_height,
        cursor_hash,
        schema,
    }
}

/// One run registry row, as the probes read it.
#[derive(Debug, Clone)]
struct RunRow {
    run_id: String,
    lifecycle: String,
    stop_reason: Option<String>,
    record_version: i64,
    predecessor: Option<String>,
}

fn run_row(db: &FixtureDb) -> Option<RunRow> {
    let conn = db.lock();
    conn.query_row(
        "SELECT run_id, lifecycle, stop_reason, record_version, predecessor_run_id FROM updater_run_registry ORDER BY rowid DESC LIMIT 1",
        [],
        |row| {
            Ok(RunRow {
                run_id: row.get::<_, i64>(0)?.to_string(),
                lifecycle: row.get(1)?,
                stop_reason: row.get(2)?,
                record_version: row.get(3)?,
                predecessor: row.get::<_, Option<i64>>(4)?.map(|id| id.to_string()),
            })
        },
    )
    .ok()
}

/// The CURRENT stored branch cursor: every startup classifies against the
/// cursor the copy holds now, not the capture's original one.
fn current_cursor(probe: &FixtureDb) -> (i64, String) {
    cursor_row(probe).expect("the copy holds a branch cursor")
}

fn cursor_row(db: &FixtureDb) -> Option<(i64, String)> {
    let conn = db.lock();
    conn.query_row(
        "SELECT last_update_block, last_update_block_hash FROM aave_v3_markets LIMIT 1",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .ok()
}

/// The retained evidence and checkpoint counts, or None when the probe could
/// not read them: an unreadable sample is skipped, never recorded as zero (a
/// zero would silently satisfy every "stays bounded" verdict).
fn evidence_counts(db: &FixtureDb) -> Option<(usize, usize, usize)> {
    let conn = db.lock();
    let count = |table: &str| -> Option<usize> {
        conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
            row.get::<_, i64>(0)
        })
        .ok()
        .and_then(|value| usize::try_from(value).ok())
    };
    Some((
        count("aave_v3_continuous_frames")?,
        count("aave_v3_continuous_deltas")?,
        count("aave_v3_continuous_checkpoints")?,
    ))
}

/// Every relational and evidence row of the market, in a stable order: the
/// byte-identity an atomicity probe compares across a fault window.
fn state_dump(db: &FixtureDb) -> Vec<(String, Vec<String>)> {
    let conn = db.lock();
    [
        "aave_v3_markets",
        "aave_v3_assets",
        "aave_v3_users",
        "aave_v3_collateral_positions",
        "aave_v3_debt_positions",
        "aave_v3_asset_configs",
        "aave_v3_contracts",
        "erc20_tokens",
        "aave_v3_continuous_cursor",
        "aave_v3_continuous_frames",
        "aave_v3_continuous_deltas",
        "aave_v3_continuous_checkpoints",
    ]
    .into_iter()
    .map(|table| {
        let mut statement = conn
            .prepare(&format!("SELECT * FROM {table}"))
            .expect("the table reads");
        let columns = statement.column_count();
        let mut rows = statement.query([]).expect("the rows read");
        let mut out = Vec::new();
        while let Some(row) = rows.next().expect("the row steps") {
            let mut cells = Vec::with_capacity(columns);
            for index in 0..columns {
                cells.push(format!("{:?}", row.get_ref(index).expect("the cell reads")));
            }
            out.push(cells.join("|"));
        }
        out.sort();
        (table.to_string(), out)
    })
    .collect()
}

fn wait_until(
    what: &str,
    deadline: Instant,
    mut probe: impl FnMut() -> bool,
) -> Result<(), String> {
    loop {
        if probe() {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(format!("timed out waiting for {what}"));
        }
        std::thread::sleep(POLL);
    }
}

fn observe(provider: &AlloyProvider) -> Result<Observation, String> {
    get_runtime()
        .block_on(Observation::acquire(&AlloyObservationProvider::new(
            provider.clone(),
        )))
        .map_err(|error| format!("the chain observation could not be acquired: {error}"))
}

fn run_start(now_ms: i64) -> RunStart {
    RunStart {
        mode: Mode::Continuous,
        target_spec: Some(String::from("finalized")),
        family: Some(String::from("aave")),
        pending_action_resolved: false,
        now_ms,
    }
}

/// The chunk-progress sink the catch-up reports into.
#[derive(Default)]
struct Sink {
    chunks: Mutex<Vec<AaveChunkProgress>>,
}

impl ProgressSink for Sink {
    fn report_chunk(&self, progress: &AaveChunkProgress) {
        self.chunks
            .lock()
            .expect("chunk lock")
            .push(progress.clone());
    }
}

/// The startup classification, mirroring the console driver's evidence: one
/// validated observation, the finalized anchor it names, and the stored
/// terminal's own canonical verdict.
fn startup_classify(
    provider: &AlloyProvider,
    cursor: (i64, &str),
) -> Result<
    (
        Observation,
        degenbot_core::canonical_head::ChainAnchor,
        ResumeVerdict,
    ),
    String,
> {
    let observation = observe(provider)?;
    let watermark = observation
        .finalized()
        .ok_or_else(|| String::from("the observation states no finalized watermark"))?;
    let finalized = get_runtime()
        .block_on(resolve_anchor_at(provider, watermark))
        .map_err(|error| format!("the finalized anchor did not resolve: {error}"))?;
    let stored = get_runtime()
        .block_on(provider.get_block_hash_at(u64::try_from(cursor.0).expect("height")))
        .map_err(|error| format!("the stored height did not resolve: {error}"))?;
    let resume = if stored.map(|hash| format!("{hash}")).as_deref() == Some(cursor.1) {
        ResumeVerdict::Canonical
    } else {
        ResumeVerdict::Noncanonical
    };
    Ok((observation, finalized, resume))
}

/// The engine driver: one real run over the copy — classified startup,
/// journal-free catch-up when the classification asks for it, then the
/// following loop (branch proof, recovery, reap, per-block commits) under the
/// shared control. This is the production engine and its typed lifecycle
/// contract; only the chain's answers and the control flags are the harness's.
fn drive_engine_run(shared: &Arc<Shared>, limits: EvidenceLimits) -> Result<String, String> {
    let (db, _state) = AaveUpdaterDb::open(&shared.copy).map_err(|error| error.to_string())?;
    let registry = RunRegistry::new(&shared.copy).map_err(|error| error.to_string())?;
    let projection =
        ProjectionId::aave_market(&shared.copy, shared.market_id).map_err(|e| e.to_string())?;
    let guard = ProjectionWriterGuard::acquire(&shared.copy, &[projection])
        .map_err(|error| format!("the writer fence did not acquire: {error}"))?;
    let starting = StartingWriter::acquire(&db, &registry, guard, &run_start(now_ms()))
        .map_err(|error| format!("the run did not acquire: {error}"))?;
    shared.note_op(|ops| ops.runs_started += 1);

    let cursor = current_cursor(&shared.probe);
    let (observation, finalized, resume) =
        match startup_classify(&shared.provider, (cursor.0, &cursor.1)) {
            Ok(parts) => parts,
            Err(error) => {
                record_start_stop(starting, StopReason::InternalFailure);
                return Err(error);
            }
        };
    let startup = match degenbot_db::sync::StartupObservation::new(observation, finalized, resume) {
        Ok(startup) => startup,
        Err(error) => {
            record_start_stop(starting, StopReason::AnchorUnavailable);
            return Err(format!("the startup evidence would not compose: {error}"));
        }
    };
    let writer = match starting.start(startup, now_ms()) {
        Ok(degenbot_db::sync::StartupOutcome::Continuous(writer)) => writer,
        Ok(degenbot_db::sync::StartupOutcome::CatchUp(writer)) => {
            let spec = CatchUpSpec {
                chunk_size: 4,
                max_block_range: 10_000,
                max_chunks: None,
                verify: VerifyPolicy::default(),
                cancel: Arc::new(AtomicBool::new(false)),
                progress: Arc::new(Sink::default()),
                provider: shared.provider.provider_arc(),
                now_ms: now_ms(),
            };
            match run_aave_catch_up(&db, writer, spec) {
                Ok(baseline) => baseline.writer,
                Err(refusal) => {
                    let (writer, error) = refusal.into_parts();
                    let _ = writer.stop(
                        degenbot_db::sync::RunOutcome {
                            reason: error.stop_reason(),
                            last_error: Some(error.to_string()),
                        },
                        now_ms(),
                    );
                    return Err(format!("the catch-up refused: {error}"));
                }
            }
        }
        Ok(degenbot_db::sync::StartupOutcome::Stopped(outcome)) => {
            return Err(format!(
                "startup stopped the run with {:?}",
                outcome.reason()
            ))
        }
        Err(refusal) => {
            let (writer, error) = refusal.into_parts();
            record_start_stop(writer, error.stop_reason());
            return Err(format!("the startup refused: {error}"));
        }
    };

    let spec = ContinuousEngineSpec {
        max_block_range: 10_000,
        verify: VerifyPolicy::default(),
        cadence: CheckpointCadence::every(CADENCE).expect("a nonzero cadence"),
        limits,
        progress: Arc::new(Sink::default()),
        provider: shared.provider.provider_arc(),
        now_ms: now_ms(),
    };
    let mut engine = get_runtime()
        .block_on(ContinuousBlockEngine::new(&db, writer, spec))
        .map_err(|error| error.to_string())?;
    let mut recover = false;
    let mut reaped: Option<u64> = None;
    loop {
        match shared.control() {
            1 => {
                shared.note_op(|ops| ops.admin_stops += 1);
                let stop = engine
                    .finish(StopReason::AdministrativeStop, now_ms())
                    .map_err(|error| format!("the administrative stop refused: {error}"))?;
                return Ok(format!("stopped: {:?}", stop.reason()));
            }
            2 => {
                std::thread::sleep(POLL);
                continue;
            }
            _ => {}
        }
        let observation = match observe(&shared.provider) {
            Ok(observation) => observation,
            Err(error) => {
                shared.note_op(|ops| ops.faults_rpc += 1);
                eprintln!("updater observation refused: {error}");
                std::thread::sleep(POLL);
                continue;
            }
        };
        let head = u64::try_from(observation.chain_head()).expect("the head is a height");
        let verdict = if recover {
            recover = false;
            degenbot_aave::BranchVerdict::Noncanonical
        } else {
            get_runtime()
                .block_on(engine.check_branch(observation))
                .map_err(|error| format!("the branch proof refused: {error}"))?
        };
        if verdict == degenbot_aave::BranchVerdict::Noncanonical {
            match get_runtime()
                .block_on(engine.recover(observation))
                .map_err(|error| format!("the recovery refused: {error}"))?
            {
                ContinuousRecovery::Recovered(outcome) => {
                    shared.note_op(|ops| ops.recoveries += 1);
                    eprintln!(
                        "updater branch recovered: {} replayed frames, {} replayed deltas",
                        outcome.replayed_frames(),
                        outcome.replayed_deltas()
                    );
                }
                ContinuousRecovery::ResetRequired(reset) => {
                    eprintln!("updater recovery unavailable: {reset}");
                    let stop = engine
                        .finish(StopReason::ResetRequired, now_ms())
                        .map_err(|error| format!("the reset stop refused: {error}"))?;
                    return Ok(format!("reset-required: {reset} ({:?})", stop.reason()));
                }
            }
            continue;
        }
        if let Some(finalized) = observation.finalized() {
            if reaped.is_none_or(|previous| finalized > previous)
                && engine.reap_idle(observation).is_ok()
            {
                reaped = Some(finalized);
            }
        }
        let branch = engine.branch().height();
        if branch >= head {
            std::thread::sleep(POLL);
            continue;
        }
        for number in branch.saturating_add(1)..=head {
            if shared.control() != 0 {
                break;
            }
            let started = Instant::now();
            let terminal = get_runtime()
                .block_on(resolve_anchor_at(&shared.provider, number))
                .map_err(|error| format!("block {number} did not resolve: {error}"))?;
            match get_runtime().block_on(engine.process_block(terminal, observation)) {
                Ok(ContinuousBlockOutcome::Committed(report)) => {
                    shared.note_op(|ops| {
                        ops.blocks_committed += 1;
                        ops.events_applied += report.events_applied() as u64;
                        ops.checkpoints_captured += u64::from(report.checkpoint.is_some());
                    });
                    shared.note_measured(|measured| {
                        measured
                            .commit_ms
                            .push(started.elapsed().as_secs_f64() * 1000.0);
                    });
                }
                Ok(ContinuousBlockOutcome::Paused(pressure)) => {
                    shared.note_op(|ops| ops.cap_pauses += 1);
                    let _ = pressure;
                    break;
                }
                Ok(ContinuousBlockOutcome::RecoveryDue(_)) => {
                    recover = true;
                    break;
                }
                Err(error) => {
                    shared.note_op(|ops| ops.faults_rpc += 1);
                    eprintln!("updater block {number} refused: {error}");
                    break;
                }
            }
        }
    }
}

/// The failure recorder the console driver owns: a run whose startup refused
/// still records its terminal outcome and releases its fence, so no record is
/// ever wedged in `starting`.
fn record_start_stop(mut writer: StartingWriter<'_>, reason: StopReason) {
    let now = now_ms();
    if let Ok(outcome) = writer.request_stop(reason, now) {
        if outcome.stop().is_some() {
            return;
        }
    }
    let _ = writer.finish(now);
}

/// The lifecycle-contract lane: one REAL continuous writer held by this thread,
/// driven through the typed observation rounds the console driver feeds — the
/// finalized-null strike escalation, the spent-attempt `Unavailable` pause, and
/// the canonical resume that never mints a new `RunId`.
fn drive_writer_lane(shared: &Arc<Shared>, notes: &Mutex<Vec<String>>) -> Result<(), String> {
    let (db, _state) = AaveUpdaterDb::open(&shared.copy).map_err(|error| error.to_string())?;
    let registry = RunRegistry::new(&shared.copy).map_err(|error| error.to_string())?;
    let projection =
        ProjectionId::aave_market(&shared.copy, shared.market_id).map_err(|e| e.to_string())?;
    let guard = ProjectionWriterGuard::acquire(&shared.copy, &[projection])
        .map_err(|error| format!("the writer fence did not acquire: {error}"))?;
    let starting = StartingWriter::acquire(&db, &registry, guard, &run_start(now_ms()))
        .map_err(|error| format!("the run did not acquire: {error}"))?;
    shared.note_op(|ops| ops.runs_started += 1);
    let cursor = current_cursor(&shared.probe);
    let (observation, finalized, resume) =
        match startup_classify(&shared.provider, (cursor.0, &cursor.1)) {
            Ok(parts) => parts,
            Err(error) => {
                record_start_stop(starting, StopReason::InternalFailure);
                return Err(error);
            }
        };
    let startup = match degenbot_db::sync::StartupObservation::new(observation, finalized, resume) {
        Ok(startup) => startup,
        Err(error) => {
            record_start_stop(starting, StopReason::AnchorUnavailable);
            return Err(format!("the startup evidence would not compose: {error}"));
        }
    };
    let mut writer = match starting.start(startup, now_ms()) {
        Ok(degenbot_db::sync::StartupOutcome::Continuous(writer)) => writer,
        Ok(degenbot_db::sync::StartupOutcome::CatchUp(writer)) => {
            let spec = CatchUpSpec {
                chunk_size: 4,
                max_block_range: 10_000,
                max_chunks: None,
                verify: VerifyPolicy::default(),
                cancel: Arc::new(AtomicBool::new(false)),
                progress: Arc::new(Sink::default()),
                provider: shared.provider.provider_arc(),
                now_ms: now_ms(),
            };
            match run_aave_catch_up(&db, writer, spec) {
                Ok(baseline) => baseline.writer,
                Err(refusal) => {
                    let (writer, error) = refusal.into_parts();
                    let _ = writer.stop(
                        degenbot_db::sync::RunOutcome {
                            reason: error.stop_reason(),
                            last_error: Some(error.to_string()),
                        },
                        now_ms(),
                    );
                    return Err(format!("the catch-up refused: {error}"));
                }
            }
        }
        Ok(degenbot_db::sync::StartupOutcome::Stopped(outcome)) => {
            return Err(format!("startup stopped with {:?}", outcome.reason()))
        }
        Err(refusal) => {
            let (writer, error) = refusal.into_parts();
            record_start_stop(writer, error.stop_reason());
            return Err(format!("the startup refused: {error}"));
        }
    };
    let run_id = run_row(&shared.probe)
        .expect("the writer lane's own run record")
        .run_id;

    let canonical = |shared: &Arc<Shared>, writer: &mut degenbot_db::sync::ContinuousWriter<'_>| {
        let observation = observe(&shared.provider)?;
        let cursor = i64::try_from(writer.cursor().height().expect("a cursor height"))
            .expect("the cursor is a height");
        let round = CanonicalRound::new(observation, cursor)
            .map_err(|error| format!("the canonical round refused: {error}"))?;
        writer
            .advance(ObservationRound::Canonical(round), now_ms())
            .map_err(|error| format!("the round refused: {error}"))?;
        Ok::<(), String>(())
    };
    canonical(shared, &mut writer)?;
    notes
        .lock()
        .expect("notes")
        .push(format!("writer-lane following under run {run_id}"));

    // Two finalized-null strikes pause the run and the gate refuses; one
    // canonical round resumes it under the SAME RunId.
    shared.chain.clone().finalized(TagAnswer::Null);
    shared.note_op(|ops| ops.faults_finality += 1);
    for strike in 1..=2 {
        let failed = observe(&shared.provider);
        notes.lock().expect("notes").push(format!(
            "finalized-null strike {strike}: observation refused {}",
            failed.is_err()
        ));
        writer
            .advance(ObservationRound::FinalizedUnsupported, now_ms())
            .map_err(|error| format!("the strike refused: {error}"))?;
        shared.note_op(|ops| ops.faults_finality += 1);
    }
    {
        let refusal = probe_admit(shared).expect_err("a paused run blocks new work");
        if refusal.reason != HealthLossReason::Paused {
            return Err(format!(
                "the strike pause refused with {:?}",
                refusal.reason
            ));
        }
        notes.lock().expect("notes").push(format!(
            "strike pause blocked new work with {:?}",
            refusal.reason
        ));
    }
    let resumed_head = u64::try_from(current_cursor(&shared.probe).0).expect("height");
    shared.chain.clone().head(resumed_head + 2, resumed_head);
    canonical(shared, &mut writer)?;
    {
        let row = run_row(&shared.probe).expect("a run row");
        if row.run_id != run_id {
            return Err(format!(
                "the resume minted a new run: {run_id} -> {}",
                row.run_id
            ));
        }
        if row.lifecycle != "following" {
            return Err(format!(
                "the canonical round did not resume Following: {}",
                row.lifecycle
            ));
        }
        notes
            .lock()
            .expect("notes")
            .push(format!("resumed following under the same run {run_id}"));
    }
    if probe_admit(shared).is_err() {
        return Err(String::from("the resumed run does not admit new work"));
    }

    // The spent-attempt class: an observation failure records the typed
    // Unavailable round (Paused, fixed retry), and the canonical round resumes.
    shared.chain.clone().fail("eth_getBlockByNumber");
    shared.note_op(|ops| ops.faults_rpc += 1);
    let mut attempts = 0;
    while attempts < OBSERVE_ATTEMPTS {
        if observe(&shared.provider).is_err() {
            attempts += 1;
        } else {
            break;
        }
    }
    writer
        .advance(ObservationRound::Unavailable, now_ms())
        .map_err(|error| format!("the unavailable round refused: {error}"))?;
    shared.chain.clone().restore("eth_getBlockByNumber");
    canonical(shared, &mut writer)?;
    notes
        .lock()
        .expect("notes")
        .push(String::from("unavailable pause resumed following"));

    // The recovery arm of the contract: the noncanonical round persists
    // `Recovering`, and the gate refuses NEW work for exactly as long as the
    // run records it — the deterministic seam proof beside the engine's own
    // detection-and-recovery pass.
    writer
        .advance(ObservationRound::Noncanonical, now_ms())
        .map_err(|error| format!("the noncanonical round refused: {error}"))?;
    let refusal = probe_admit(shared).expect_err("a recovering run blocks new work");
    if refusal.reason != HealthLossReason::Recovering {
        return Err(format!(
            "the recovery arm refused with {:?}, not the recovering class",
            refusal.reason
        ));
    }
    notes.lock().expect("notes").push(format!(
        "recovering blocked new work with {:?}",
        refusal.reason
    ));
    canonical(shared, &mut writer)?;

    // Three CONSECUTIVE finalized-null cycles exit the run terminal.
    shared.chain.clone().finalized(TagAnswer::Null);
    let mut terminal = false;
    for strike in 1..=3 {
        let _ = observe(&shared.provider);
        let outcome = writer
            .advance(ObservationRound::FinalizedUnsupported, now_ms())
            .map_err(|error| format!("the strike refused: {error}"))?;
        shared.note_op(|ops| ops.faults_finality += 1);
        if let Some(stop) = outcome.stop() {
            terminal = true;
            notes.lock().expect("notes").push(format!(
                "strike {strike} landed the terminal stop: {:?}",
                stop.reason()
            ));
            if stop.reason() != StopReason::FinalizedUnsupported {
                return Err(format!("the terminal reason is {:?}", stop.reason()));
            }
        }
    }
    let restored_head = u64::try_from(current_cursor(&shared.probe).0).expect("height");
    shared.chain.clone().head(restored_head + 2, restored_head);
    if !terminal {
        return Err(String::from(
            "three consecutive finalized-null cycles did not stop the run",
        ));
    }
    let refusal = probe_admit(shared).expect_err("a terminal run blocks new work");
    notes.lock().expect("notes").push(format!(
        "terminal run blocks new work with {:?}",
        refusal.reason
    ));
    Ok(())
}

// ─────────────────────────────────────────────────────────────────────────
// The strategy lanes: the real run_frame work-admission path.
// ─────────────────────────────────────────────────────────────────────────

/// The head one frame pass drives against, or the classification that skipped
/// it. A failed observation never becomes a head.
fn acquire_pass_head(provider: &AlloyProvider) -> PassHead {
    observe(provider).map_or_else(PassHead::skipped, |observation| {
        PassHead::observed(observation.chain_head())
    })
}

/// The strategy lane thread: frames through the real seam until the soak stops
/// them, recording each pass's outcome and wall time.
fn frame_lane(shared: &Arc<Shared>, gated: bool) {
    let provider = Arc::new(shared.provider.clone());
    let mut rt = seam::context(gated.then(|| Arc::clone(&shared.gate)));
    let mut seq: u64 = if gated { 0 } else { 0x8000_0000 };
    while !shared.stop_frames.load(Ordering::SeqCst) {
        seq += 1;
        let ev = seam::frame(seq);
        match acquire_pass_head(&shared.provider) {
            PassHead::Skipped(reason) => shared.note_skipped_frame(&reason),
            PassHead::Observed(head) => {
                let started = Instant::now();
                let outcome =
                    get_runtime().block_on(seam::drive_frame(&mut rt, &provider, head.get(), &ev));
                let elapsed = started.elapsed();
                if gated {
                    shared.note_op(|ops| {
                        if outcome.aave_refused {
                            ops.frames_refused += 1;
                        } else {
                            ops.frames_admitted += 1;
                        }
                    });
                } else {
                    shared.note_op(|ops| ops.frames_pool += 1);
                    if outcome.aave_refused {
                        shared.note_measured(|measured| {
                            measured
                                .health_loss
                                .entry(String::from("pool_lane_refused"))
                                .and_modify(|count| *count += 1)
                                .or_insert(1);
                        });
                    }
                }
                shared.note_driven_frame(elapsed);
            }
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// The lifecycle watcher: samples the run record's lifecycle for the report's
/// observed-set, at the same bounded granularity the probes use.
fn lifecycle_watch(shared: &Arc<Shared>, seen: &Mutex<Vec<String>>) {
    while !shared.stop_frames.load(Ordering::SeqCst) {
        if let Some(row) = run_row(&shared.probe) {
            let mut seen = seen.lock().expect("seen lock");
            if !seen.contains(&row.lifecycle) {
                seen.push(row.lifecycle.clone());
            }
            drop(seen);
            shared.note_measured(|measured| {
                if !measured.lifecycles.contains(&row.lifecycle) {
                    measured.lifecycles.push(row.lifecycle);
                }
            });
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The resource sampler: WAL and whole-database bytes, plus the retained
/// evidence and checkpoint counts the bounds judge.
fn resource_watch(shared: &Arc<Shared>, wal: &Path, shm: &Path) {
    while !shared.stop_frames.load(Ordering::SeqCst) {
        let size = |path: &Path| std::fs::metadata(path).map_or(0, |meta| meta.len());
        let db = size(&shared.copy);
        let wal_bytes = size(wal);
        let shm_bytes = size(shm);
        if let Some((frames, deltas, checkpoints)) = evidence_counts(&shared.probe) {
            shared.note_measured(|measured| {
                measured.wal_max_bytes = measured.wal_max_bytes.max(wal_bytes);
                measured.db_max_bytes = measured
                    .db_max_bytes
                    .max(db.saturating_add(wal_bytes).saturating_add(shm_bytes));
                measured.evidence_rows_max = measured.evidence_rows_max.max(frames + deltas);
                measured.checkpoints_max = measured.checkpoints_max.max(checkpoints);
            });
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The live-chain pump: the scripted head advances WITH the cursor (latest two
/// blocks ahead, finality lagging), so a run always has real work within the lag
/// threshold — exactly the live shape the lifecycle machine's Following edge
/// names. A phase that scripts its own tags turns the pump off.
fn chain_pump(shared: &Arc<Shared>, top: u64, floor: u64) {
    let mut latest = floor + 2;
    while !shared.stop_frames.load(Ordering::SeqCst) {
        if shared.pump_on.load(Ordering::SeqCst) {
            let cursor = u64::try_from(current_cursor(&shared.probe).0).unwrap_or(0);
            // One block per tick, never more than two ahead of the market's own
            // cursor: the run always has real work inside the lag threshold, so
            // the lifecycle machine keeps taking the rounds that settle it in
            // Following — and the window does not drain in one burst.
            latest = latest
                .saturating_add(1)
                .max(cursor.saturating_add(2))
                .min(top);
            // Finality lags three blocks but never drops below the capture's
            // own cursor: the stored Forward anchor must start at or below F0,
            // exactly the plan's baseline rule.
            let finalized = latest
                .saturating_sub(3)
                .max(floor)
                .min(top.saturating_sub(2));
            shared.chain.clone().head(latest, finalized);
        }
        std::thread::sleep(PUMP_INTERVAL);
    }
}

/// The SIGKILL child's own role: a real engine run over the copy under its own
/// scripted chain, armed and then left for the parent to kill. Re-executed from
/// the same binary, so the fence it holds and the process the kernel kills are
/// exactly what the stale-detection clause names.
///
/// # Panics
///
/// When the copy's cursor or stored hash cannot be read or parsed: the child is
/// a harness role over a prepared copy, and a malformed copy is a failed soak.
#[must_use]
pub fn run_engine_child(
    database: &Path,
    blocks: u64,
    ready: &Path,
    reorg_from: Option<u64>,
) -> i32 {
    let probe = open_probe(database);
    let production = read_production(&probe);
    let cursor_height = u64::try_from(production.cursor_height).expect("height");
    let cursor_hash: B256 = production.cursor_hash.parse().expect("a stored hash");
    let mut chain = ScriptedChain::new()
        .headers_over(cursor_height - 1, cursor_height + blocks)
        .anchored_at(cursor_height, cursor_hash);
    if let Some(fork) = reorg_from {
        chain = chain.reorg(fork);
    }
    let chain = chain.head(cursor_height + 3, cursor_height + 1);
    let provider = get_runtime().block_on(chain.provider());
    let shared = Arc::new(Shared {
        copy: database.to_path_buf(),
        probe: probe.clone(),
        market_id: 1,
        provider,
        chain,
        gate: Arc::new(AaveStateGate::new(
            Arc::new(DegenbotDb::open(database).map(|(db, _)| db).expect("db")),
            AaveStateDependency::new([ProjectionId::aave_market(database, 1).expect("scope")])
                .expect("one scope"),
        )),
        control: AtomicU8::new(0),
        stop_frames: AtomicBool::new(true),
        pump_on: AtomicBool::new(false),
        ops: Mutex::new(Ops::default()),
        measured: Mutex::new(Measured::default()),
    });
    let marker = ready.to_path_buf();
    let driver = std::thread::spawn(move || {
        let result = drive_engine_run(&shared, EvidenceLimits::DEFAULT);
        match result {
            Ok(outcome) => eprintln!("child run ended: {outcome}"),
            Err(error) => eprintln!("child run failed: {error}"),
        }
    });
    // Arm the ready marker once THIS process's run is really following: the
    // parent must kill a live writer, not one still starting (and the copy may
    // already hold frames from earlier phases).
    loop {
        if marker.exists() {
            break;
        }
        let following = run_row(&probe).is_some_and(|row| row.lifecycle == "following");
        if following {
            std::fs::write(&marker, b"armed").expect("the ready marker writes");
            break;
        }
        std::thread::sleep(POLL);
    }
    // Park forever: the parent's SIGKILL is this process's only exit.
    loop {
        std::thread::sleep(Duration::from_millis(200));
        if driver.is_finished() {
            return 1;
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────
// The scenario: concurrent phases over one production copy.
// ─────────────────────────────────────────────────────────────────────────

fn verdict(name: &'static str, passed: bool, detail: String) -> Verdict {
    Verdict {
        name,
        passed,
        detail,
    }
}

/// The work-admission seam's own answer: one fresh observation through the
/// gate, exactly what every `run_frame` pass asks first.
fn probe_admit(
    shared: &Arc<Shared>,
) -> Result<PinnedAaveState, degenbot_strategy::aave_state::AaveWorkRefusal> {
    let observation = observe(&shared.provider).expect("the scripted chain states a head");
    shared.gate.admit_new_work(observation)
}

/// Re-splice the scripted window onto the copy's CURRENT stored cursor and set
/// the head tags around it, so every new run's startup anchor check proves the
/// hash the database actually stores.
fn reanchor(shared: &Arc<Shared>, blocks: u64) -> u64 {
    let cursor = current_cursor(&shared.probe);
    let hash: B256 = cursor.1.parse().expect("a stored hash");
    let height = u64::try_from(cursor.0).expect("a chain height");
    shared
        .chain
        .clone()
        .headers_over(height - 1, height + blocks)
        .canonical_branch()
        .anchored_at(height, hash)
        .head(height + 4, height + 2);
    height
}

fn health_loss_labels(trace: &Path) -> BTreeMap<String, usize> {
    let mut counts = BTreeMap::new();
    for event in std::fs::read_to_string(trace)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
    {
        if event["kind"] == "aave_health_loss" {
            let reason = event["reason"].as_str().unwrap_or("?").to_string();
            *counts.entry(reason).or_insert(0usize) += 1;
        }
    }
    counts
}

/// Every refused frame must have ended before any pipeline stage read state:
/// the trace carries its refusal event and NOT ONE frame or stages event under
/// the same hash.
fn refused_frames_clean(trace: &Path) -> (usize, usize) {
    let events: Vec<serde_json::Value> = std::fs::read_to_string(trace)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .collect();
    let mut refused = 0;
    let mut dirty = 0;
    for event in &events {
        if event["kind"] != "aave_work_refused" {
            continue;
        }
        refused += 1;
        let hash = event["tx"].as_str().unwrap_or_default().to_string();
        let leaked = events.iter().any(|other| {
            other.to_string().contains(&hash)
                && (other["kind"] == "frame" || other["kind"] == "stages")
        });
        if leaked {
            dirty += 1;
        }
    }
    (refused, dirty)
}

/// Every completed Aave frame anchored on ITS OWN admitted pin, and every
/// ungated frame carried no pin at all.
fn frame_pin_anchors(trace: &Path) -> (usize, usize, usize) {
    let mut pinned = 0;
    let mut mismatched = 0;
    let mut ungated = 0;
    for line in std::fs::read_to_string(trace).unwrap_or_default().lines() {
        let Ok(event) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if event["kind"] != "stages" {
            continue;
        }
        let head = event["head"].as_i64();
        if event["aave"].is_null() {
            ungated += 1;
            continue;
        }
        pinned += 1;
        if event["aave"]["chain_head"].as_i64() != head {
            mismatched += 1;
        }
    }
    (pinned, mismatched, ungated)
}

/// Atomicity probe: every delta attaches to a committed frame, every frame
/// links to its committed parent, and the branch cursor is the last frame's
/// height.
fn evidence_atomic(db: &FixtureDb) -> Result<(), String> {
    let conn = db.lock();
    let orphan_deltas: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM aave_v3_continuous_deltas d WHERE NOT EXISTS (SELECT 1 FROM aave_v3_continuous_frames f WHERE f.market_id = d.market_id AND f.block_hash = d.frame_hash)",
            [],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())?;
    if orphan_deltas != 0 {
        return Err(format!(
            "{orphan_deltas} deltas attach to no committed frame"
        ));
    }
    let broken_links: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM aave_v3_continuous_frames f JOIN aave_v3_continuous_frames p ON p.market_id = f.market_id AND p.block_number = f.parent_block_number WHERE p.block_hash != f.parent_block_hash",
            [],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())?;
    if broken_links != 0 {
        return Err(format!(
            "{broken_links} frames do not link to their committed parent frame"
        ));
    }
    drop(conn);
    let (cursor, _hash) = cursor_row(db).ok_or_else(|| String::from("no branch cursor"))?;
    let last_frame: Option<i64> = {
        let conn = db.lock();
        conn.query_row(
            "SELECT MAX(block_number) FROM aave_v3_continuous_frames",
            [],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())?
    };
    if let Some(last) = last_frame {
        if last != cursor {
            return Err(format!(
                "the cursor ({cursor}) is not the last frame's height ({last})"
            ));
        }
    }
    Ok(())
}

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut side = path.as_os_str().to_os_string();
    side.push(suffix);
    PathBuf::from(side)
}

fn spawn_engine(
    shared: &Arc<Shared>,
    limits: EvidenceLimits,
) -> std::thread::JoinHandle<Result<String, String>> {
    let shared = Arc::clone(shared);
    std::thread::spawn(move || {
        let result = drive_engine_run(&shared, limits);
        match &result {
            Ok(outcome) => eprintln!("updater run ended: {outcome}"),
            Err(error) => eprintln!("updater run failed: {error}"),
        }
        result
    })
}

fn join_engine(handle: std::thread::JoinHandle<Result<String, String>>) -> Result<String, String> {
    handle
        .join()
        .map_err(|_| String::from("the updater thread panicked"))?
}

/// Join an updater thread that must end on its own (a typed terminal outcome),
/// bounded by the soak's deadline: a run that never ends is a failed soak, not
/// a hung one.
fn join_engine_before(
    handle: std::thread::JoinHandle<Result<String, String>>,
    deadline: Instant,
    what: &str,
) -> Result<String, String> {
    wait_until(what, deadline, || handle.is_finished())?;
    join_engine(handle)
}

fn lifecycle_of(probe: &FixtureDb) -> Option<String> {
    run_row(probe).map(|row| row.lifecycle)
}

/// The concurrent continuous-sync acceptance soak. Runs every phase to its
/// terminal status, asserts each named verdict, and returns the report.
///
/// # Errors
///
/// A [`SoakFailure`] carrying the report it reached and the first unmet
/// clause: a setup/driver error, or any verdict that did not hold.
///
/// # Panics
///
/// On a probe of a fact the scenario has already established (a run record, a
/// cursor, an admission that must be present): each panic names the clause
/// whose precondition broke.
#[expect(
    clippy::result_large_err,
    reason = "the failure carries the whole soak report by design: one artifact, one verdict table"
)]
pub fn run(config: SoakConfig) -> Result<SoakReport, SoakFailure> {
    let started = Instant::now();
    let deadline = started + Duration::from_secs(config.max_seconds);
    let mut verdicts = Vec::new();
    let mut shared_handle: Option<Arc<Shared>> = None;
    let outcome = (|| -> Result<(Ops, Measured), String> {
        let mut seed = Seed(config.seed);
        std::fs::create_dir_all(&config.work_dir).map_err(|error| error.to_string())?;
        let source_fp = file_fingerprint(&config.database);
        let copy = config.work_dir.join("soak.db");
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(sidecar(&copy, suffix));
            let from = sidecar(&config.database, suffix);
            if from.exists() {
                std::fs::copy(&from, sidecar(&copy, suffix)).map_err(|error| error.to_string())?;
            }
        }
        let initial_bytes = std::fs::metadata(&copy)
            .map_err(|error| error.to_string())?
            .len();
        let probe = open_probe(&copy);
        let production = read_production(&probe);
        if production.schema != 13 {
            return Err(format!(
                "the capture is schema v{}, not the v13 production capture",
                production.schema
            ));
        }
        let positions = production.collateral + production.debt;
        if production.users < 10_000 || positions < 10_000 {
            return Err(format!(
                "the capture is not production-market-scale: {} users, {} positions",
                production.users, positions
            ));
        }
        let market_id: i64 = {
            let conn = probe.lock();
            conn.query_row("SELECT id FROM aave_v3_markets LIMIT 1", [], |row| {
                row.get(0)
            })
            .map_err(|error| error.to_string())?
        };
        let cursor_height =
            u64::try_from(production.cursor_height).map_err(|_| String::from("bad cursor"))?;
        let cursor_hash: B256 = production
            .cursor_hash
            .parse()
            .map_err(|_| String::from("the stored cursor hash does not parse"))?;

        let chain = ScriptedChain::new()
            .headers_over(cursor_height - 1, cursor_height + config.blocks)
            .anchored_at(cursor_height, cursor_hash)
            .head(cursor_height + 4, cursor_height + 2);
        let provider = get_runtime().block_on(chain.provider());
        let trace = config.work_dir.join("trace.jsonl");
        let _ = std::fs::remove_file(&trace);
        let mut boot = degenbot_config::BotConfig::default();
        boot.logging.trace_jsonl = Some(trace.clone());
        let _ = degenbot_config::holder::install(Arc::new(boot));
        let db = Arc::new(
            DegenbotDb::open(&copy)
                .map(|(db, _state)| db)
                .map_err(|error| error.to_string())?,
        );
        let scope = ProjectionId::aave_market(&copy, market_id).map_err(|e| e.to_string())?;
        let dependency =
            AaveStateDependency::new([scope.clone()]).map_err(|error| error.to_string())?;
        let gate = Arc::new(AaveStateGate::new(db, dependency));
        let shared = Arc::new(Shared {
            copy: copy.clone(),
            probe: probe.clone(),
            market_id,
            provider,
            chain,
            gate,
            control: AtomicU8::new(0),
            stop_frames: AtomicBool::new(false),
            pump_on: AtomicBool::new(true),
            ops: Mutex::new(Ops::default()),
            measured: Mutex::new(Measured::default()),
        });

        shared_handle = Some(Arc::clone(&shared));
        let gated_lane = {
            let shared = Arc::clone(&shared);
            std::thread::spawn(move || frame_lane(&shared, true))
        };
        let pool_lane = {
            let shared = Arc::clone(&shared);
            std::thread::spawn(move || frame_lane(&shared, false))
        };
        let lifecycle_log = Arc::new(Mutex::new(Vec::new()));
        let watcher = {
            let shared = Arc::clone(&shared);
            let log_handle = Arc::clone(&lifecycle_log);
            std::thread::spawn(move || lifecycle_watch(&shared, &log_handle))
        };
        let sampler = {
            let shared = Arc::clone(&shared);
            let wal = sidecar(&copy, "-wal");
            let shm = sidecar(&copy, "-shm");
            std::thread::spawn(move || resource_watch(&shared, &wal, &shm))
        };
        let pump = {
            let shared = Arc::clone(&shared);
            let top = cursor_height + config.blocks;
            std::thread::spawn(move || chain_pump(&shared, top, cursor_height))
        };

        // ── Phase 1: continuous Following beside concurrent maintenance ──
        let engine = spawn_engine(&shared, EvidenceLimits::DEFAULT);
        wait_until("the first run to reach Following", deadline, || {
            lifecycle_of(&probe).as_deref() == Some("following")
        })?;
        evidence_atomic(&probe)?;
        let pin = probe_admit(&shared).map_err(|refusal| {
            format!("Following + live refused the startup admission: {refusal}")
        })?;
        let pinned_head = pin.anchor().chain_head();
        let pinned_snapshot = pin.scopes()[0].snapshot_block();
        verdicts.push(verdict(
            "following_plus_live_admits_and_pins",
            true,
            format!("admitted pin at head {pinned_head}, snapshot {pinned_snapshot:?}"),
        ));

        shared.note_op(|ops| ops.backups += 1);
        let backup_dst = config.work_dir.join("backup.db");
        let guard = degenbot_db::BackupGuard::acquire(&copy).map_err(|e| e.to_string())?;
        let _report = degenbot_db::backup_database(&guard, &backup_dst, &mut |_| true)
            .map_err(|error| format!("the concurrent backup refused: {error}"))?;
        drop(guard);
        let participant =
            degenbot_db::ParticipantGuard::acquire(&copy).map_err(|e| e.to_string())?;
        let maintenance_during = degenbot_db::MaintenanceGuard::acquire(&copy);
        verdicts.push(verdict(
            "backup_runs_and_maintenance_excludes_participants",
            maintenance_during.is_err() && backup_dst.exists(),
            format!(
                "backup landed at {} bytes; maintenance while writers and participants hold: {:?}",
                std::fs::metadata(&backup_dst).map_or(0, |m| m.len()),
                maintenance_during.err().map(|e| e.to_string())
            ),
        ));
        drop(participant);

        shared.set_control(1);
        let stop_outcome = join_engine_before(engine, deadline, "the administrative stop")?;
        let stopped_row = run_row(&probe).expect("the stopped run's record");
        let stopped_refusal = probe_admit(&shared).expect_err("a stopped run blocks new work");
        verdicts.push(verdict(
            "administrative_stop_is_terminal_and_blocks_new_work",
            stop_outcome.contains("AdministrativeStop")
                && stopped_row.lifecycle == "stopped"
                && stopped_row.stop_reason.as_deref() == Some("administrative_stop")
                && stopped_refusal.reason == HealthLossReason::Stopped,
            format!(
                "{stop_outcome}; record {} / {:?}; gate refuses with {:?}",
                stopped_row.lifecycle, stopped_row.stop_reason, stopped_refusal.reason
            ),
        ));
        let maintenance_after = degenbot_db::MaintenanceGuard::acquire(&copy);
        verdicts.push(verdict(
            "maintenance_admits_after_the_participants_stop",
            maintenance_after.is_ok(),
            String::from("the exclusive hold acquired once the run released participation"),
        ));
        drop(maintenance_after);

        // ── Phase 2: the real evidence-cap instrument, pinned in-flight
        // completion, and recovery back to Following without a new RunId ──
        shared.pump_on.store(true, Ordering::SeqCst);
        shared.set_control(0);
        let engine = spawn_engine(
            &shared,
            EvidenceLimits::new(CAP_PHASE_UNFINALIZED, 256 * 1024 * 1024)
                .expect("a nonzero evidence policy"),
        );
        wait_until("the restarted run to reach Following", deadline, || {
            lifecycle_of(&probe).as_deref() == Some("following")
        })?;
        let run_before = run_row(&probe).expect("a run row").run_id;
        let pin_before = probe_admit(&shared).expect("a following run admits");
        let before_anchor = pin_before.anchor().chain_head();
        let before_snapshot = pin_before.scopes()[0].snapshot_block();
        // Freeze the chain's finality and run the head past the cap: the REAL
        // evidence-cap instrument fires and records Paused.
        shared.pump_on.store(false, Ordering::SeqCst);
        let base = u64::try_from(current_cursor(&shared.probe).0).expect("height");
        let frozen_finality = base.saturating_sub(2);
        let pump_head = base + 8 + seed.below(2);
        shared.chain.clone().head(pump_head, frozen_finality);
        wait_until("the evidence cap to pause the run", deadline, || {
            lifecycle_of(&probe).as_deref() == Some("paused")
        })?;
        let refusal = probe_admit(&shared).expect_err("a paused run blocks new work");
        let pin_unchanged = pin_before.anchor().chain_head() == before_anchor
            && pin_before.scopes()[0].snapshot_block() == before_snapshot;
        verdicts.push(verdict(
            "health_loss_blocks_new_work_and_keeps_the_pin",
            refusal.reason == HealthLossReason::Paused && pin_unchanged,
            format!(
                "refused with {:?} ({}); the in-flight pin still anchors {} at snapshot {:?}",
                refusal.reason, refusal.detail, before_anchor, before_snapshot
            ),
        ));
        shared.chain.clone().head(pump_head, pump_head - 2);
        wait_until("the run to resume after the cap", deadline, || {
            matches!(
                run_row(&probe),
                Some(row) if row.run_id == run_before && row.lifecycle == "following"
            )
        })?;
        shared.pump_on.store(true, Ordering::SeqCst);
        let resumed = probe_admit(&shared);
        verdicts.push(verdict(
            "recovery_back_to_following_without_a_new_run",
            resumed.is_ok(),
            format!(
                "run {run_before} resumed under the same identity; admission {:?}",
                resumed
                    .map(|pin| pin.anchor().chain_head())
                    .map_err(|r| r.reason)
            ),
        ));

        // ── Phase 3: a recoverable reorg, held deterministically at the seam ──
        shared.set_control(2);
        std::thread::sleep(POLL);
        let (branch_height, _branch_hash) = cursor_row(&probe).expect("a branch cursor");
        // The fork replaces the branch's OWN terminal block: above the pumped
        // finalized watermark (so recovery is available).
        let fork = u64::try_from(branch_height).expect("height");
        shared.chain.clone().reorg(fork);
        shared.note_op(|ops| ops.faults_reorg += 1);
        let during = probe_admit(&shared);
        shared.set_control(0);
        let mut window_refusals = Vec::new();
        let recovered = wait_until("the branch recovery to land", deadline, || {
            if let Err(refusal) = probe_admit(&shared) {
                window_refusals.push(refusal.reason);
            }
            let conn = &probe;
            matches!(
                cursor_row(conn),
                Some((cursor, hash))
                    if hash == format!(
                        "{}",
                        replacement_hash(u64::try_from(cursor).unwrap_or(0))
                    )
            ) && matches!(
                run_row(conn),
                Some(row) if row.lifecycle == "following"
            )
        });
        if recovered.is_err() && engine.is_finished() {
            let outcome = join_engine(engine)?;
            return Err(format!("the updater ended during the recovery: {outcome}"));
        }
        recovered?;
        let atomic = evidence_atomic(&probe);
        let after_reorg = probe_admit(&shared);
        let reasons = window_refusals
            .iter()
            .map(|reason| format!("{reason:?}"))
            .collect::<std::collections::BTreeSet<_>>();
        verdicts.push(verdict(
            "reorg_recovery_restores_admission_on_the_replacement_branch",
            after_reorg.is_ok() && atomic.is_ok(),
            format!(
                "pre-detection admission {:?}; refusals seen across the recovery window: {:?}; recovered on the replacement branch; admission {:?}",
                during.map(|pin| pin.anchor().chain_head()).map_err(|r| r.reason),
                reasons,
                after_reorg
                    .map(|pin| pin.anchor().chain_head())
                    .map_err(|r| r.reason)
            ),
        ));

        // ── Phase 4: the typed lifecycle contract under finality/RPC faults ──
        shared.set_control(1);
        let _ = join_engine_before(engine, deadline, "the pre-lane stop")?;
        shared.pump_on.store(false, Ordering::SeqCst);
        let lane_base = u64::try_from(current_cursor(&shared.probe).0).expect("height");
        shared.chain.clone().head(lane_base + 2, lane_base);
        let notes = Mutex::new(Vec::new());
        drive_writer_lane(&shared, &notes)?;
        shared.pump_on.store(true, Ordering::SeqCst);
        let lane_row = run_row(&probe).expect("the writer lane's record");
        let terminal_refusal = probe_admit(&shared).expect_err("a terminal run blocks new work");
        let recovering_proved = notes
            .lock()
            .expect("notes")
            .iter()
            .any(|note| note.starts_with("recovering blocked new work"));
        verdicts.push(verdict(
            "the_recovery_lifecycle_blocks_new_work_at_the_seam",
            recovering_proved,
            String::from(
                "the persisted Recovering lifecycle refused new work at the gate while the run held it",
            ),
        ));
        verdicts.push(verdict(
            "finality_fault_strikes_and_resumes_by_contract",
            lane_row.stop_reason.as_deref() == Some("finalized_unsupported")
                && lane_row.lifecycle == "stopped"
                && terminal_refusal.reason == HealthLossReason::Stopped,
            format!(
                "lane notes: {}; terminal {} / {:?}; gate refuses with {:?}",
                notes.lock().expect("notes").join("; "),
                lane_row.lifecycle,
                lane_row.stop_reason,
                terminal_refusal.reason
            ),
        ));

        // ── Phase 5: SIGKILL / free-fence stale detection, then restart ──
        // The strike record's declared clear first, when it demands one: the
        // guarded administrative clear is what admits the next acquisition.
        let strike_clear = {
            let registry = RunRegistry::new(&copy).map_err(|e| e.to_string())?;
            let projection =
                ProjectionId::aave_market(&copy, market_id).map_err(|e| e.to_string())?;
            registry.acknowledge_updater(&projection, "soak cleared the strike record", now_ms())
        };
        let ready = config.work_dir.join("child.ready");
        let _ = std::fs::remove_file(&ready);
        let args = vec![
            String::from("--role"),
            String::from("engine-child"),
            String::from("--database"),
            copy.to_str()
                .ok_or("the copy path is not utf8")?
                .to_string(),
            String::from("--blocks"),
            config.blocks.to_string(),
            String::from("--ready"),
            ready
                .to_str()
                .ok_or("the ready path is not utf8")?
                .to_string(),
        ];
        let mut child = Command::new(std::env::current_exe().map_err(|e| e.to_string())?)
            .args(&args)
            .spawn()
            .map_err(|error| format!("the engine child did not spawn: {error}"))?;
        wait_until("the child to arm its fence and commit", deadline, || {
            ready.exists()
        })?;
        let held = ProjectionWriterGuard::acquire_with_retry(
            &copy,
            &[ProjectionId::aave_market(&copy, market_id).expect("scope")],
            Duration::ZERO,
        );
        let heartbeat: i64 = probe
            .lock()
            .query_row(
                "SELECT heartbeat_at_ms FROM updater_run_registry ORDER BY rowid DESC LIMIT 1",
                [],
                |row| row.get(0),
            )
            .unwrap_or(0);
        child.kill().map_err(|e| e.to_string())?;
        let _ = child.wait();
        shared.note_op(|ops| ops.sigkills += 1);
        let killed_at = now_ms();
        let dead_row = run_row(&probe).expect("the dead run's record");
        let stale_refusal =
            probe_admit(&shared).expect_err("a SIGKILLed writer fails the fence probe at once");
        let fresh_heartbeat = killed_at.saturating_sub(heartbeat) < 30_000;
        verdicts.push(verdict(
            "sigkill_free_fence_refuses_immediately_on_the_fence_probe",
            stale_refusal.reason == HealthLossReason::Stale && fresh_heartbeat,
            format!(
                "refused with {:?} while the record's heartbeat was {}ms old (the 30s timeout never fired); a mid-run probe was refused as {:?}",
                stale_refusal.reason,
                killed_at.saturating_sub(heartbeat),
                held.err().map(|e| e.to_string())
            ),
        ));
        reanchor(&shared, config.blocks);
        shared.set_control(0);
        let mut engine = spawn_engine(&shared, EvidenceLimits::DEFAULT);
        let restarted = wait_until("the successor run to reach Following", deadline, || {
            lifecycle_of(&probe).as_deref() == Some("following")
        });
        if restarted.is_err() {
            // The dead run's record demands its declared clear: the guarded
            // administrative clear, then the successor again.
            let registry = RunRegistry::new(&copy).map_err(|e| e.to_string())?;
            let projection =
                ProjectionId::aave_market(&copy, market_id).map_err(|e| e.to_string())?;
            registry
                .acknowledge_updater(&projection, "soak cleared the dead run", now_ms())
                .map_err(|error| format!("the guarded clear refused: {error}"))?;
            shared.set_control(1);
            let _ = join_engine_before(engine, deadline, "the refused successor");
            shared.set_control(0);
            engine = spawn_engine(&shared, EvidenceLimits::DEFAULT);
            wait_until("the successor run after the clear", deadline, || {
                lifecycle_of(&probe).as_deref() == Some("following")
            })?;
        }
        let mut successor = probe_admit(&shared);
        let settle = Instant::now() + Duration::from_secs(8);
        while successor.is_err() && Instant::now() < settle {
            std::thread::sleep(POLL);
            successor = probe_admit(&shared);
        }
        let successor_row = run_row(&probe).expect("the successor record");
        verdicts.push(verdict(
            "updater_restart_supersedes_and_admits_again",
            successor.is_ok()
                && successor_row.predecessor.is_some()
                && successor_row.record_version > dead_row.record_version,
            format!(
                "the successor run {} carries predecessor evidence {:?} and admits again: {:?}",
                successor_row.run_id,
                successor_row.predecessor,
                successor
                    .map(|pin| pin.anchor().chain_head())
                    .map_err(|r| r.reason)
            ),
        ));

        // ── Phase 5b: the sustained concurrent window ──
        // Following + frames + a second backup + WAL growth over the declared
        // soak duration: the resource bounds below are measured across real
        // concurrent traffic, not a quiet instant.
        let sustained = Instant::now() + Duration::from_secs(config.soak_seconds);
        let mid_backup = config.work_dir.join("backup-sustained.db");
        let mut backed_up = false;
        while Instant::now() < sustained {
            if !backed_up
                && Instant::now() + Duration::from_secs(config.soak_seconds / 2) >= sustained
            {
                backed_up = true;
                shared.note_op(|ops| ops.backups += 1);
                let guard = degenbot_db::BackupGuard::acquire(&copy).map_err(|e| e.to_string())?;
                let _ = degenbot_db::backup_database(&guard, &mid_backup, &mut |_| true)
                    .map_err(|error| format!("the sustained backup refused: {error}"))?;
            }
            std::thread::sleep(POLL);
        }
        evidence_atomic(&probe)?;
        let sustained_row = run_row(&probe).expect("the sustained run's record");
        verdicts.push(verdict(
            "sustained_concurrent_traffic_stays_coherent",
            sustained_row.lifecycle == "following" && mid_backup.exists(),
            format!(
                "{}s of concurrent Following + frames + backup; run {} in {}; backup at {} bytes",
                config.soak_seconds,
                sustained_row.run_id,
                sustained_row.lifecycle,
                std::fs::metadata(&mid_backup).map_or(0, |m| m.len())
            ),
        ));

        // ── Phase 6: a reorg at the finalized watermark is the typed reset ──
        shared.pump_on.store(false, Ordering::SeqCst);
        let height = reanchor(&shared, config.blocks);
        let extension = height + 4 + seed.below(2);
        shared.chain.clone().head(extension + 1, height + 2);
        wait_until("the branch to extend past the watermark", deadline, || {
            cursor_row(&probe)
                .is_some_and(|(cursor, _)| u64::try_from(cursor).unwrap_or(0) >= extension)
        })?;
        shared.set_control(2);
        std::thread::sleep(POLL);
        let before = state_dump(&probe)
            .into_iter()
            .filter(|(table, _)| table != "aave_v3_markets")
            .collect::<Vec<_>>();
        shared.chain.clone().head(extension + 2, extension);
        shared.chain.clone().reorg(extension);
        shared.note_op(|ops| ops.faults_reorg_watermark += 1);
        shared.set_control(0);
        let reset = join_engine_before(engine, deadline, "the reset stop to land")?;
        let after = state_dump(&probe)
            .into_iter()
            .filter(|(table, _)| table != "aave_v3_markets")
            .collect::<Vec<_>>();
        verdicts.push(verdict(
            "a_reorg_at_the_finalized_watermark_stops_typed_and_moves_nothing",
            reset.contains("reset-required") && before == after,
            format!(
                "{reset}; the market's relational and evidence state (minus the run's own observed-head mirror) is byte-identical across the refused recovery"
            ),
        ));
        // The declared clear: the guarded administrative path that admits the
        // next acquisition after the typed reset.
        let clear = {
            let registry = RunRegistry::new(&copy).map_err(|e| e.to_string())?;
            let projection =
                ProjectionId::aave_market(&copy, market_id).map_err(|e| e.to_string())?;
            registry.acknowledge_updater(&projection, "soak cleared the reset", now_ms())
        };
        shared.set_control(1);
        let engine = spawn_engine(&shared, EvidenceLimits::DEFAULT);
        let final_run = join_engine_before(engine, deadline, "the post-clear run");
        let clear_mismatch = matches!(
            &clear,
            Err(degenbot_db::sync::UpdaterClearError::Coordination(
                degenbot_db::sync::SyncError::ClearMismatch { .. }
            ))
        );
        verdicts.push(verdict(
            "the_declared_clears_are_typed_and_gate_the_next_acquisition",
            strike_clear.is_ok() && clear_mismatch && final_run.is_err(),
            format!(
                "the strike record's ClearUpdater clear landed ({:?}) and its next acquisition ran; the reset-required record refused the wrong clear with the typed mismatch and gated the next acquisition behind its own declared AaveReset runbook: {:?}; next run: {:?}",
                strike_clear
                    .as_ref()
                    .map(|cleared| cleared.acknowledgement().record_version),
                clear.err().map(|error| error.to_string()),
                final_run
            ),
        ));

        shared.stop_frames.store(true, Ordering::SeqCst);
        let _ = gated_lane.join();
        let _ = pool_lane.join();
        let _ = watcher.join();
        let _ = sampler.join();
        let _ = pump.join();

        // ── The concurrent-lane and telemetry verdicts ──
        let (refused, dirty) = refused_frames_clean(&trace);
        verdicts.push(verdict(
            "refused_frames_end_before_pipeline_state_reads",
            refused > 0 && dirty == 0,
            format!("{refused} refused frames, {dirty} leaked a pipeline stage"),
        ));
        let (pinned, mismatched, ungated) = frame_pin_anchors(&trace);
        verdicts.push(verdict(
            "admitted_frames_anchor_on_their_own_pin",
            pinned > 0 && mismatched == 0,
            format!("{pinned} pinned frames, {mismatched} mismatched anchors"),
        ));
        let (stage_records, zero_heads) =
            stage_heads(&std::fs::read_to_string(&trace).unwrap_or_default());
        verdicts.push(verdict(
            "no_frame_or_stage_record_carries_a_zero_head",
            stage_records > 0 && zero_heads == 0,
            format!(
                "{stage_records} stage records, {zero_heads} carried a zero (substituted) head"
            ),
        ));
        let ops = shared.ops.lock().expect("ops").clone();
        let driven_passes = ops.frames_admitted + ops.frames_refused + ops.frames_pool;
        let mut measured = shared.measured.lock().expect("measured").clone();
        let skipped = measured.frames_skipped();
        verdicts.push(verdict(
            "frame_latency_samples_equal_valid_driven_passes",
            u64::try_from(measured.frames_driven()).unwrap_or(u64::MAX) == driven_passes
                && measured.frames_driven() > 0,
            format!(
                "{} latency samples for {driven_passes} valid driven passes ({} admitted + {} refused + {} pool); {skipped} passes skipped by failed observations",
                measured.frames_driven(),
                ops.frames_admitted,
                ops.frames_refused,
                ops.frames_pool
            ),
        ));
        verdicts.push(verdict(
            "pool_only_frames_are_unchanged",
            ops.frames_pool > 0 && ungated > 0,
            format!(
                "{} pool frames driven with no gate and no pin",
                ops.frames_pool
            ),
        ));
        let labels = health_loss_labels(&trace);
        let closed = HealthLossReason::ALL
            .iter()
            .map(|reason| reason.as_str())
            .collect::<Vec<_>>();
        let in_closed_set = labels.keys().all(|label| closed.contains(&label.as_str()));
        let required = ["paused", "stopped", "stale"];
        let all_required = required.iter().all(|name| labels.contains_key(*name));
        verdicts.push(verdict(
            "health_loss_telemetry_is_bounded_and_strategy_visible",
            in_closed_set && all_required,
            format!(
                "labels {} (closed set: {in_closed_set})",
                labels
                    .iter()
                    .map(|(label, count)| format!("{label}={count}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        ));
        measured.health_loss = health_loss_labels(&trace);
        verdicts.push(verdict(
            "checkpoints_and_evidence_stay_bounded",
            measured.checkpoints_max <= 2,
            format!(
                "checkpoints retained peak {}, evidence rows peak {}",
                measured.checkpoints_max, measured.evidence_rows_max
            ),
        ));
        let wal_ok = measured.wal_max_bytes <= config.wal_cap_bytes;
        let growth_ok =
            measured.db_max_bytes <= initial_bytes.saturating_add(config.growth_cap_bytes);
        verdicts.push(verdict(
            "wal_and_database_growth_stay_inside_declared_bounds",
            wal_ok && growth_ok,
            format!(
                "wal peak {} (cap {}) · total peak {} over a {}-byte copy (growth cap {})",
                measured.wal_max_bytes,
                config.wal_cap_bytes,
                measured.db_max_bytes,
                initial_bytes,
                config.growth_cap_bytes
            ),
        ));
        let source_after = file_fingerprint(&config.database);
        verdicts.push(verdict(
            "the_production_capture_is_byte_identical",
            source_after == source_fp,
            format!(
                "source fingerprint ({}, {}) before and after",
                source_fp.0, source_fp.1
            ),
        ));
        Ok((ops, measured))
    })();
    let duration = started.elapsed();
    let copy = config.work_dir.join("soak.db");
    let facts = if copy.exists() {
        shared_handle.as_ref().map_or_else(
            || read_production(&open_probe(&copy)),
            |shared| read_production(&shared.probe),
        )
    } else {
        read_production(&open_probe(&config.database))
    };
    let (ops, measured, failure) = match outcome {
        Ok((ops, measured)) => match verdicts.iter().find(|verdict| !verdict.passed) {
            None => (ops, measured, None),
            Some(verdict) => (
                ops,
                measured,
                Some(format!(
                    "verdict {} FAILED: {}",
                    verdict.name, verdict.detail
                )),
            ),
        },
        Err(error) => {
            let (ops, mut measured) = shared_handle.as_ref().map_or_else(
                || (Ops::default(), Measured::default()),
                |shared| {
                    (
                        shared.ops.lock().expect("ops").clone(),
                        shared.measured.lock().expect("measured").clone(),
                    )
                },
            );
            measured.health_loss = health_loss_labels(&config.work_dir.join("trace.jsonl"));
            (ops, measured, Some(error))
        }
    };
    let report = SoakReport {
        config,
        duration,
        production: facts.render(),
        ops,
        measured,
        verdicts,
    };
    match failure {
        None => Ok(report),
        Some(failure) => Err(SoakFailure { report, failure }),
    }
}
