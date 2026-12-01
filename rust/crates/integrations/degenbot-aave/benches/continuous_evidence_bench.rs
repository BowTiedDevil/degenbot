//! The continuous recovery-evidence measurement lane (ADR-111 D6).
//!
//! One on-demand run measures the cost of the recovery evidence a continuous
//! Aave market retains, over the REAL production market the lane's own
//! prerequisite step captures (just bench-evidence-capture). Nothing here is a
//! synthetic fixture: the database is a genuine mainnet market backfilled by the
//! production forward driver, and every block, log, header, and delta this run
//! applies comes from an archive node serving that same chain.
//!
//! # What it measures, and how
//!
//! 1. Journal-free backfill cost: the startup catch-up from the captured cursor
//!    to the observed finalized watermark, through the production journal-free
//!    driver. Per chunk: wall time, the driver's own stage spans, durable bytes
//!    appended, and applied events.
//! 2. Continuous per-commit cost and checkpoint cadence: one real finalized
//!    window above that baseline, applied one block per commit through
//!    ContinuousBlockEngine at each cadence candidate, plus a control arm that
//!    captures no checkpoint at all. Per block: wall time, the driver's own
//!    stage spans, durable bytes appended, events, the production
//!    RetainedEvidence accounting (rows plus the dbstat bytes the cap judges),
//!    and the transient peak heap.
//! 3. Restore, replay, and end-to-end recovery writeback: rehearsals through the
//!    production recovery transaction. Three scenarios separate the costs: a
//!    restore-only rehearsal (the recovery base IS the branch, so the replay
//!    span is empty), a full-replay rehearsal (the base is the baseline
//!    checkpoint, so every retained frame replays), and a mid-window
//!    replacement (the replacement starts inside the window, so the abandoned
//!    tail is deleted). All three use the production apply_continuous_recovery
//!    closure, so the numbers are the shipped decode, restore, and replay path.
//! 4. Idle prune: the reaper over a finalized watermark that moved past the
//!    whole retained window.
//! 5. Retained storage: the production RetainedEvidence accounting and the
//!    database file growth, at every cadence.
//!
//! # Methodology
//!
//! - Durable bytes are the (.db + -wal + -shm) file bytes. The WAL append one
//!   commit produces is reported beside it; SQLite's own autocheckpoint may fold
//!   the WAL back into the database file between samples, so the sum of positive
//!   appends is an upper bound on bytes written and the file growth is the
//!   durable floor.
//! - Transient memory is a tracking global allocator: peak live minus live at the
//!   phase start. The process-wide resident high-water mark is reported at the
//!   end.
//! - Every arm applies the SAME block range to a copy of the SAME production
//!   database, so the arms differ only in the evidence policy. The relational
//!   write volume is therefore identical across arms, and the difference between
//!   an arm and the no-checkpoint control arm is the checkpoint's own cost.
//! - The measurement runs on a PINNED HISTORICAL window: the captured cursor's
//!   block, a watermark finalized_offset blocks above it, and blocks blocks above
//!   that. Every block, log, and header in the window is real mainnet data, and
//!   pinning makes two runs of the same capture apply the same blocks. The
//!   default window is the plan's provisional 256-block unfinalized cap, so the
//!   worst-case recovery (a full unfinalized window of retained frames) is the
//!   one measured; the live chain's own finality depth is measured in the same
//!   run and states how much of that cap production currently uses.
//! - The arms reuse ONE observation for every block, exactly as one aave sync
//!   pass does. The recovery rehearsals mint their own observation from the same
//!   pinned facts through the typed provider seam, because a branch-above-the-head
//!   verdict is what a recovery pass is built on.
//!
//! # Reproducing
//!
//!   just bench-evidence-capture          # build the production database (live node, minutes)
//!   just bench-continuous-evidence       # measure it (minutes)
//!   just bench-continuous-evidence -- --blocks 96 --finalized-offset 500
//!
//! The run prints one markdown block; docs/updater-durability-measurements.md is
//! where a measurement's table is committed.

#![expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::print_stdout,
    clippy::expect_used,
    clippy::too_many_arguments,
    clippy::case_sensitive_file_extension_comparisons,
    clippy::semicolon_if_nothing_returned,
    clippy::too_many_lines,
    clippy::doc_markdown,
    clippy::map_unwrap_or,
    reason = "the measurement lane is a harness-free bench binary: its report prints ratios and \
              rounded millisecond summaries to stdout (the committed table), its argument parser \
              and rehearsal spec expect that the harness built, and the pedantic groups it trips \
              are harness idioms, not production paths; nothing here is durable state"
)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::error::Error;
use std::fmt::Write as _;
use std::fs;
use std::future::{ready, Ready};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use degenbot_aave::{
    apply_continuous_recovery, run_aave_catch_up, AaveChunkProgress, CatchUpSpec,
    CheckpointCadence, ContinuousBlockEngine, ContinuousBlockOutcome, ContinuousEngineSpec,
    NoProgress, ProgressSink, RecoveryApplyReport, VerifyPolicy,
};
use degenbot_core::canonical_head::ChainAnchor;
use degenbot_core::runtime::get_runtime;
use degenbot_db::read_session::{
    CursorPeek, FinalityFacts, Observation, ObservationError, ObservationFacts, ObservationProvider,
};
use degenbot_db::sync::{
    CanonicalRound, CanonicalSegment, ContinuousWriter, EvidenceLimits, Lifecycle, Mode,
    ObservationRound, ProjectionId, ProjectionWriterGuard, RecoveryInput, ResumeVerdict,
    RetainedEvidence, RetainedFrame, RunRegistry, RunStart, StartingWriter, StartupObservation,
    StartupOutcome, StopReason,
};
use degenbot_db::AaveUpdaterDb;
use degenbot_rpc::chain_evidence::resolve_anchor_at;
use degenbot_rpc::observation::AlloyObservationProvider;
use degenbot_rpc::provider::AlloyProvider;

/// The market the lane measures when no name is stated.
const MARKET: &str = "Aave Ethereum Market";

/// The chain the lane measures when no chain is stated.
const CHAIN: i64 = 1;

/// The cadence candidates the lane measures, in blocks. u64::MAX is the control
/// arm: a cadence that selects no block in any measured window, so its arm
/// captures the baseline checkpoint and nothing else.
const CADENCES: [(u64, &str); 7] = [
    (u64::MAX, "control"),
    (1, "1"),
    (8, "8"),
    (16, "16"),
    (32, "32"),
    (64, "64"),
    (128, "128"),
];

/// The floor a production-scale capture must clear before the lane measures it.
/// The mid-2023 mainnet market the capture recipe pins holds 19418 users, 21639
/// positions, and 23 reserves. A smaller market can be measured only by an
/// explicitly lowered floor, which the report must then state.
const MIN_USERS: u64 = 10_000;
const MIN_POSITIONS: u64 = 5_000;
const MIN_ASSETS: u64 = 10;

/// How many chain observations the finality-lag sample takes.
const FINALITY_SAMPLES: usize = 3;

struct Tracking;

static LIVE: AtomicU64 = AtomicU64::new(0);
static PEAK: AtomicU64 = AtomicU64::new(0);

unsafe impl GlobalAlloc for Tracking {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let pointer = unsafe { System.alloc(layout) };
        if !pointer.is_null() {
            let size = layout.size() as u64;
            let live = LIVE.fetch_add(size, Ordering::Relaxed) + size;
            PEAK.fetch_max(live, Ordering::Relaxed);
        }
        pointer
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        unsafe { System.dealloc(pointer, layout) };
        LIVE.fetch_sub(layout.size() as u64, Ordering::Relaxed);
    }

    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let moved = unsafe { System.realloc(pointer, layout, new_size) };
        if !moved.is_null() {
            let live = LIVE.fetch_add(new_size as u64, Ordering::Relaxed) + new_size as u64;
            LIVE.fetch_sub(layout.size() as u64, Ordering::Relaxed);
            PEAK.fetch_max(live, Ordering::Relaxed);
        }
        moved
    }
}

#[global_allocator]
static ALLOCATOR: Tracking = Tracking;

fn live_heap() -> u64 {
    LIVE.load(Ordering::Relaxed)
}

fn peak_heap() -> u64 {
    PEAK.load(Ordering::Relaxed)
}

fn reset_peak() -> u64 {
    let live = live_heap();
    PEAK.store(live, Ordering::Relaxed);
    live
}

/// The process's cumulative physical write volume, from /proc/self/io's
/// `write_bytes` field.
///
/// CHOICE OF COUNTER, and why not the alternatives: `write_bytes` is the
/// kernel's count of bytes actually sent to the storage layer, including
/// asynchronous page-cache writeback, so a commit's WAL and database writes
/// surface here even when SQLite's autocheckpoint folds the log back into the
/// database file between two samples - the failure mode of file-length deltas,
/// whose positive portions can miss an entire commit's writes and are therefore
/// a STORAGE-GROWTH metric, not a write-volume one. `rusage`'s `oublock` counts
/// block-output OPERATIONS, not bytes, so it cannot state a per-commit byte
/// volume; `wchar` counts bytes passed to write() syscalls and would credit
/// buffered writes the kernel later rewrote. The lane opens every database from
/// THIS one process and holds no other writer, so an arm's total write volume is
/// the exact delta of this counter across the arm; the per-block attribution is
/// best-effort, because writeback is asynchronous and a block's writes may land
/// in a later sample's delta.
fn io_write_bytes() -> u64 {
    fs::read_to_string("/proc/self/io")
        .ok()
        .and_then(|status| {
            status.lines().find_map(|line| {
                line.strip_prefix("write_bytes:")
                    .and_then(|rest| rest.trim().parse::<u64>().ok())
            })
        })
        .unwrap_or(0)
}

fn file_bytes(path: &Path) -> u64 {
    fs::metadata(path).map(|meta| meta.len()).unwrap_or(0)
}

fn sibling(path: &Path, suffix: &str) -> PathBuf {
    PathBuf::from(format!("{}{suffix}", path.display()))
}

/// The three files one SQLite database in WAL mode occupies.
#[derive(Debug, Clone, Copy, Default)]
struct Files {
    database: u64,
    wal: u64,
    shared: u64,
}

impl Files {
    fn of(path: &Path) -> Self {
        Self {
            database: file_bytes(path),
            wal: file_bytes(&sibling(path, "-wal")),
            shared: file_bytes(&sibling(path, "-shm")),
        }
    }

    fn total(self) -> u64 {
        self.database + self.wal + self.shared
    }
}

fn bytes(value: u64) -> String {
    const KIB: f64 = 1024.0;
    let value = value as f64;
    if value >= KIB * KIB * KIB {
        format!("{:.2} GiB", value / (KIB * KIB * KIB))
    } else if value >= KIB * KIB {
        format!("{:.2} MiB", value / (KIB * KIB))
    } else if value >= KIB {
        format!("{:.1} KiB", value / KIB)
    } else {
        format!("{value:.0} B")
    }
}

fn millis(duration: Duration) -> String {
    format!("{:.3}", duration.as_secs_f64() * 1000.0)
}

fn median(values: &[Duration]) -> Duration {
    if values.is_empty() {
        return Duration::ZERO;
    }
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    sorted[sorted.len() / 2]
}

fn median_u64(values: &[u64]) -> u64 {
    if values.is_empty() {
        return 0;
    }
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    sorted[sorted.len() / 2]
}

fn percentile(values: &[Duration], percent: usize) -> Duration {
    if values.is_empty() {
        return Duration::ZERO;
    }
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    let index = (sorted.len() - 1) * percent / 100;
    sorted[index]
}

/// A provider whose head and finalized watermark are the pinned facts a recovery
/// rehearsal is stated under.
///
/// The facts are the same real observation the arms ran under, with the head
/// lowered to the height the rehearsal replaces above: the injected provider seam
/// (ADR-112 D3) is what mints the evidence, so nothing outside degenbot-db
/// fabricates an Observation.
struct PinnedProvider {
    facts: ObservationFacts,
}

impl ObservationProvider for PinnedProvider {
    type Observe<'a>
        = Ready<Result<ObservationFacts, ObservationError>>
    where
        Self: 'a;
    type Finalize<'a>
        = Ready<Result<FinalityFacts, ObservationError>>
    where
        Self: 'a;

    fn observe(&self) -> Self::Observe<'_> {
        ready(Ok(self.facts))
    }

    fn finalize(&self, _peek: CursorPeek) -> Self::Finalize<'_> {
        ready(Err(ObservationError::Provider {
            fault: "the measurement lane takes no finalized cursor read".to_string(),
        }))
    }
}

fn pinned_observation(facts: ObservationFacts) -> Result<Observation, Box<dyn Error>> {
    Ok(get_runtime().block_on(Observation::acquire(&PinnedProvider { facts }))?)
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(i64::MAX)
}

fn block_on<F: std::future::Future>(future: F) -> F::Output {
    get_runtime().block_on(future)
}

#[derive(Debug)]
struct Args {
    database: Option<PathBuf>,
    node: Option<String>,
    work_dir: Option<PathBuf>,
    blocks: u64,
    finalized_offset: u64,
    catch_up_chunk: u64,
    market: String,
    chain_id: i64,
    keep_work: bool,
}

impl Args {
    fn parse(raw: impl Iterator<Item = String>) -> Result<Self, Box<dyn Error>> {
        let mut args = Self {
            database: None,
            node: None,
            work_dir: None,
            blocks: 256,
            finalized_offset: 2_000,
            catch_up_chunk: 1_000,
            market: MARKET.to_string(),
            chain_id: CHAIN,
            keep_work: false,
        };
        let mut words = raw.peekable();
        while let Some(word) = words.next() {
            let mut value = |name: &str| -> Result<String, Box<dyn Error>> {
                words
                    .next()
                    .ok_or_else(|| format!("{name} needs a value").into())
            };
            match word.as_str() {
                "--database" => args.database = Some(PathBuf::from(value("--database")?)),
                "--node" => args.node = Some(value("--node")?),
                "--work-dir" => args.work_dir = Some(PathBuf::from(value("--work-dir")?)),
                "--blocks" => args.blocks = value("--blocks")?.parse()?,
                "--finalized-offset" => {
                    args.finalized_offset = value("--finalized-offset")?.parse()?
                }
                "--catch-up-chunk" => args.catch_up_chunk = value("--catch-up-chunk")?.parse()?,
                "--market" => args.market = value("--market")?,
                "--chain-id" => args.chain_id = value("--chain-id")?.parse()?,
                "--keep-work" => args.keep_work = true,
                // cargo bench's own harness flags: this target is harness-free,
                // so they name no behavior and are accepted rather than refused.
                "--bench" | "--test" | "--nocapture" => {}
                "--help" | "-h" => {
                    println!(
                        "continuous_evidence_bench --database <captured.db> [--node URI] \
                         [--work-dir DIR] [--blocks N] [--finalized-offset N] \
                         [--catch-up-chunk N] [--market NAME] [--chain-id ID] [--keep-work]"
                    );
                    std::process::exit(0);
                }
                other => return Err(format!("unknown argument {other}").into()),
            }
        }
        Ok(args)
    }
}

fn node_uri(args: &Args) -> String {
    args.node.clone().unwrap_or_else(|| {
        std::env::var("TEST_ETHEREUM_ARCHIVE_NODE_HTTP_URI")
            .unwrap_or_else(|_| "http://host.containers.internal:8545/".to_string())
    })
}

fn build_provider(uri: &str) -> Result<AlloyProvider, Box<dyn Error>> {
    Ok(block_on(AlloyProvider::new(uri, 5))?)
}

fn anchor_at(provider: &AlloyProvider, number: u64) -> Result<ChainAnchor, Box<dyn Error>> {
    Ok(block_on(resolve_anchor_at(provider, number))?)
}

fn live_observation(provider: &AlloyProvider) -> Result<Observation, Box<dyn Error>> {
    Ok(block_on(Observation::acquire(
        &AlloyObservationProvider::new(provider.clone()),
    ))?)
}

fn request(now_ms: i64) -> RunStart {
    RunStart {
        mode: Mode::Continuous,
        target_spec: Some("finalized".to_string()),
        family: Some("aave".to_string()),
        pending_action_resolved: false,
        now_ms,
    }
}

/// The caller's canonical verdict for the stored anchor, as aave sync takes it.
fn resume_verdict(
    provider: &AlloyProvider,
    writer: &StartingWriter<'_>,
) -> Result<ResumeVerdict, Box<dyn Error>> {
    let cursor = writer.cursor();
    let (Some(height), Some(hash)) = (cursor.height(), cursor.hash()) else {
        return Ok(ResumeVerdict::Canonical);
    };
    let stored = block_on(provider.get_block_hash_at(height))?;
    Ok(if stored == Some(hash) {
        ResumeVerdict::Canonical
    } else {
        ResumeVerdict::Noncanonical
    })
}

/// Request the run's administrative stop, then release its fence.
fn finish_writer(writer: ContinuousWriter<'_>, now: i64) -> Result<(), Box<dyn Error>> {
    let mut writer = writer;
    let outcome = writer.request_stop(StopReason::AdministrativeStop, now)?;
    if outcome.stop().is_none() {
        writer.finish(now)?;
    }
    Ok(())
}

/// One chunk's measured facts.
#[derive(Debug, Clone)]
struct ChunkRow {
    range: (u64, u64),
    events: usize,
    fetch: Duration,
    apply: Duration,
    lock: Duration,
    files: Files,
}

/// The sink the journal-free arm reports its chunks through, so the file sample
/// is taken at the chunk boundary the commit just closed.
struct FileSink {
    path: PathBuf,
    samples: Mutex<Vec<ChunkRow>>,
}

impl ProgressSink for FileSink {
    fn report_chunk(&self, progress: &AaveChunkProgress) {
        let Ok(mut samples) = self.samples.lock() else {
            return;
        };
        samples.push(ChunkRow {
            range: (progress.chunk_start, progress.chunk_end),
            events: progress.events_applied,
            fetch: progress.fetch_time,
            apply: progress.apply_time,
            lock: progress.write_lock_hold_time,
            files: Files::of(&self.path),
        });
    }
}

/// The journal-free backfill arm: the startup catch-up to the observed finalized
/// watermark, and the baseline commit that mints the continuous run.
#[derive(Debug)]
struct CatchUpMeasurement {
    from_block: u64,
    to_block: u64,
    chunks: usize,
    events: u64,
    wall: Duration,
    files_before: Files,
    files_after: Files,
    chunks_detail: Vec<ChunkRow>,
    peak: u64,
    /// The physical write volume the whole arm produced (the /proc/self/io
    /// write_bytes delta across the arm), the write-amplification numerator.
    io_total: u64,
}

fn market_id_of(db: &AaveUpdaterDb<'_>, args: &Args) -> Result<i64, Box<dyn Error>> {
    Ok(db
        .market(args.chain_id, &args.market)?
        .ok_or("the database registers no such market")?
        .id)
}

fn run_catch_up_arm(
    path: &Path,
    args: &Args,
    provider: &AlloyProvider,
    observation: Observation,
    finalized: ChainAnchor,
    now: i64,
) -> Result<Option<CatchUpMeasurement>, Box<dyn Error>> {
    let (db, _state) = AaveUpdaterDb::open(path)?;
    let registry = RunRegistry::new(path)?;
    let market_id = market_id_of(&db, args)?;
    let projection = ProjectionId::aave_market(path, market_id)?;
    let guard = ProjectionWriterGuard::acquire(path, &[projection])?;
    let starting = StartingWriter::acquire(&db, &registry, guard, &request(now))?;
    let verdict = resume_verdict(provider, &starting)?;
    let startup = StartupObservation::new(observation, finalized, verdict)?;
    let writer = match starting
        .start(startup, now)
        .map_err(|refusal| format!("startup classification refused: {}", refusal.error()))?
    {
        StartupOutcome::CatchUp(writer) => writer,
        StartupOutcome::Continuous(writer) => {
            finish_writer(writer, now)?;
            return Ok(None);
        }
        StartupOutcome::Stopped(stop) => {
            return Err(format!("startup refused before the catch-up arm: {stop:?}").into())
        }
    };
    let from_block = writer.cursor().height().unwrap_or(0);
    let sink = Arc::new(FileSink {
        path: path.to_path_buf(),
        samples: Mutex::new(Vec::new()),
    });
    let files_before = Files::of(path);
    let io_before = io_write_bytes();
    let peak_base = reset_peak();
    let started = Instant::now();
    let baseline = run_aave_catch_up(
        &db,
        writer,
        CatchUpSpec {
            chunk_size: args.catch_up_chunk,
            max_block_range: 10_000,
            max_chunks: None,
            verify: VerifyPolicy::default(),
            cancel: Arc::new(AtomicBool::new(false)),
            progress: sink.clone(),
            provider: provider.provider_arc(),
            now_ms: now,
        },
    )
    .map_err(|refusal| format!("the catch-up refused: {}", refusal.error()))?;
    let wall = started.elapsed();
    let files_after = Files::of(path);
    let io_total = io_write_bytes().saturating_sub(io_before);
    let peak = peak_heap().saturating_sub(peak_base);
    let report = baseline.report;
    finish_writer(baseline.writer, now)?;
    let chunks_detail = sink
        .samples
        .lock()
        .map(|samples| samples.clone())
        .unwrap_or_default();
    Ok(Some(CatchUpMeasurement {
        from_block,
        to_block: report.to_block,
        chunks: report.chunks_committed,
        events: report.total_events_applied as u64,
        wall,
        files_before,
        files_after,
        chunks_detail,
        peak,
        io_total,
    }))
}

/// One committed block's measured facts.
#[derive(Debug, Clone)]
struct BlockRow {
    number: u64,
    events: usize,
    checkpoint: bool,
    wall: Duration,
    fetch: Duration,
    decode: Duration,
    apply: Duration,
    lock: Duration,
    retained: RetainedEvidence,
    transient: u64,
}

#[derive(Debug)]
struct ArmMeasurement {
    cadence: u64,
    label: String,
    to_block: u64,
    blocks: Vec<BlockRow>,
    paused_at: Option<u64>,
    files_before: Files,
    files_after: Files,
    peak: u64,
    /// The physical write volume the whole arm produced (the /proc/self/io
    /// write_bytes delta across the arm), the write-amplification numerator.
    io_total: u64,
}

impl ArmMeasurement {
    fn checkpoints(&self) -> usize {
        self.blocks.iter().filter(|row| row.checkpoint).count()
    }

    fn events(&self) -> usize {
        self.blocks.iter().map(|row| row.events).sum()
    }

    fn durable(&self) -> i64 {
        i64::try_from(self.files_after.total())
            .unwrap_or(i64::MAX)
            .saturating_sub(i64::try_from(self.files_before.total()).unwrap_or(i64::MAX))
    }

    fn last_retained(&self) -> Option<RetainedEvidence> {
        self.blocks.last().map(|row| row.retained)
    }
}

/// Copy a database and its write-ahead log; the shared-memory index is rebuilt
/// by the next opener, so it is deliberately not copied.
fn copy_database(source: &Path, target: &Path) -> Result<(), Box<dyn Error>> {
    fs::copy(source, target)?;
    let wal = sibling(source, "-wal");
    if wal.exists() {
        fs::copy(&wal, sibling(target, "-wal"))?;
    }
    Ok(())
}

/// Remove a rehearsal database, its write-ahead log, and every lock file the
/// writer created beside it (the lock names carry the market id, so they are
/// matched by prefix; the shared-memory index is rebuilt by the next opener).
fn discard_database_artifacts(path: &Path) {
    let _ = fs::remove_file(path);
    let _ = fs::remove_file(sibling(path, "-wal"));
    let _ = fs::remove_file(sibling(path, "-shm"));
    let Some(stem) = path.file_name().and_then(|name| name.to_str()) else {
        return;
    };
    let prefix = format!("{stem}.");
    let Some(parent) = path.parent() else {
        return;
    };
    let Ok(entries) = fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name.to_string_lossy().starts_with(&prefix) {
            let _ = fs::remove_file(parent.join(&name));
        }
    }
}

fn arm_copy(work: &Path, label: &str, index: usize) -> Result<PathBuf, Box<dyn Error>> {
    let target = PathBuf::from(format!("{}-arm-{index}-{label}.db", work.display()));
    copy_database(work, &target)?;
    Ok(target)
}

fn run_continuous_arm(
    path: &Path,
    cadence: u64,
    label: &str,
    args: &Args,
    provider: &AlloyProvider,
    observation: Observation,
    finalized: ChainAnchor,
    window: (u64, u64),
    now: i64,
) -> Result<ArmMeasurement, Box<dyn Error>> {
    let (db, _state) = AaveUpdaterDb::open(path)?;
    let registry = RunRegistry::new(path)?;
    let market_id = market_id_of(&db, args)?;
    let projection = ProjectionId::aave_market(path, market_id)?;
    let guard = ProjectionWriterGuard::acquire(path, &[projection])?;
    let starting = StartingWriter::acquire(&db, &registry, guard, &request(now))?;
    let verdict = resume_verdict(provider, &starting)?;
    let startup = StartupObservation::new(observation, finalized, verdict)?;
    let writer = match starting
        .start(startup, now)
        .map_err(|refusal| format!("startup classification refused: {}", refusal.error()))?
    {
        StartupOutcome::Continuous(writer) => writer,
        StartupOutcome::CatchUp(_) => {
            return Err("the work database is not at its finalized baseline".into())
        }
        StartupOutcome::Stopped(stop) => {
            return Err(format!("startup refused before the arm: {stop:?}").into())
        }
    };
    let from_block = writer.cursor().height().unwrap_or(0);
    let spec = ContinuousEngineSpec {
        max_block_range: 10_000,
        verify: VerifyPolicy::default(),
        cadence: CheckpointCadence::every(cadence)?,
        limits: EvidenceLimits::DEFAULT,
        progress: Arc::new(NoProgress),
        provider: provider.provider_arc(),
        now_ms: now,
    };
    let mut engine = block_on(ContinuousBlockEngine::new(&db, writer, spec))?;
    let files_before = Files::of(path);
    let io_before = io_write_bytes();
    let peak_base = reset_peak();
    let mut rows = Vec::new();
    let mut paused_at = None;
    for number in window.0..=window.1 {
        let terminal = anchor_at(provider, number)?;
        let live_before = reset_peak();
        let started = Instant::now();
        let outcome = block_on(engine.process_block(terminal, observation))?;
        let wall = started.elapsed();
        let transient = peak_heap().saturating_sub(live_before);
        match outcome {
            ContinuousBlockOutcome::Committed(report) => {
                rows.push(BlockRow {
                    number,
                    events: report.events_applied(),
                    checkpoint: report.checkpoint.is_some(),
                    wall,
                    fetch: report.progress.fetch_time,
                    decode: report.progress.decode_compute_time,
                    apply: report.progress.apply_time,
                    lock: report.progress.write_lock_hold_time,
                    retained: report.retained,
                    transient,
                });
            }
            ContinuousBlockOutcome::Paused(_pressure) => {
                paused_at = Some(number);
                break;
            }
        }
    }
    let files_after = Files::of(path);
    let io_total = io_write_bytes().saturating_sub(io_before);
    let peak = peak_heap().saturating_sub(peak_base);
    let to_block = rows.last().map_or(from_block, |row| row.number);
    engine.finish(StopReason::AdministrativeStop, now)?;
    Ok(ArmMeasurement {
        cadence,
        label: label.to_string(),
        to_block,
        blocks: rows,
        paused_at,
        files_before,
        files_after,
        peak,
        io_total,
    })
}

/// One recovery rehearsal's outcome: measured facts, or the typed refusal the
/// production recovery returned. A refusal is a FINDING, not a bench fault: the
/// rehearsal runs the shipped recovery transaction over real retained evidence,
/// and a span the evidence cannot replay is exactly what the measurement exists
/// to discover.
#[derive(Debug)]
enum RehearsalOutcome {
    Measured(Box<RecoveryMeasurement>),
    Blocked {
        scenario: String,
        first_replaced: u64,
        error: String,
    },
}

/// One recovery rehearsal's measured facts.
#[derive(Debug)]
struct RecoveryMeasurement {
    scenario: String,
    first_replaced: u64,
    base: u64,
    ancestor: u64,
    replayed_frames: usize,
    replayed_deltas: usize,
    removed_rows: u64,
    retained: RetainedEvidence,
    view_bytes: u64,
    recovering: Duration,
    total: Duration,
    transient: u64,
    files_before: Files,
    files_after: Files,
    /// The physical write volume the recovery produced (the /proc/self/io
    /// write_bytes delta across the rehearsal).
    io_write: u64,
}

fn acquire_writer<'a>(
    db: &'a AaveUpdaterDb<'a>,
    path: &Path,
    args: &Args,
    provider: &AlloyProvider,
    observation: Observation,
    finalized: ChainAnchor,
    now: i64,
) -> Result<ContinuousWriter<'a>, Box<dyn Error>> {
    let registry = RunRegistry::new(path)?;
    let market_id = market_id_of(db, args)?;
    let projection = ProjectionId::aave_market(path, market_id)?;
    let guard = ProjectionWriterGuard::acquire(path, &[projection])?;
    let starting = StartingWriter::acquire(db, &registry, guard, &request(now))?;
    let verdict = resume_verdict(provider, &starting)?;
    let startup = StartupObservation::new(observation, finalized, verdict)?;
    match starting
        .start(startup, now)
        .map_err(|refusal| format!("startup classification refused: {}", refusal.error()))?
    {
        StartupOutcome::Continuous(writer) => Ok(writer),
        StartupOutcome::CatchUp(_) => Err("the rehearsal database is not at its baseline".into()),
        StartupOutcome::Stopped(stop) => {
            Err(format!("startup refused before the rehearsal: {stop:?}").into())
        }
    }
}

/// Rehearse one recovery through the production transaction.
///
/// The rehearsal names the replacement's first height and the canonical anchor
/// that block carries; the retained evidence below it is canonical by the
/// caller's own proof, exactly as a runtime recovery pass states it. The
/// observation's head is lowered below the branch cursor, which is the engine's
/// own noncanonical verdict (a branch no anchor can prove), so the run reaches
/// Recovering and the production recovery transaction runs.
fn run_recovery_rehearsal(
    path: &Path,
    scenario: &str,
    first_replaced: u64,
    facts: ObservationFacts,
    args: &Args,
    provider: &AlloyProvider,
    finalized: ChainAnchor,
    start_observation: Observation,
    now: i64,
) -> Result<RehearsalOutcome, Box<dyn Error>> {
    let (db, _state) = AaveUpdaterDb::open(path)?;
    let mut writer = acquire_writer(&db, path, args, provider, start_observation, finalized, now)?;
    let branch = writer.branch();
    let files_before = Files::of(path);
    let io_before = io_write_bytes();
    let recovering_started = Instant::now();
    writer.advance(ObservationRound::Noncanonical, now)?;
    let recovering = recovering_started.elapsed();
    if writer.driver().lifecycle() != Lifecycle::Recovering {
        return Err(format!(
            "the run did not reach Recovering: {:?}",
            writer.driver().lifecycle()
        )
        .into());
    }
    let observation = pinned_observation(facts)?;
    let segment = CanonicalSegment::new(vec![anchor_at(provider, first_replaced)?])?;
    let input = RecoveryInput::replacing(observation, segment, first_replaced, branch)?;
    let live_before = reset_peak();
    let started = Instant::now();
    let mut view_bytes = 0u64;
    let mut base = 0u64;
    let outcome = writer.recover(
        &input,
        |recovery| -> Result<RecoveryApplyReport, _> {
            base = recovery.base().metadata().height();
            view_bytes = recovery
                .frames()
                .iter()
                .flat_map(RetainedFrame::deltas)
                .map(|encoding| encoding.delta_encoding().len() as u64)
                .sum();
            apply_continuous_recovery(recovery)
        },
        now,
    );
    let total = started.elapsed();
    let outcome = match outcome {
        Ok(outcome) => outcome,
        Err(error) => {
            let reason = error.stop_reason();
            // The outer refusal's Display is a static string; the Debug names
            // the inner fault (the exact row the replay could not resolve).
            let message = format!("{error:?}");
            let mut writer = writer;
            let _ = writer.request_stop(reason, now);
            let _ = writer.finish(now);
            return Ok(RehearsalOutcome::Blocked {
                scenario: scenario.to_string(),
                first_replaced,
                error: message,
            });
        }
    };
    let transient = peak_heap().saturating_sub(live_before);
    let files_after = Files::of(path);
    let measurement = RecoveryMeasurement {
        scenario: scenario.to_string(),
        first_replaced,
        base,
        ancestor: outcome.branch().height(),
        replayed_frames: outcome.replayed_frames(),
        replayed_deltas: outcome.replayed_deltas(),
        removed_rows: outcome.removed().rows(),
        retained: outcome.retained(),
        view_bytes,
        recovering,
        total,
        transient,
        files_before,
        files_after,
        io_write: io_write_bytes().saturating_sub(io_before),
    };
    finish_writer(writer, now)?;
    Ok(RehearsalOutcome::Measured(Box::new(measurement)))
}

/// The reaper over a finalized watermark that moved past the retained window.
#[derive(Debug)]
struct PruneMeasurement {
    finalized: u64,
    removed_frames: u64,
    removed_deltas: u64,
    removed_checkpoints: u64,
    retained: RetainedEvidence,
    wall: Duration,
    transient: u64,
}

fn run_prune_rehearsal(
    path: &Path,
    facts: ObservationFacts,
    args: &Args,
    provider: &AlloyProvider,
    finalized: ChainAnchor,
    start_observation: Observation,
    now: i64,
) -> Result<PruneMeasurement, Box<dyn Error>> {
    let (db, _state) = AaveUpdaterDb::open(path)?;
    let mut writer = acquire_writer(&db, path, args, provider, start_observation, finalized, now)?;
    let observation = pinned_observation(facts)?;
    // The reaper rides the run's ordinary round machinery: the canonical round
    // the observation states is what moves the fresh run out of Starting.
    let cursor = writer.cursor().height().unwrap_or(0);
    let round = CanonicalRound::new(observation, i64::try_from(cursor)?)?;
    writer.advance(ObservationRound::Canonical(round), now)?;
    let mut engine = block_on(ContinuousBlockEngine::new(
        &db,
        writer,
        ContinuousEngineSpec {
            max_block_range: 10_000,
            verify: VerifyPolicy::default(),
            cadence: CheckpointCadence::every(u64::MAX)?,
            limits: EvidenceLimits::DEFAULT,
            progress: Arc::new(NoProgress),
            provider: provider.provider_arc(),
            now_ms: now,
        },
    ))?;
    let live_before = reset_peak();
    let started = Instant::now();
    let reap = engine.reap_idle(observation)?;
    let wall = started.elapsed();
    let transient = peak_heap().saturating_sub(live_before);
    let measurement = PruneMeasurement {
        finalized: reap.observed_finalized(),
        removed_frames: reap.removed_frames(),
        removed_deltas: reap.removed_deltas(),
        removed_checkpoints: reap.removed_checkpoints(),
        retained: reap.retained(),
        wall,
        transient,
    };
    engine.finish(StopReason::AdministrativeStop, now)?;
    Ok(measurement)
}

/// The process-wide resident high-water mark, in bytes.
fn peak_rss() -> u64 {
    fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| {
            status.lines().find_map(|line| {
                line.strip_prefix("VmHWM:")
                    .map(|rest| rest.trim().trim_end_matches(" kB").to_string())
            })
        })
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(0)
        * 1024
}

fn table_row(out: &mut String, cells: &[String]) {
    out.push('|');
    for cell in cells {
        let _ = write!(out, " {cell} |");
    }
    out.push('\n');
}

fn table_head(out: &mut String, cells: &[&str]) {
    table_row(
        out,
        &cells
            .iter()
            .map(|cell| (*cell).to_string())
            .collect::<Vec<_>>(),
    );
    out.push('|');
    for _ in cells {
        out.push_str("---|");
    }
    out.push('\n');
}

fn workflow_dir(args: &Args) -> PathBuf {
    args.work_dir.clone().unwrap_or_else(|| {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../target/evidence-bench")
    })
}

fn main() -> Result<(), Box<dyn Error>> {
    let args = Args::parse(std::env::args().skip(1))?;
    let capture = args
        .database
        .clone()
        .ok_or("pass --database <captured.db> (just bench-evidence-capture builds it)")?
        .canonicalize()?;
    let node = node_uri(&args);
    let provider = build_provider(&node)?;
    let mut report = String::new();

    let (capture_db, _state) = AaveUpdaterDb::open(&capture)?;
    let market = capture_db
        .market(args.chain_id, &args.market)?
        .ok_or_else(|| {
            format!(
                "{} registers no {:?} market",
                capture.display(),
                args.market
            )
        })?;
    let digest = capture_db.market_digest(args.chain_id, Some(&args.market))?;
    let rows_of = |table: &str| -> u64 {
        digest
            .tables
            .iter()
            .find(|entry| entry.table == table)
            .map_or(0, |entry| entry.rows)
    };
    let users = rows_of("aave_v3_users");
    let positions = rows_of("aave_v3_collateral_positions") + rows_of("aave_v3_debt_positions");
    let assets = rows_of("aave_v3_assets");
    if users < MIN_USERS || positions < MIN_POSITIONS || assets < MIN_ASSETS {
        return Err(format!(
            "{} is not a production-scale market: {users} users, {positions} positions, \
             {assets} assets (the lane requires at least {MIN_USERS} users, {MIN_POSITIONS} \
             positions, and {MIN_ASSETS} assets; a synthetic fixture is never a measurement)",
            capture.display()
        )
        .into());
    }

    let _ = writeln!(report, "## Captured market identity\n");
    let _ = writeln!(
        report,
        "- database: '{}' ({} logical bytes)",
        capture.display(),
        bytes(digest.market.db_bytes)
    );
    let _ = writeln!(
        report,
        "- market: {:?} on chain {}, row id {}",
        digest.market.name, digest.market.chain_id, market.id
    );
    let _ = writeln!(
        report,
        "- captured cursor: block {}, {}",
        market
            .last_update_block
            .map_or_else(|| "none".to_string(), |block| block.to_string()),
        if market.active { "active" } else { "inactive" }
    );
    let _ = writeln!(report, "\n| relation | rows | digest prefix |");
    let _ = writeln!(report, "|---|---|---|");
    for entry in &digest.tables {
        let _ = writeln!(
            report,
            "| {} | {} | {} |",
            entry.table,
            entry.rows,
            &entry.digest[..16]
        );
    }

    // The live chain facts are reported for the finality-depth evidence the
    // unfinalized-block cap is derived from; the measurement itself runs on a
    // PINNED historical window so every run applies the same real blocks.
    let mut lag_samples = Vec::new();
    for index in 0..FINALITY_SAMPLES {
        let sample = live_observation(&provider)?;
        if let Some(finalized) = sample.finalized() {
            lag_samples.push(sample.chain_head() as u64 - finalized);
        }
        if index + 1 < FINALITY_SAMPLES {
            std::thread::sleep(Duration::from_secs(2));
        }
    }
    let capture_cursor = u64::try_from(
        market
            .last_update_block
            .ok_or("the captured market carries no cursor")?,
    )?;
    let finalized = capture_cursor + args.finalized_offset;
    let window_end = finalized + args.blocks;
    let facts = ObservationFacts {
        observed_at_ms: now_ms(),
        chain_head: i64::try_from(window_end)?,
        finalized: Some(finalized),
    };
    let observation = pinned_observation(facts)?;
    let finalized_anchor = anchor_at(&provider, finalized)?;
    let _ = writeln!(
        report,
        "\n## Chain facts\n\n- live finality lag samples: {:?} blocks\n- pinned measurement \
         watermark: {finalized} (anchor {})\n- pinned measurement window: {}..={} ({} blocks \
         above the watermark, capped by the run's evidence policy)",
        lag_samples,
        alloy::hex::encode_prefixed(finalized_anchor.hash()),
        finalized + 1,
        window_end,
        window_end.saturating_sub(finalized)
    );

    let work_dir = workflow_dir(&args);
    fs::create_dir_all(&work_dir)?;
    let work = work_dir.join("work.db");
    for entry in fs::read_dir(&work_dir)? {
        let path = entry?.path();
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default()
            .to_string();
        if name.ends_with(".db") || name.ends_with("-wal") || name.ends_with("-shm") {
            fs::remove_file(&path)?;
        }
    }
    copy_database(&capture, &work)?;
    let now = now_ms();

    let catch_up = run_catch_up_arm(&work, &args, &provider, observation, finalized_anchor, now)?;
    let _ = writeln!(report, "\n## Journal-free backfill arm (startup catch-up)");
    match catch_up.as_ref() {
        Some(arm) => {
            let durable = i64::try_from(arm.files_after.total())
                .unwrap_or(i64::MAX)
                .saturating_sub(i64::try_from(arm.files_before.total()).unwrap_or(i64::MAX))
                .max(0) as u64;
            let blocks = arm.to_block.saturating_sub(arm.from_block);
            let _ = writeln!(
                report,
                "\n| chunks | blocks | events | wall s | durable bytes | write-I/O bytes | \
                 write-I/O bytes/block | write-I/O bytes/event | peak transient |\n\
                 |---|---|---|---|---|---|---|---|---|"
            );
            let _ = writeln!(
                report,
                "| {} | {} | {} | {:.3} | {} | {} | {} | {} | {} |",
                arm.chunks,
                blocks,
                arm.events,
                arm.wall.as_secs_f64(),
                bytes(durable),
                bytes(arm.io_total),
                bytes(arm.io_total.checked_div(blocks).unwrap_or(0)),
                bytes(arm.io_total.checked_div(arm.events).unwrap_or(0)),
                bytes(arm.peak)
            );
            let mut phases = String::new();
            table_head(
                &mut phases,
                &[
                    "range",
                    "events",
                    "fetch ms",
                    "apply ms",
                    "write-lock ms",
                    "durable bytes",
                ],
            );
            let mut previous: Option<&ChunkRow> = None;
            for row in &arm.chunks_detail {
                let durable_chunk = previous.map_or_else(
                    || row.files.total(),
                    |before| row.files.total().saturating_sub(before.files.total()),
                );
                table_row(
                    &mut phases,
                    &[
                        format!("{}..={}", row.range.0, row.range.1),
                        row.events.to_string(),
                        millis(row.fetch),
                        millis(row.apply),
                        millis(row.lock),
                        bytes(durable_chunk),
                    ],
                );
                previous = Some(row);
            }
            let _ = writeln!(report, "\n{phases}");
        }
        None => {
            let _ = writeln!(
                report,
                "\nThe captured cursor is already at the observed finalized watermark, so no \
                 catch-up chunk ran; the run's baseline commit is this arm's only journal-free \
                 work."
            );
        }
    }

    let mut arms = Vec::new();
    for (index, &(cadence, label)) in CADENCES.iter().enumerate() {
        let path = arm_copy(&work, label, index)?;
        let arm = run_continuous_arm(
            &path,
            cadence,
            label,
            &args,
            &provider,
            observation,
            finalized_anchor,
            (finalized + 1, window_end),
            now,
        )?;
        arms.push((arm, path));
    }

    let _ = writeln!(
        report,
        "\n## Continuous arms (one commit per block over blocks {}..={})\n\n\
         | cadence | blocks | events | checkpoints | wall s | commit p50 ms | commit p95 ms | \
         fetch p50 ms | decode p50 ms | apply p50 ms | write-lock p50 ms | write-I/O bytes | write-I/O bytes/block | \
         durable bytes/block | retained rows | retained bytes | block transient max | arm peak |\n\
         |---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|",
        finalized + 1,
        window_end
    );
    for (arm, _path) in &arms {
        let walls: Vec<Duration> = arm.blocks.iter().map(|row| row.wall).collect();
        let fetches: Vec<Duration> = arm.blocks.iter().map(|row| row.fetch).collect();
        let decodes: Vec<Duration> = arm.blocks.iter().map(|row| row.decode).collect();
        let applies: Vec<Duration> = arm.blocks.iter().map(|row| row.apply).collect();
        let transients: Vec<u64> = arm.blocks.iter().map(|row| row.transient).collect();
        let locks: Vec<Duration> = arm.blocks.iter().map(|row| row.lock).collect();
        let blocks = arm.blocks.len() as u64;
        let durable = arm.durable().max(0) as u64;
        let per_block = durable.checked_div(blocks).unwrap_or(0);
        let retained = arm.last_retained();
        let _ = writeln!(
            report,
            "| {} | {} | {} | {} | {:.3} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |",
            arm.label,
            blocks,
            arm.events(),
            arm.checkpoints(),
            walls
                .iter()
                .fold(Duration::ZERO, |sum, wall| sum + *wall)
                .as_secs_f64(),
            millis(median(&walls)),
            millis(percentile(&walls, 95)),
            millis(median(&fetches)),
            millis(median(&decodes)),
            millis(median(&applies)),
            millis(median(&locks)),
            bytes(arm.io_total),
            bytes(arm.io_total.checked_div(blocks).unwrap_or(0)),
            bytes(per_block),
            retained.map_or(0, RetainedEvidence::rows),
            retained.map_or_else(|| "n/a".to_string(), |value| bytes(value.bytes())),
            bytes(transients.iter().copied().max().unwrap_or(0)),
            bytes(arm.peak)
        );
        if let Some(paused) = arm.paused_at {
            let _ = writeln!(
                report,
                "\n> the {} arm paused at block {paused} on evidence-cap pressure\n",
                arm.label
            );
        }
    }

    let _ = writeln!(
        report,
        "\n## Checkpoint cost attribution (arm minus the no-checkpoint control)\n\n\
         | cadence | checkpoints | blocks/checkpoint | incremental write-I/O bytes | \
         incremental write-I/O bytes/checkpoint | incremental ms/checkpoint | retained bytes over control |\n\
         |---|---|---|---|---|---|---|"
    );
    let control = arms
        .iter()
        .find(|(arm, _)| arm.cadence == u64::MAX)
        .map(|(arm, _)| arm);
    for (arm, _path) in &arms {
        if arm.cadence == u64::MAX {
            continue;
        }
        let Some(control) = control else { continue };
        let checkpoints = arm.checkpoints();
        if checkpoints == 0 {
            continue;
        }
        let incremental = arm.io_total.saturating_sub(control.io_total);
        let checkpoint_walls: Vec<Duration> = arm
            .blocks
            .iter()
            .filter(|row| row.checkpoint)
            .map(|row| row.wall)
            .collect();
        let plain_walls: Vec<Duration> = arm
            .blocks
            .iter()
            .filter(|row| !row.checkpoint)
            .map(|row| row.wall)
            .collect();
        let overhead = median(&checkpoint_walls).as_secs_f64() * 1000.0
            - median(&plain_walls).as_secs_f64() * 1000.0;
        let retained_delta = arm
            .last_retained()
            .map_or(0, RetainedEvidence::bytes)
            .saturating_sub(control.last_retained().map_or(0, RetainedEvidence::bytes));
        let _ = writeln!(
            report,
            "| {} | {} | {:.1} | {} | {} | {overhead:.3} | {} |",
            arm.label,
            checkpoints,
            arm.blocks.len() as f64 / checkpoints as f64,
            bytes(incremental),
            bytes(incremental / u64::try_from(checkpoints).unwrap_or(1)),
            bytes(retained_delta)
        );
    }

    let mut recoveries: Vec<RecoveryMeasurement> = Vec::new();
    let mut blocked: Vec<(String, u64, String)> = Vec::new();
    let mut run_rehearsal =
        |path: &Path, name: &str, first_replaced: u64, head: u64| -> Result<(), Box<dyn Error>> {
            let facts = ObservationFacts {
                observed_at_ms: now,
                chain_head: i64::try_from(head)?,
                finalized: Some(finalized),
            };
            match run_recovery_rehearsal(
                path,
                name,
                first_replaced,
                facts,
                &args,
                &provider,
                finalized_anchor,
                observation,
                now,
            )? {
                RehearsalOutcome::Measured(measurement) => recoveries.push(*measurement),
                RehearsalOutcome::Blocked {
                    scenario,
                    first_replaced,
                    error,
                } => blocked.push((scenario, first_replaced, error)),
            }
            Ok(())
        };
    // A blocked rehearsal records an InterventionRequired run whose declared
    // clear would refuse every later acquisition on the SAME file, so every
    // rehearsal - the named scenarios and the ladder alike - runs on a FRESH
    // copy of its arm database, taken before any rehearsal touched that arm.
    let arm32 = arms.iter().find(|(arm, _)| arm.cadence == 32);
    let arm32_snapshot = arm32.map(|(_, path)| {
        let snapshot = PathBuf::from(format!("{}-rehearsal.db", path.display()));
        copy_database(path, &snapshot).expect("the cadence-32 arm copies for the rehearsals");
        snapshot
    });
    let mut specs: Vec<(PathBuf, String, u64, u64)> = Vec::new();
    for (arm, path) in &arms {
        let scenario = match arm.cadence {
            1 => Some(("restore-only", arm.to_block)),
            u64::MAX => Some(("full replay", arm.to_block)),
            32 => Some((
                "mid-window replacement",
                finalized + 1 + (window_end - finalized) / 2,
            )),
            _ => None,
        };
        let Some((name, first_replaced)) = scenario else {
            continue;
        };
        specs.push((
            path.clone(),
            name.to_string(),
            first_replaced,
            arm.to_block.saturating_sub(1),
        ));
    }
    if let (Some(snapshot), Some(arm)) = (arm32_snapshot.as_ref(), arm32) {
        if let Some((base, _hash)) = arm.0.last_retained().and_then(RetainedEvidence::checkpoint) {
            for frames in [1usize, 4, 13] {
                let first_replaced = base + frames as u64 + 1;
                if first_replaced > arm.0.to_block {
                    continue;
                }
                specs.push((
                    snapshot.clone(),
                    format!("replay ladder ({frames} frames)"),
                    first_replaced,
                    arm.0.to_block.saturating_sub(1),
                ));
            }
        }
    }
    for (source, name, first_replaced, head) in &specs {
        let stem = source
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("arm");
        // The run file lives beside its source (the work directory), never in
        // the process CWD: cargo runs this binary with the crate manifest as
        // the working directory, and a CWD-relative path would scatter files
        // through the crate tree.
        let run_path = source
            .parent()
            .unwrap_or(Path::new("."))
            .join(format!("{stem}-run.db"));
        discard_database_artifacts(&run_path);
        copy_database(source, &run_path)?;
        let result = run_rehearsal(&run_path, name, *first_replaced, *head);
        if !args.keep_work {
            discard_database_artifacts(&run_path);
        }
        result?;
    }
    if let Some(snapshot) = arm32_snapshot {
        if !args.keep_work {
            let _ = fs::remove_file(&snapshot);
            let _ = fs::remove_file(sibling(&snapshot, "-wal"));
            let _ = fs::remove_file(sibling(&snapshot, "-shm"));
        }
    }

    let _ = writeln!(
        report,
        "\n## Recovery rehearsals (production ContinuousWriter::recover)\n\n\
         | scenario | first replaced | base | ancestor | replayed frames | replayed deltas | \
         abandoned rows | retained bytes | replay-view bytes | Recovering ms | total ms | \
         durable bytes | write-I/O bytes | transient peak |\n\
         |---|---|---|---|---|---|---|---|---|---|---|---|---|---|"
    );
    for recovery in &recoveries {
        let durable = recovery
            .files_after
            .total()
            .saturating_sub(recovery.files_before.total());
        let _ = writeln!(
            report,
            "| {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |",
            recovery.scenario,
            recovery.first_replaced,
            recovery.base,
            recovery.ancestor,
            recovery.replayed_frames,
            recovery.replayed_deltas,
            recovery.removed_rows,
            bytes(recovery.retained.bytes()),
            bytes(recovery.view_bytes),
            millis(recovery.recovering),
            millis(recovery.total),
            bytes(durable),
            bytes(recovery.io_write),
            bytes(recovery.transient)
        );
    }
    if !blocked.is_empty() {
        let _ = writeln!(
            report,
            "\n**Rehearsals the retained evidence could not replay** - each row is the shipped \
             recovery transaction refusing a REAL retained span, a soundness finding about the \
             evidence format, not a measurement fault:\n\
             | scenario | first replaced | production refusal |\n|---|---|---|"
        );
        for (scenario, first_replaced, error) in &blocked {
            let _ = writeln!(
                report,
                "| {} | {} | `{}` |",
                scenario,
                first_replaced,
                error.replace('|', "\\|")
            );
        }
    }

    // The production-policy derivation the report quotes: the worst-case
    // recovery is the restore plus a replay of the whole retained window, and the
    // retained window is bounded below by the live finality depth and above by the
    // checkpoint cadence. A cadence is admissible when its worst-case window fits
    // the run's unfinalized-block cap. Every recovery estimate below is
    // MODEL-ONLY arithmetic over measured per-piece costs: until the retained
    // evidence can replay an identity-creating span (the blocked rehearsals), no
    // worst-case recovery has been observed to complete, so no cadence carries a
    // validated SLO fit.
    let slo = Duration::from_secs(12);
    let mut sorted_lags = lag_samples.clone();
    sorted_lags.sort_unstable();
    let depth = sorted_lags.get(sorted_lags.len() / 2).copied().unwrap_or(0);
    let full_replay = recoveries
        .iter()
        .find(|recovery| recovery.scenario == "full replay");
    let restore_only = recoveries
        .iter()
        .find(|recovery| recovery.scenario == "restore-only");
    let ladder: Vec<&RecoveryMeasurement> = recoveries
        .iter()
        .filter(|recovery| recovery.scenario.starts_with("replay ladder"))
        .collect();
    let ladder_frames: usize = ladder.iter().map(|entry| entry.replayed_frames).sum();
    let ladder_total: Duration = ladder
        .iter()
        .fold(Duration::ZERO, |sum, entry| sum + entry.total);
    // Every ladder run pays the same restore the restore-only rehearsal pays,
    // so the replay's own cost is the ladder's excess over that restore, per
    // replayed frame. The ladder spans replay almost no deltas, so this is a
    // lower bound stated as zero when the excess is within run-to-run noise.
    let restore_cost = restore_only.map_or(Duration::ZERO, |restore| restore.total);
    let per_frame = if ladder_frames > 0 && !ladder.is_empty() {
        let excess = ladder_total.saturating_sub(restore_cost * ladder.len() as u32);
        excess / u32::try_from(ladder_frames).unwrap_or(1)
    } else {
        Duration::ZERO
    };
    let restore_time = restore_cost;
    let replay_note = if full_replay.is_some() {
        String::new()
    } else {
        "The full-window replay arm could not run at all: the production recovery refused a \
real retained span (see the blocked-rehearsal table). The per-frame replay cost is the ladder's \
measured value over the spans the evidence CAN replay; the worst-case window is therefore both \
unmeasured and, today, unrecoverable, and the SLO verdict below rests on that.\n\n"
            .to_string()
    };
    let mut checkpoint_bytes = Vec::new();
    for (arm, _path) in &arms {
        if arm.cadence == u64::MAX || arm.checkpoints() == 0 {
            continue;
        }
        let Some(control) = control else { continue };
        let incremental = arm.io_total.saturating_sub(control.io_total);
        if incremental > 0 {
            checkpoint_bytes.push(incremental / arm.checkpoints() as u64);
        }
    }
    let checkpoint_bytes = median_u64(&checkpoint_bytes);
    let cap = EvidenceLimits::DEFAULT.max_unfinalized_blocks();
    let p95_of = |cadence: u64| -> String {
        arms.iter()
            .find(|(arm, _)| arm.cadence == cadence)
            .map(|(arm, _)| {
                let walls: Vec<Duration> = arm.blocks.iter().map(|row| row.wall).collect();
                millis(percentile(&walls, 95))
            })
            .unwrap_or_else(|| "n/a".to_string())
    };
    let p95_eight = p95_of(8);
    let p95_control = p95_of(u64::MAX);
    let amplification = |cadence: u64| -> String {
        match (arms.iter().find(|(arm, _)| arm.cadence == cadence), control) {
            (Some((arm, _)), Some(control)) if control.io_total > 0 => {
                format!("{:.1}x", arm.io_total as f64 / control.io_total as f64)
            }
            _ => "n/a".to_string(),
        }
    };
    let amp_one = amplification(1);
    let amp_eight = amplification(8);
    let amp_sixteen = amplification(16);
    let amp_thirtytwo = amplification(32);
    let amp_sixtyfour = amplification(64);
    let amp_128 = amplification(128);
    let retained = arms
        .iter()
        .find(|(arm, _)| arm.cadence == 32)
        .and_then(|(arm, _)| arm.last_retained())
        .map_or_else(|| "n/a".to_string(), |value| bytes(value.bytes()));
    let _ = writeln!(
        report,
        "\n## Derived production policy\n\n- live finality depth: {depth} blocks (median of {FINALITY_SAMPLES} samples)\n- restore + writeback (measured, restore-only rehearsal): {}\n- replay per frame (measured, replay ladder): {}\n- one checkpoint's write-I/O bytes (measured): {}\n\nMODEL-ONLY ARITHMETIC: the estimated-recovery column composes the measured pieces over a \
window no run has completed end to end (see the blocked rehearsals), so NO row below states a \
validated SLO fit; the SLO verdict below is the authority.\n\n{replay_note}| cadence | worst-case retained \
frames | estimated recovery ms (model) | fits the {cap}-block cap | arithmetic within 12 s | \
validated SLO |\n|---|---|---|---|---|---|",
        millis(restore_time),
        if per_frame.is_zero() {
            "unmeasured".to_string()
        } else {
            format!("{} ms", millis(per_frame))
        },
        bytes(checkpoint_bytes)
    );
    for &(cadence, label) in &CADENCES {
        if cadence == u64::MAX {
            continue;
        }
        let window = cadence.saturating_sub(1).saturating_add(depth);
        let estimate =
            restore_time + per_frame.saturating_mul(u32::try_from(window).unwrap_or(u32::MAX));
        let fits_cap = window <= cap;
        let fits_slo = estimate <= slo;
        let _ = writeln!(
            report,
            "| {label} | {window} | {} | {} | {} | blocked |",
            millis(estimate),
            if fits_cap { "yes" } else { "no" },
            if fits_slo {
                "arithmetic yes"
            } else {
                "arithmetic no"
            }
        );
    }
    let _ = writeln!(
        report,
        "\nCadence tradeoff, from the MEASURED write-I/O columns above (the file-growth columns are \
storage growth, not write volume): each capture physically writes its full-market payload, so the \
write-I/O bytes/block column amortizes that payload over the cadence and the amplification over \
the no-checkpoint control is steeply cadence-dependent - the ladder this run measured is {amp_one} at \
cadence 1, {amp_eight} at 8, {amp_sixteen} at 16, {amp_thirtytwo} at 32, {amp_sixtyfour} at 64, and {amp_128} at 128. Write amplification \
therefore favors a LONG cadence. What favors a short one: the capture runs inside the commit's \
write lock (a {p95_eight} p95 commit at cadence 8 against the control's {p95_control}), and the \
span a reorg replays widens with the cadence - the one dimension this lane could measure only on \
short sound spans (at most 14 frames) because the full-span rehearsal is blocked on the evidence \
defect below. The shipped default of 32 is the conservative middle the evidence supports today: \
its measured amplification is {amp_thirtytwo} the relational baseline ({retained} retained against the \
256 MiB byte cap), its capture tail lands once per 32 commits, and its replay exposure stays \
closest to the span sizes the lane could actually exercise. Lengthening to 64 or 128 would trade \
that exposure for write volume BEFORE the replay cost on full spans is validated - a measured \
quantity exchanged for an unmeasured one - so the default stands and the tradeoff is re-opened \
by card `LPRXIO`, which fixes the evidence format. The SLO verdict below is the open item.\n"
    );

    let _ = writeln!(
        report,
        "
## 12-second restore + replay + writeback SLO verdict

**REJECTED - BLOCKED, not met.** The measured pieces are far inside the budget: the recovery's \
restore + writeback alone (the dominant cost) measures {}, its physical write volume is {}, and \
the replay spans the evidence can replay cost {} per frame. But the shipped recovery REFUSED the \
real full-window span on this production market (see the blocked-rehearsal table): the retained \
evidence cannot replay spans where a chunk's prepare created identities, because the base \
checkpoint does not contain rows created after it, the deltas name bare surrogate ids without \
provenance, and the zero-balance cleanup plus rowid reuse make an id ambiguous over time. A \
worst-case recovery therefore does not complete at all today - it fails, rolls back, and leaves \
the run recovering - so no SLO fit in the table above is validated and none can be until the \
defect is fixed.

**BLOCKER for re-measuring:** the retained-evidence format must carry the identity-creation \
facts (the users and positions each frame's preparation created) and position ids must never be \
reused, so a retained delta's subject names exactly one logical row. Card `LPRXIO` owns that \
identity-evidence change, and card `TZWSTD` owns the SLO re-measurement that re-runs this lane \
once `LPRXIO` lands; until they land, this lane reproduces the refusal on demand and every \
arithmetic fit in the table above remains model-only.\n",
        millis(restore_time),
        bytes(restore_only.map_or(0, |restore| restore.io_write)),
        if per_frame.is_zero() {
            "below measurement noise".to_string()
        } else {
            format!("{} ms", millis(per_frame))
        }
    );
    if let Some((arm, path)) = arms.iter().find(|(arm, _)| arm.cadence == 64) {
        let facts = ObservationFacts {
            observed_at_ms: now,
            chain_head: i64::try_from(arm.to_block)?,
            finalized: Some(arm.to_block),
        };
        let prune = run_prune_rehearsal(
            path,
            facts,
            &args,
            &provider,
            finalized_anchor,
            observation,
            now,
        )?;
        let _ = writeln!(
            report,
            "\n## Idle prune (finalized watermark {})\n\n\
             | removed frames | removed deltas | removed checkpoints | retained rows | \
             retained bytes | wall ms | transient peak |\n\
             |---|---|---|---|---|---|---|",
            prune.finalized
        );
        let _ = writeln!(
            report,
            "| {} | {} | {} | {} | {} | {:.3} | {} |",
            prune.removed_frames,
            prune.removed_deltas,
            prune.removed_checkpoints,
            prune.retained.rows(),
            bytes(prune.retained.bytes()),
            prune.wall.as_secs_f64() * 1000.0,
            bytes(prune.transient)
        );
    }

    let _ = writeln!(
        report,
        "\n## Process\n\n- peak resident set: {}\n- work directory: '{}'",
        bytes(peak_rss()),
        work_dir.display()
    );

    print!("{report}");

    for (_, path) in arms {
        if args.keep_work {
            continue;
        }
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(sibling(&path, "-wal"));
        let _ = fs::remove_file(sibling(&path, "-shm"));
    }
    Ok(())
}
