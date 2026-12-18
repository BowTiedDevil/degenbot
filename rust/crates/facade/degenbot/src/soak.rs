//! The concurrent continuous-sync acceptance soak driver.
//!
//! One on-demand run drives the REAL continuous Aave runner
//! ([`ContinuousSyncRunner`]: its startup classification, its journal-free
//! catch-up handoff, its branch proof and recovery, its bounded observation
//! rounds, its reap watermark, and its ONE terminal epilogue) over a production
//! capture's market-scale state, CONCURRENTLY with the real `run_frame`
//! work-admission path (through the strategy plane's soak frame seam), and
//! exercises — under a seeded, explicit fault schedule — continuous Following,
//! health loss blocking NEW work while pinned in-flight work completes,
//! pool-only Observe+live-feed behavior, backup/shared-maintenance
//! participation, WAL and checkpoint bounds, updater restart,
//! SIGKILL/free-fence stale detection, administrative stop, and
//! RPC/finality/reorg faults with atomicity and bounded resource assertions.
//!
//! Nothing here is a status-only simulation, and nothing re-implements the
//! run's supervision: the console's `aave sync` and this soak drive the SAME
//! runner, so the phases configure adapters and observe committed state. Faults
//! are injected where production reads them — a scripted chain answer, the
//! runner's observation adapter — never by calling a production writer's
//! `advance` with a hand-minted round.
//!
//! The harness's own barriers are the exceptions, and they are explicit: the
//! permits the observation adapter takes let a phase admit exactly one pass, the
//! scripted chain's per-method hold parks one RPC class so a committed lifecycle
//! can be asserted while the run is really inside it, and the compressed poll
//! policy makes every paused round cost milliseconds instead of the production
//! `RETRY_DELAY_MS`. The wall-clock ceiling (`--max-seconds`) still bounds the
//! whole run, and the sustained window (`--soak-seconds`) is unchanged; the
//! compressed policy is what makes the fault rounds fit beside them.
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

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub mod args;

use crate::soak_measurement::{parse_trace_events, stage_heads_from_events, FrameLedger, PassHead};
use alloy::primitives::B256;
use degenbot_aave::updater::test_chain::{replacement_hash, ScriptedChain, TagAnswer};
use degenbot_aave::{
    AaveChunkProgress, CheckpointCadence, ContinuousSyncReport, ContinuousSyncRunner,
    ContinuousSyncSpec, ContinuousTransition, ObservationSource, PollPolicy, ProgressSink,
    VerifyPolicy,
};
use degenbot_core::runtime::get_runtime;
use degenbot_db::fixture::FixtureDb;
use degenbot_db::read_session::{Observation, ObservationError};
use degenbot_db::sync::{
    EvidenceLimits, Mode, ProjectionId, ProjectionWriterGuard, RunRegistry, RunStart,
    StartingWriter, StopReason, HEARTBEAT_STALE_MS,
};
use degenbot_db::{AaveUpdaterDb, DegenbotDb};
use degenbot_rpc::observation::AlloyObservationProvider;
use degenbot_rpc::provider::AlloyProvider;
use degenbot_strategy::aave_state::{
    AaveStateDependency, AaveStateGate, HealthLossReason, PinnedAaveState,
};
use degenbot_strategy::backrun_driver::soak as seam;
use degenbot_strategy::backrun_driver::{
    resolve_backrun_boot, BackrunBootResources, BackrunEcosystem, BackrunNodeJoin, NodeCapability,
    RequestProviderFuture,
};

/// The scripted block window above the capture's stored cursor: wide enough
/// that the 400ms chain pump outlasts the whole scenario.
const DEFAULT_BLOCKS: u64 = 320;

/// The checkpoint cadence the production derivations name.
const CADENCE: u64 = 32;

/// The unfinalized cap the cap-pressure phase installs: small on purpose, so the
/// REAL evidence-cap instrument fires inside one soak instead of after 256
/// unfinalized blocks of production traffic.
const CAP_PHASE_UNFINALIZED: u64 = 4;

/// The chain pump's block cadence: the scripted head advances like a live
/// chain, one block per tick, never more than two ahead of the market's cursor.
const PUMP_INTERVAL: Duration = Duration::from_millis(400);

/// The RPC class the `Recovering` barrier parks: every numeric header read the
/// recovery pass issues (retained-anchor and canonical-segment resolution) is an
/// `eth_getBlockByNumber` for a concrete height, and the tags the harness's own
/// probes read are the same method, so the barrier is asserted with an
/// observation acquired before it was armed.
const HELD_METHOD: &str = "eth_getBlockByNumber";

/// The harness's compressed poll policy: the runner's own waits, at harness
/// scale. Production pays `RETRY_DELAY_MS` (30 s) per paused round; the six
/// fault rounds this schedule takes would spend three minutes of the
/// `--max-seconds` ceiling on sleep alone. Twenty-five milliseconds keeps the
/// same order (pause, wait, re-observe) inside the 300 s ceiling and the 60 s
/// sustained window.
const HARNESS_POLL: PollPolicy = PollPolicy {
    idle_poll: Duration::from_millis(20),
    idle_slice: Duration::from_millis(2),
    retry_delay: Duration::from_millis(25),
};

/// How often the permit pump admits one pass while the scenario is running.
const PERMIT_INTERVAL: Duration = Duration::from_millis(15);

/// How often a parked acquisition re-checks its permits.
const PERMIT_SLICE: Duration = Duration::from_millis(2);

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
    /// The declared retained-checkpoint bound the resource verdict judges.
    pub checkpoint_cap: usize,
    /// The declared retained-evidence-row bound the resource verdict judges.
    pub evidence_row_cap: usize,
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
            checkpoint_cap: 2,
            evidence_row_cap: 1024,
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
    /// Blocks the runner committed across every run.
    pub blocks_committed: u64,
    /// Events the runner applied.
    pub events_applied: u64,
    /// Checkpoints captured by the runs that ended cleanly.
    pub checkpoints_captured: u64,
    /// Gated frames admitted by the work-admission seam.
    pub frames_admitted: u64,
    /// Gated frames refused at the seam.
    pub frames_refused: u64,
    /// Pool-only frames driven with no gate at all.
    pub frames_pool: u64,
    /// Backups completed.
    pub backups: u64,
    /// Branch recoveries committed (the runner's own `CatchingUp` transitions).
    pub recoveries: u64,
    /// Updater runs started (restarts included).
    pub runs_started: u64,
    /// Updater children the parent killed with `SIGKILL`.
    pub sigkills: u64,
    /// Administrative stops (the runner's clean cancel outcome).
    pub admin_stops: u64,
    /// Injected faults, by class.
    pub faults_rpc: u64,
    /// ... finality faults.
    pub faults_finality: u64,
    /// ... reorg faults (recoverable).
    pub faults_reorg: u64,
    /// ... reorg-at-watermark faults (typed reset).
    pub faults_reorg_watermark: u64,
    /// ... evidence-cap pauses the instrument produced (observed `paused`
    /// lifecycle transitions).
    pub cap_pauses: u64,
}

/// The measured latency and resource summary.
#[derive(Debug, Default, Clone)]
pub struct Measured {
    /// Frame passes: one latency sample per valid driven pass, plus every pass
    /// a failed observation skipped and classified.
    frame: FrameLedger,
    /// Block commit work span, milliseconds: each committed block's own
    /// fetch + decode + apply + write-lock times, as the engine reports them to
    /// its progress sink. The runner reports no per-block wall clock, so this is
    /// the production-observable commit cost; the continuous-evidence lane owns
    /// the per-block wall-clock measurement.
    pub commit_ms: Vec<f64>,
    /// Peak sampled WAL bytes, or `None` when no sample could be read: a file
    /// the sampler never measured is absence, not a zero-byte peak.
    pub wal_max_bytes: Option<u64>,
    /// Peak sampled whole-database bytes (db + wal + shm), same absence rule.
    pub db_max_bytes: Option<u64>,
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
    /// The sampled growth stayed inside its declared caps. An unread sample
    /// fails: absence is not evidence that growth stayed bounded.
    #[must_use]
    pub fn growth_within(
        &self,
        wal_cap_bytes: u64,
        growth_cap_bytes: u64,
        initial_bytes: u64,
    ) -> bool {
        let wal_ok = self.wal_max_bytes.is_some_and(|peak| peak <= wal_cap_bytes);
        let growth_ok = self
            .db_max_bytes
            .is_some_and(|peak| peak <= initial_bytes.saturating_add(growth_cap_bytes));
        wal_ok && growth_ok
    }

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
        let _ = writeln!(out, "# Concurrent continuous-sync acceptance soak");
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
            "- latency: frame pass {} · block commit span {}",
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
            bytes_or_unreadable(self.measured.wal_max_bytes),
            bytes_or_unreadable(self.measured.db_max_bytes),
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
    i64::try_from(degenbot_core::time::unix_ms()).unwrap_or(i64::MAX)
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

/// The pass permits the harness hands the runner's observation adapter: one
/// permit admits exactly one acquisition, so a scripted phase can order the
/// runner's passes against the state it wants each pass to see.
struct Permits {
    /// Whether every acquisition must take a permit. An open barrier admits
    /// every pass (the SIGKILL child's own run), a gated one admits only what
    /// the harness permits.
    gated: AtomicBool,
    /// The permits the harness has admitted and the adapter has not taken.
    available: AtomicUsize,
    /// The acquisitions currently parked on the barrier.
    parked: AtomicUsize,
}

impl Permits {
    /// The gated barrier a scripted phase drives.
    fn gated() -> Self {
        Self {
            gated: AtomicBool::new(true),
            available: AtomicUsize::new(0),
            parked: AtomicUsize::new(0),
        }
    }

    /// The open barrier: every acquisition is admitted at once.
    fn open() -> Self {
        Self {
            gated: AtomicBool::new(false),
            available: AtomicUsize::new(0),
            parked: AtomicUsize::new(0),
        }
    }

    /// Admit `count` passes.
    fn permit(&self, count: usize) {
        self.available.fetch_add(count, Ordering::SeqCst);
    }

    /// Admit exactly one more pass when none is outstanding: the pump's
    /// self-limiting shape, so an idle runner never banks passes into a later
    /// phase.
    fn permit_one_outstanding(&self) {
        let _ = self
            .available
            .compare_exchange(0, 1, Ordering::SeqCst, Ordering::SeqCst);
    }

    /// Discard every outstanding permit: the phase that holds the runner stops
    /// admitting its next pass now, not after a banked one.
    fn drain(&self) {
        self.available.store(0, Ordering::SeqCst);
    }

    /// The acquisitions parked on the barrier right now: a nonzero count is the
    /// settled state a scripted phase waits for before it scripts the chain.
    fn parked(&self) -> usize {
        self.parked.load(Ordering::SeqCst)
    }

    /// Take one permit, waiting in cancel-aware slices; `false` when the soak
    /// stopped the run before it was admitted.
    async fn take(&self, cancel: &AtomicBool) -> bool {
        let mut counted = false;
        loop {
            // An admitted permit is honored even while the run stops: the pass it
            // wakes reaches the runner's own cancel check, so a stop never
            // manufactures an observation round the runner would strike.
            let admitted = !self.gated.load(Ordering::SeqCst) || {
                let available = self.available.load(Ordering::SeqCst);
                available > 0
                    && self
                        .available
                        .compare_exchange(
                            available,
                            available - 1,
                            Ordering::SeqCst,
                            Ordering::SeqCst,
                        )
                        .is_ok()
            };
            if admitted {
                if counted {
                    self.parked.fetch_sub(1, Ordering::SeqCst);
                }
                return true;
            }
            if cancel.load(Ordering::SeqCst) {
                if counted {
                    self.parked.fetch_sub(1, Ordering::SeqCst);
                }
                return false;
            }
            if !counted {
                counted = true;
                self.parked.fetch_add(1, Ordering::SeqCst);
            }
            tokio::time::sleep(PERMIT_SLICE).await;
        }
    }
}

/// The soak's observation adapter: the production acquisition every pass takes,
/// behind the harness's permit barrier, with the seeded transport faults armed
/// in front of it.
///
/// Only the *node's* answers are scripted — the adapter never mints evidence: a
/// transport fault is the typed provider-class refusal the runner classifies as
/// one spent round, and every successful acquisition goes through
/// [`Observation::acquire`] over the production adapter.
struct SoakObservation {
    provider: AlloyProvider,
    permits: Arc<Permits>,
    cancel: Arc<AtomicBool>,
    /// The transport faults still armed, one per acquisition.
    faults: AtomicUsize,
    /// The acquisitions this adapter served: the harness's pass counter.
    served: AtomicUsize,
}

impl SoakObservation {
    fn served(&self) -> usize {
        self.served.load(Ordering::SeqCst)
    }

    fn arm_fault(&self) {
        self.faults.fetch_add(1, Ordering::SeqCst);
    }
}

impl ObservationSource for SoakObservation {
    fn acquire(&self) -> Pin<Box<dyn Future<Output = Result<Observation, ObservationError>> + '_>> {
        Box::pin(async move {
            if !self.permits.take(&self.cancel).await {
                return Err(ObservationError::Provider {
                    fault: String::from("the soak stopped the run before admitting the pass"),
                });
            }
            self.served.fetch_add(1, Ordering::SeqCst);
            let armed = self
                .faults
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |armed| {
                    armed.checked_sub(1)
                })
                .is_ok();
            if armed {
                return Err(ObservationError::Provider {
                    fault: String::from("the soak's scripted transport fault"),
                });
            }
            Observation::acquire(&AlloyObservationProvider::new(self.provider.clone())).await
        })
    }
}

/// The soak's progress sink: the runner's committed transitions, and the one
/// barrier a scripted phase arms.
///
/// The `Recovering` transition is reported by the engine BEFORE its retained
/// anchor and canonical segment reads, so the sink arms the chain's per-method
/// hold from inside that callback: the run's next canonical-header RPC parks,
/// and the phase asserts the persisted lifecycle while the run is really inside
/// the recovery pass.
struct SoakSink {
    chain: ScriptedChain,
    measured: Arc<Mutex<Measured>>,
    transitions: Mutex<Vec<ContinuousTransition>>,
    arm_recovering_hold: AtomicBool,
    held: AtomicBool,
}

impl SoakSink {
    fn new(chain: ScriptedChain, measured: Arc<Mutex<Measured>>) -> Self {
        Self {
            chain,
            measured,
            transitions: Mutex::new(Vec::new()),
            arm_recovering_hold: AtomicBool::new(false),
            held: AtomicBool::new(false),
        }
    }

    fn transitions(&self) -> Vec<ContinuousTransition> {
        self.transitions.lock().expect("transition lock").clone()
    }

    fn recoveries(&self) -> u64 {
        self.transitions()
            .iter()
            .filter(|transition| matches!(transition, ContinuousTransition::CatchingUp { .. }))
            .count() as u64
    }

    fn arm_recovering_hold(&self) {
        self.arm_recovering_hold.store(true, Ordering::SeqCst);
    }

    fn held(&self) -> bool {
        self.held.load(Ordering::SeqCst)
    }
}

impl ProgressSink for SoakSink {
    fn report_chunk(&self, progress: &AaveChunkProgress) {
        if !progress.committed {
            return;
        }
        let span = progress.fetch_time
            + progress.decode_compute_time
            + progress.apply_time
            + progress.write_lock_hold_time;
        self.measured
            .lock()
            .expect("measured lock")
            .commit_ms
            .push(span.as_secs_f64() * 1000.0);
    }

    fn report_transition(&self, transition: &ContinuousTransition) {
        self.transitions
            .lock()
            .expect("transition lock")
            .push(*transition);
        if matches!(transition, ContinuousTransition::Recovering { .. })
            && self.arm_recovering_hold.swap(false, Ordering::SeqCst)
        {
            self.held.store(true, Ordering::SeqCst);
            self.chain.clone().hold(HELD_METHOD);
        }
    }
}

/// The state every lane shares: the copy, its one probe connection, the chain,
/// the gate, the runner's adapters, and the controls.
struct Shared {
    copy: PathBuf,
    /// The one long-lived read handle every probe loop reads through: opening a
    /// connection per poll churns the copy's WAL readers at sampling speed.
    probe: FixtureDb,
    market_id: i64,
    provider: AlloyProvider,
    /// The production composition root's resolved backrun boot over the copy,
    /// minted once and handed to both lanes so their context carries the real
    /// chain id, catalog, DB arm, verify policy, and caps.
    backrun_boot: Option<BackrunBootResources>,
    chain: ScriptedChain,
    gate: Arc<AaveStateGate>,
    observer: Arc<SoakObservation>,
    sink: Arc<SoakSink>,
    cancel: Arc<AtomicBool>,
    permits: Arc<Permits>,
    /// 0 = run, 1 = stop at the next boundary, 2 = hold (no pass admitted).
    control: AtomicU8,
    stop_frames: AtomicBool,
    /// Whether the chain pump advances the head tags with the cursor.
    pump_on: AtomicBool,
    ops: Mutex<Ops>,
    measured: Arc<Mutex<Measured>>,
}

/// The composition root's dialer over the soak's scripted chain: the boot
/// resolver asks a capability for a provider, and the soak already owns the
/// one provider the scripted chain serves.
struct ScriptedNodeCapability {
    provider: Arc<AlloyProvider>,
}

impl NodeCapability for ScriptedNodeCapability {
    fn request_provider(&self, _endpoint: &str, _chain_id: u64) -> RequestProviderFuture<'_> {
        let provider = Arc::clone(&self.provider);
        Box::pin(async move { Ok(provider) })
    }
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

    /// Let the run proceed: the permit pump admits the runner's next passes.
    fn run(&self) {
        self.cancel.store(false, Ordering::SeqCst);
        self.control.store(0, Ordering::SeqCst);
    }

    /// Hold the runner: no pass is admitted, so the phase that needs a settled
    /// state observes one. A banked permit is discarded with the switch.
    fn hold(&self) {
        self.permits.drain();
        self.cancel.store(false, Ordering::SeqCst);
        self.control.store(2, Ordering::SeqCst);
    }

    /// Stop the runner at its next boundary, releasing the pass it may be
    /// parked on.
    fn stop(&self) {
        self.control.store(1, Ordering::SeqCst);
        self.cancel.store(true, Ordering::SeqCst);
        self.permits.permit(1);
        self.chain.clone().release(HELD_METHOD);
    }

    /// Admit exactly one pass, for the phases that order the runner's rounds.
    fn admit_one_pass(&self) {
        self.permits.permit(1);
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
        std::thread::sleep(Duration::from_millis(5));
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

/// One run through the shared runner.
///
/// The phases own configuration and adapters only: the runner owns the startup
/// classification, the catch-up handoff, the branch proof and recovery, the
/// bounded observation rounds, the reap watermark, and the one terminal
/// epilogue that records the disposition and releases the fence. This function
/// therefore acquires the run (the database handle, the registry, the fence, and
/// the `StartingWriter`) and hands the rest to `ContinuousSyncRunner::run`.
fn drive_engine_run(
    shared: &Arc<Shared>,
    limits: EvidenceLimits,
) -> Result<ContinuousSyncReport, String> {
    let before = evidence_counts(&shared.probe);
    let result = (|| -> Result<ContinuousSyncReport, String> {
        let (db, _state) = AaveUpdaterDb::open(&shared.copy).map_err(|error| error.to_string())?;
        let registry = RunRegistry::new(&shared.copy).map_err(|error| error.to_string())?;
        let projection = ProjectionId::aave_market(&shared.copy, shared.market_id)
            .map_err(|error| error.to_string())?;
        let guard = ProjectionWriterGuard::acquire(&shared.copy, std::slice::from_ref(&projection))
            .map_err(|error| format!("the writer fence did not acquire: {error}"))?;
        let now = now_ms();
        let starting = StartingWriter::acquire(&db, &registry, guard, &run_start(now))
            .map_err(|error| format!("the run did not acquire: {error}"))?;
        shared.note_op(|ops| ops.runs_started += 1);
        let cadence = CheckpointCadence::every(CADENCE).map_err(|error| error.to_string())?;
        let observe: Arc<dyn ObservationSource> = shared.observer.clone();
        let progress: Arc<dyn ProgressSink> = shared.sink.clone();
        let spec = ContinuousSyncSpec {
            observe,
            provider: shared.provider.clone(),
            cancel: Arc::clone(&shared.cancel),
            poll: HARNESS_POLL,
            chunk_size: 4,
            max_block_range: 10_000,
            max_chunks: None,
            cadence,
            limits,
            verify: VerifyPolicy::default(),
            progress,
            now_ms: now,
        };
        get_runtime()
            .block_on(ContinuousSyncRunner::new(&db, starting, spec).run())
            .map_err(|error| format!("the run ended: {error} [{:?}]", error.reason()))
    })();
    match &result {
        Ok(report) => shared.note_op(|ops| {
            ops.blocks_committed += u64::try_from(report.chunks_committed).unwrap_or(u64::MAX);
            ops.events_applied += u64::try_from(report.total_events_applied).unwrap_or(u64::MAX);
            ops.checkpoints_captured += u64::try_from(report.checkpoints.len()).unwrap_or(u64::MAX);
            if matches!(report.outcome, StopReason::Cancelled) {
                ops.admin_stops += 1;
            }
        }),
        Err(_) => {
            if let (Some(before), Some(after)) = (before, evidence_counts(&shared.probe)) {
                shared.note_op(|ops| {
                    ops.blocks_committed +=
                        u64::try_from(after.0.saturating_sub(before.0)).unwrap_or(u64::MAX);
                    ops.events_applied +=
                        u64::try_from(after.1.saturating_sub(before.1)).unwrap_or(u64::MAX);
                });
            }
        }
    }
    result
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
    let Some(backrun_boot) = shared.backrun_boot.as_ref() else {
        eprintln!("soak frame lane has no resolved backrun boot");
        return;
    };
    let boot = backrun_boot.strategy_boot(BackrunEcosystem::Mevblocker);
    let context_boot = match seam::ContextBoot::from_strategy_boot(boot) {
        Ok(boot) => boot,
        Err(error) => {
            eprintln!("soak frame lane context refused at boot: {error}");
            return;
        }
    };
    let mut rt = seam::context(context_boot, gated.then(|| Arc::clone(&shared.gate)));
    let mut lane: Option<seam::SoakLane> = None;
    let mut seq: u64 = if gated { 0 } else { 0x8000_0000 };
    while !shared.stop_frames.load(Ordering::SeqCst) {
        seq += 1;
        let ev = seam::frame(seq);
        match acquire_pass_head(&shared.provider) {
            PassHead::Skipped(reason) => shared.note_skipped_frame(&reason),
            PassHead::Observed(head) => {
                let started = Instant::now();
                let lane = lane
                    .get_or_insert_with(|| seam::SoakLane::new(Arc::clone(&provider), head.get()));
                let outcome = get_runtime().block_on(lane.drive_frame(&mut rt, head.get(), &ev));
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
/// observed-set, and counts each transition the cap instrument produced (an
/// observed entry into `paused`), at the same bounded granularity the probes
/// use.
fn lifecycle_watch(shared: &Arc<Shared>) {
    let mut previous: Option<String> = None;
    while !shared.stop_frames.load(Ordering::SeqCst) {
        if let Some(row) = run_row(&shared.probe) {
            if previous.as_deref() != Some(row.lifecycle.as_str()) && row.lifecycle == "paused" {
                shared.note_op(|ops| ops.cap_pauses += 1);
            }
            previous = Some(row.lifecycle.clone());
            shared.note_measured(|measured| {
                if !measured.lifecycles.contains(&row.lifecycle) {
                    measured.lifecycles.push(row.lifecycle.clone());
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
        let db = sample_size(&shared.copy);
        let wal_bytes = sample_size(wal);
        let shm_bytes = sample_size(shm);
        if let Some((frames, deltas, checkpoints)) = evidence_counts(&shared.probe) {
            shared.note_measured(|measured| {
                if let (Some(db), Some(wal_bytes), Some(shm_bytes)) = (db, wal_bytes, shm_bytes) {
                    grow(&mut measured.wal_max_bytes, wal_bytes);
                    grow(
                        &mut measured.db_max_bytes,
                        db.saturating_add(wal_bytes).saturating_add(shm_bytes),
                    );
                }
                measured.evidence_rows_max = measured.evidence_rows_max.max(frames + deltas);
                measured.checkpoints_max = measured.checkpoints_max.max(checkpoints);
            });
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// One resource sample's byte count, or `None` when the file could not be read —
/// an unread sample, never a zero the bounds would accept.
fn sample_size(path: &Path) -> Option<u64> {
    std::fs::metadata(path).ok().map(|meta| meta.len())
}

fn grow(slot: &mut Option<u64>, sample: u64) {
    *slot = Some(slot.map_or(sample, |current| current.max(sample)));
}

/// A sampled byte count as the report spells it: an unread sample says so
/// rather than rendering a zero the bound would accept.
fn bytes_or_unreadable(sample: Option<u64>) -> String {
    sample.map_or_else(|| String::from("unreadable"), |bytes| bytes.to_string())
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
            latest = latest
                .saturating_add(1)
                .max(cursor.saturating_add(2))
                .min(top);
            let finalized = latest
                .saturating_sub(3)
                .max(floor)
                .min(top.saturating_sub(2));
            shared.chain.clone().head(latest, finalized);
        }
        std::thread::sleep(PUMP_INTERVAL);
    }
}

/// The permit pump: while the scenario runs it admits one outstanding pass per
/// interval; while a phase holds the runner it admits none, so a scripted phase
/// owns the runner's rounds.
fn permit_pump(shared: &Arc<Shared>) {
    while !shared.stop_frames.load(Ordering::SeqCst) {
        if shared.control() == 0 {
            shared.permits.permit_one_outstanding();
        }
        std::thread::sleep(PERMIT_INTERVAL);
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
    let cancel = Arc::new(AtomicBool::new(false));
    let permits = Arc::new(Permits::open());
    let measured = Arc::new(Mutex::new(Measured::default()));
    let shared = Arc::new(Shared {
        copy: database.to_path_buf(),
        probe: probe.clone(),
        market_id: 1,
        provider: provider.clone(),
        backrun_boot: None,
        chain: chain.clone(),
        gate: Arc::new(AaveStateGate::new(
            Arc::new(DegenbotDb::open(database).map(|(db, _)| db).expect("db")),
            AaveStateDependency::new([ProjectionId::aave_market(database, 1).expect("scope")])
                .expect("one scope"),
        )),
        observer: Arc::new(SoakObservation {
            provider,
            permits: Arc::clone(&permits),
            cancel: Arc::clone(&cancel),
            faults: AtomicUsize::new(0),
            served: AtomicUsize::new(0),
        }),
        sink: Arc::new(SoakSink::new(chain, Arc::clone(&measured))),
        cancel,
        permits,
        control: AtomicU8::new(0),
        stop_frames: AtomicBool::new(true),
        pump_on: AtomicBool::new(false),
        ops: Mutex::new(Ops::default()),
        measured,
    });
    let marker = ready.to_path_buf();
    let driver = std::thread::spawn(move || {
        let result = drive_engine_run(&shared, EvidenceLimits::DEFAULT);
        match result {
            Ok(report) => eprintln!("child run ended: {:?}", report.outcome),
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
        std::thread::sleep(Duration::from_millis(20));
    }
    // Park forever: the parent's SIGKILL is this process's only exit.
    loop {
        std::thread::sleep(Duration::from_millis(200));
        if driver.is_finished() {
            return 1;
        }
    }
}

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

/// The seam's answer over a fact the caller already holds: the barrier phase
/// asserts a refusal while the RPC class it parks is exactly the one a fresh
/// observation would read.
fn admit_with(
    shared: &Arc<Shared>,
    observation: Observation,
) -> Result<PinnedAaveState, degenbot_strategy::aave_state::AaveWorkRefusal> {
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

/// The one trace reader: absent/unreadable trace parses as no events.
fn trace_events(trace: &Path) -> Vec<serde_json::Value> {
    parse_trace_events(&std::fs::read_to_string(trace).unwrap_or_default())
}

fn health_loss_labels(trace: &Path) -> BTreeMap<String, usize> {
    let mut counts = BTreeMap::new();
    for event in trace_events(trace) {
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
    let events = trace_events(trace);
    refused_frames_verdict(&events)
}

/// The refused-frames invariant over a parsed trace: one count of the
/// `aave_work_refused` records, and how many of those frames also carry a
/// pipeline record.
fn refused_frames_verdict(events: &[serde_json::Value]) -> (usize, usize) {
    // A `stages` record spells the frame identity under `tx` (like the
    // refusal event) and a `frame` record spells it under `hash`; both spell
    // the same lowercase `0x` hex, so one set spans them.
    let pipelined: BTreeSet<&str> = events
        .iter()
        .filter(|event| event["kind"] == "frame" || event["kind"] == "stages")
        .filter_map(|event| event["tx"].as_str().or_else(|| event["hash"].as_str()))
        .collect();
    let mut refused = 0;
    let mut dirty = 0;
    for event in events {
        if event["kind"] != "aave_work_refused" {
            continue;
        }
        refused += 1;
        if event["tx"]
            .as_str()
            .is_some_and(|tx| pipelined.contains(tx))
        {
            dirty += 1;
        }
    }
    (refused, dirty)
}

#[cfg(test)]
mod refused_frames_tests {
    use super::refused_frames_verdict;
    use serde_json::json;

    const FRAME_HASH: &str = "0x9e66dcbc05cf6731b6b43394f2e53769e3481e0b0d67d984b0cd969c181c155a";
    const OTHER_HASH: &str = "0x1111111111111111111111111111111111111111111111111111111111111111";

    /// The invariant's two record shapes do not spell the frame's identity the
    /// same way: a refusal and a `stages` record name it under `tx`, while a
    /// `frame` record IS the captured wire payload, which names it under
    /// `hash`. A filter that reads only `tx` cannot see a `frame` record at
    /// all, so a refused frame that had reached the frame record still read
    /// clean — half the invariant was unobservable.
    #[test]
    fn a_refused_frame_that_reached_a_pipeline_record_is_dirty_under_either_spelling() {
        let (refused, dirty) = refused_frames_verdict(&[
            json!({"kind": "aave_work_refused", "tx": FRAME_HASH}),
            json!({"kind": "frame", "hash": FRAME_HASH, "from": "0x00"}),
        ]);
        assert_eq!(
            (refused, dirty),
            (1, 1),
            "the frame record names the refused frame under `hash`"
        );

        // Either pipelined spelling under the refused hash is the leak.
        for record in [
            json!({"kind": "stages", "tx": FRAME_HASH}),
            json!({"kind": "frame", "hash": FRAME_HASH}),
        ] {
            let (_, dirty) = refused_frames_verdict(&[
                json!({"kind": "aave_work_refused", "tx": FRAME_HASH}),
                record,
            ]);
            assert_eq!(dirty, 1, "a pipelined record for a refused frame is a leak");
        }

        // Another frame's records are not this refusal's leak...
        assert_eq!(
            refused_frames_verdict(&[
                json!({"kind": "aave_work_refused", "tx": FRAME_HASH}),
                json!({"kind": "frame", "hash": OTHER_HASH}),
                json!({"kind": "stages", "tx": OTHER_HASH}),
            ]),
            (1, 0),
            "the refusal's own identity is untouched"
        );

        // ...and a trace with no refusal at all counts nothing.
        assert_eq!(
            refused_frames_verdict(&[json!({"kind": "frame", "hash": FRAME_HASH})]),
            (0, 0)
        );
    }
}

/// Every completed Aave frame anchored on ITS OWN admitted pin, and every
/// ungated frame carried no pin at all.
fn frame_pin_anchors(trace: &Path) -> (usize, usize, usize) {
    let mut pinned = 0;
    let mut mismatched = 0;
    let mut ungated = 0;
    for event in trace_events(trace) {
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
) -> std::thread::JoinHandle<Result<ContinuousSyncReport, String>> {
    let shared = Arc::clone(shared);
    std::thread::spawn(move || {
        let result = drive_engine_run(&shared, limits);
        match &result {
            Ok(report) => eprintln!("updater run stopped: {:?}", report.outcome),
            Err(error) => eprintln!("updater run failed: {error}"),
        }
        result
    })
}

fn join_engine(
    handle: std::thread::JoinHandle<Result<ContinuousSyncReport, String>>,
) -> Result<ContinuousSyncReport, String> {
    handle
        .join()
        .map_err(|_| String::from("the updater thread panicked"))?
}

/// Join an updater thread that must end on its own (a typed terminal outcome),
/// bounded by the soak's deadline: a run that never ends is a failed soak, not a
/// hung one.
fn join_engine_before(
    handle: std::thread::JoinHandle<Result<ContinuousSyncReport, String>>,
    deadline: Instant,
    what: &str,
) -> Result<ContinuousSyncReport, String> {
    wait_until(what, deadline, || handle.is_finished())?;
    join_engine(handle)
}

fn lifecycle_of(probe: &FixtureDb) -> Option<String> {
    run_row(probe).map(|row| row.lifecycle)
}

// ─────────────────────────────────────────────────────────────────────────
// The scenario: named phases over one production copy.
// ─────────────────────────────────────────────────────────────────────────

/// The scenario's context: the setup facts every phase reads, the one deadline,
/// the run under way, and the verdicts reached so far.
struct Scenario<'a> {
    config: SoakConfig,
    shared: Arc<Shared>,
    probe: &'a FixtureDb,
    deadline: Instant,
    source_fp: (u64, u64),
    initial_bytes: u64,
    trace: PathBuf,
    seed: Seed,
    engine: Option<std::thread::JoinHandle<Result<ContinuousSyncReport, String>>>,
    lanes: Vec<std::thread::JoinHandle<()>>,
    run_id: Option<String>,
    strike_clear: Option<Result<(), String>>,
    /// The verdicts reached so far: shared with the run's failure path, so a
    /// phase that fails still reports every clause that held before it.
    verdicts: Arc<Mutex<Vec<Verdict>>>,
}

impl Scenario<'_> {
    fn push(&mut self, name: &'static str, passed: bool, detail: String) {
        self.verdicts
            .lock()
            .expect("verdict lock")
            .push(verdict(name, passed, detail));
    }

    /// Stop the lanes and any run still going, and join everything the scenario
    /// started. Idempotent: a phase that already joined its run leaves nothing
    /// here.
    fn stop(&mut self) {
        self.shared.stop_frames.store(true, Ordering::SeqCst);
        self.shared.stop();
        for lane in self.lanes.drain(..) {
            let _ = lane.join();
        }
        if let Some(engine) = self.engine.take() {
            let _ = join_engine_before(engine, self.deadline, "the final run to stop");
        }
    }

    fn finish(&mut self) -> (Ops, Measured) {
        self.stop();
        let mut ops = self.shared.ops.lock().expect("ops").clone();
        ops.recoveries = self.shared.sink.recoveries();
        let mut measured = self.shared.measured.lock().expect("measured").clone();
        measured.health_loss = health_loss_labels(&self.trace);
        (ops, measured)
    }
}

/// Phase 1: continuous Following beside concurrent maintenance — a real
/// admission, a live backup, shared-maintenance exclusion, and the
/// administrative stop that is terminal and blocks new work.
fn phase_following_and_maintenance(s: &mut Scenario<'_>) -> Result<(), String> {
    let shared = Arc::clone(&s.shared);
    let probe = s.probe;
    let deadline = s.deadline;
    let engine = spawn_engine(&shared, EvidenceLimits::DEFAULT);
    wait_until("the first run to reach Following", deadline, || {
        lifecycle_of(probe).as_deref() == Some("following")
    })?;
    evidence_atomic(probe)?;
    let observation =
        observe(&shared.provider).map_err(|error| format!("pre-admission observe: {error}"))?;
    let expected_head = observation.chain_head();
    let pin = admit_with(&shared, observation)
        .map_err(|refusal| format!("Following + live refused the startup admission: {refusal}"))?;
    let pinned_head = pin.anchor().chain_head();
    let pinned_snapshot = pin.scopes()[0].snapshot_block();
    s.push(
        "following_plus_live_admits_and_pins",
        pinned_head == expected_head
            && pinned_snapshot.is_some_and(|snapshot| snapshot <= pinned_head),
        format!(
            "admitted pin at head {pinned_head} (observed {expected_head}), snapshot {pinned_snapshot:?}"
        ),
    );

    shared.note_op(|ops| ops.backups += 1);
    let backup_dst = s.config.work_dir.join("backup.db");
    let guard = degenbot_db::BackupGuard::acquire(&shared.copy).map_err(|e| e.to_string())?;
    let _report = degenbot_db::backup_database(&guard, &backup_dst, &mut |_| true)
        .map_err(|error| format!("the concurrent backup refused: {error}"))?;
    drop(guard);
    let participant =
        degenbot_db::ParticipantGuard::acquire(&shared.copy).map_err(|e| e.to_string())?;
    let maintenance_during = degenbot_db::MaintenanceGuard::acquire(&shared.copy);
    s.push(
        "backup_runs_and_maintenance_excludes_participants",
        maintenance_during.is_err() && backup_dst.exists(),
        format!(
            "backup landed at {} bytes; maintenance while writers and participants hold: {:?}",
            std::fs::metadata(&backup_dst).map_or(0, |m| m.len()),
            maintenance_during.err().map(|e| e.to_string())
        ),
    );
    drop(participant);

    shared.stop();
    let stop_outcome = join_engine_before(engine, deadline, "the administrative stop")?;
    let stopped_row = run_row(probe).expect("the stopped run's record");
    let stopped_refusal = probe_admit(&shared).expect_err("a stopped run blocks new work");
    s.push(
        "administrative_stop_is_terminal_and_blocks_new_work",
        matches!(stop_outcome.outcome, StopReason::Cancelled)
            && stopped_row.lifecycle == "stopped"
            && stopped_row.stop_reason.as_deref() == Some("cancelled")
            && stopped_refusal.reason == HealthLossReason::Stopped,
        format!(
            "the runner reported {:?}; record {} / {:?}; gate refuses with {:?}",
            stop_outcome.outcome,
            stopped_row.lifecycle,
            stopped_row.stop_reason,
            stopped_refusal.reason
        ),
    );
    let maintenance_after = degenbot_db::MaintenanceGuard::acquire(&shared.copy);
    s.push(
        "maintenance_admits_after_the_participants_stop",
        maintenance_after.is_ok(),
        String::from("the exclusive hold acquired once the run released participation"),
    );
    drop(maintenance_after);
    Ok(())
}

/// Phase 2: the REAL evidence-cap instrument, pinned in-flight completion, and
/// recovery back to Following without a new RunId — all through the runner's
/// own evidence policy and the engine's own resume path.
fn phase_evidence_cap(s: &mut Scenario<'_>) -> Result<(), String> {
    let shared = Arc::clone(&s.shared);
    let probe = s.probe;
    let deadline = s.deadline;
    shared.pump_on.store(true, Ordering::SeqCst);
    shared.run();
    s.engine = Some(spawn_engine(
        &shared,
        EvidenceLimits::new(CAP_PHASE_UNFINALIZED, 256 * 1024 * 1024)
            .expect("a nonzero evidence policy"),
    ));
    wait_until("the restarted run to reach Following", deadline, || {
        lifecycle_of(probe).as_deref() == Some("following")
    })?;
    let run_before = run_row(probe).expect("a run row").run_id;
    s.run_id = Some(run_before.clone());
    let pin_before = probe_admit(&shared).expect("a following run admits");
    let before_anchor = pin_before.anchor().chain_head();
    let before_snapshot = pin_before.scopes()[0].snapshot_block();
    // Freeze the chain's finality and run the head past the cap: the REAL
    // evidence-cap instrument fires and records Paused.
    shared.pump_on.store(false, Ordering::SeqCst);
    let base = u64::try_from(current_cursor(probe).0).expect("height");
    let frozen_finality = base.saturating_sub(2);
    let jitter = s.seed.below(2);
    let pump_head = base + 8 + jitter;
    shared.chain.clone().head(pump_head, frozen_finality);
    wait_until("the evidence cap to pause the run", deadline, || {
        lifecycle_of(probe).as_deref() == Some("paused")
    })?;
    let refusal = probe_admit(&shared).expect_err("a paused run blocks new work");
    let pin_unchanged = pin_before.anchor().chain_head() == before_anchor
        && pin_before.scopes()[0].snapshot_block() == before_snapshot;
    s.push(
        "health_loss_blocks_new_work_and_keeps_the_pin",
        refusal.reason == HealthLossReason::Paused && pin_unchanged,
        format!(
            "refused with {:?} ({}); the in-flight pin still anchors {} at snapshot {:?}",
            refusal.reason, refusal.detail, before_anchor, before_snapshot
        ),
    );
    shared.chain.clone().head(pump_head, pump_head - 2);
    wait_until("the run to resume after the cap", deadline, || {
        matches!(
            run_row(probe),
            Some(row) if row.run_id == run_before && row.lifecycle == "following"
        )
    })?;
    shared.pump_on.store(true, Ordering::SeqCst);
    let resumed = probe_admit(&shared);
    s.push(
        "recovery_back_to_following_without_a_new_run",
        resumed.is_ok(),
        format!(
            "run {run_before} resumed under the same identity; admission {:?}",
            resumed
                .map(|pin| pin.anchor().chain_head())
                .map_err(|r| r.reason)
        ),
    );
    Ok(())
}

/// Phase 3: the reorg fault through the provider adapter, held deterministically
/// at the runner's committed `Recovering` transition — the run's next canonical
/// header read parks on the scripted chain, the persisted lifecycle and the
/// gate's refusal are asserted while it is parked, then the recovery is
/// released and must land on the replacement branch.
fn phase_branch_recovery(s: &mut Scenario<'_>) -> Result<(), String> {
    let shared = Arc::clone(&s.shared);
    let probe = s.probe;
    let deadline = s.deadline;
    let pre_observation = observe(&shared.provider)?;
    shared.hold();
    wait_until("the updater to settle at its next pass", deadline, || {
        shared.permits.parked() > 0
    })?;
    let (branch_height, _branch_hash) = cursor_row(probe).expect("a branch cursor");
    let branch =
        u64::try_from(branch_height).map_err(|_| String::from("the branch is not a height"))?;
    // One quiet chain around the branch: the head two above it and finality one
    // below, so the retained window holds a canonical position after the fork. A
    // pumped finality at or above the fork makes recovery unavailable by
    // construction — the typed ResetRequired arm, which the watermark phase
    // exercises on purpose.
    shared.pump_on.store(false, Ordering::SeqCst);
    shared
        .chain
        .clone()
        .head(branch + 2, branch.saturating_sub(1));
    let served = shared.observer.served();
    shared.admit_one_pass();
    wait_until("the settling pass to land", deadline, || {
        shared.observer.served() > served
    })?;
    let (settled, _settled_hash) = cursor_row(probe).expect("a branch cursor");
    // The fork replaces the branch's OWN terminal block.
    let fork = u64::try_from(settled).expect("height");
    shared.sink.arm_recovering_hold();
    shared.chain.clone().reorg(fork);
    shared.note_op(|ops| ops.faults_reorg += 1);
    let during = probe_admit(&shared);
    shared.admit_one_pass();
    let barrier = wait_until(
        "the recovery pass to park its canonical header read",
        deadline,
        || {
            shared.chain.held_in_flight() > 0
                || s.engine
                    .as_ref()
                    .is_some_and(std::thread::JoinHandle::is_finished)
        },
    );
    let recovering_row = run_row(probe);
    let barrier_refusal = admit_with(&shared, pre_observation);
    shared.chain.clone().release(HELD_METHOD);
    barrier?;
    let recovering_row = recovering_row.expect("a run row");
    let barrier_refusal = barrier_refusal.expect_err("a recovering run blocks new work");
    let held = shared.sink.held();
    s.push(
        "the_runner_persists_recovering_before_its_canonical_header_reads",
        held && recovering_row.lifecycle == "recovering"
            && barrier_refusal.reason == HealthLossReason::Recovering,
        format!(
            "the recovery pass committed Recovering and its next canonical header read was parked on {HELD_METHOD}: the run record read {} and the gate refused with {:?} while the run held it",
            recovering_row.lifecycle, barrier_refusal.reason
        ),
    );
    shared.chain.clone().release(HELD_METHOD);
    let recovered = wait_until("the branch recovery to land", deadline, || {
        matches!(
            cursor_row(probe),
            Some((cursor, hash))
                if hash == format!(
                    "{}",
                    replacement_hash(u64::try_from(cursor).unwrap_or(0))
                )
        ) && matches!(
            run_row(probe),
            Some(row) if row.lifecycle == "following"
        )
    });
    if recovered.is_err() {
        if let Some(engine) = s.engine.take() {
            if engine.is_finished() {
                let outcome = join_engine(engine)?;
                return Err(format!(
                    "the updater ended during the recovery: {:?}",
                    outcome.outcome
                ));
            }
            s.engine = Some(engine);
        }
    }
    recovered?;
    let atomic = evidence_atomic(probe);
    let after_reorg = probe_admit(&shared);
    s.push(
        "reorg_recovery_restores_admission_on_the_replacement_branch",
        after_reorg.is_ok() && atomic.is_ok(),
        format!(
            "pre-detection admission {:?}; the recovery's committed Recovering refused new work while its canonical header read was parked; recovered on the replacement branch; admission {:?}",
            during.map(|pin| pin.anchor().chain_head()).map_err(|r| r.reason),
            after_reorg
                .map(|pin| pin.anchor().chain_head())
                .map_err(|r| r.reason)
        ),
    );
    Ok(())
}

/// Phase 4: the runner's bounded fault rounds, each injected where production
/// reads it — a null finalized tag on the chain, a transport fault on the
/// observation adapter — and each ending in a persisted paused lifecycle the gate
/// refuses, then a canonical pass that resumes the SAME run.
fn phase_fault_rounds(s: &mut Scenario<'_>) -> Result<(), String> {
    let shared = Arc::clone(&s.shared);
    let probe = s.probe;
    let deadline = s.deadline;
    let run_before = s
        .run_id
        .clone()
        .ok_or_else(|| String::from("the fault rounds need the run they continue"))?;
    shared.hold();
    let head = u64::try_from(current_cursor(probe).0).expect("height");

    shared.chain.clone().finalized(TagAnswer::Null);
    shared.note_op(|ops| ops.faults_finality += 1);
    let served = shared.observer.served();
    shared.admit_one_pass();
    wait_until("the finalized-null round to land", deadline, || {
        shared.observer.served() > served
    })?;
    wait_until(
        "the finalized-null round to pause the run",
        deadline,
        || lifecycle_of(probe).as_deref() == Some("paused"),
    )?;
    let paused_refusal = probe_admit(&shared).expect_err("a paused run blocks new work");

    let served = shared.observer.served();
    shared.admit_one_pass();
    wait_until("the second finalized-null round to land", deadline, || {
        shared.observer.served() > served
    })?;
    shared.chain.clone().head(head + 2, head.saturating_sub(1));
    let served = shared.observer.served();
    shared.admit_one_pass();
    wait_until("the canonical pass to resume Following", deadline, || {
        matches!(
            run_row(probe),
            Some(row) if row.run_id == run_before && row.lifecycle == "following"
        )
    })?;
    let resumed = run_row(probe).expect("a run row");
    s.push(
        "finalized_null_pauses_and_a_canonical_pass_resumes_the_run",
        paused_refusal.reason == HealthLossReason::Paused && resumed.run_id == run_before,
        format!(
            "the null-finalized round persisted Paused and the gate refused with {:?}; the canonical pass resumed {} under the same run {run_before} (passes served: {})",
            paused_refusal.reason, resumed.lifecycle, served
        ),
    );

    shared.observer.arm_fault();
    shared.note_op(|ops| ops.faults_rpc += 1);
    let served = shared.observer.served();
    shared.admit_one_pass();
    wait_until("the spent observation round to land", deadline, || {
        shared.observer.served() > served
    })?;
    wait_until(
        "the spent observation round to pause the run",
        deadline,
        || lifecycle_of(probe).as_deref() == Some("paused"),
    )?;
    let fault_refusal = probe_admit(&shared).expect_err("a spent-observation run blocks new work");
    let served = shared.observer.served();
    shared.admit_one_pass();
    wait_until(
        "the canonical pass to resume after the spent round",
        deadline,
        || {
            matches!(
                run_row(probe),
                Some(row) if row.run_id == run_before && row.lifecycle == "following"
            )
        },
    )?;
    s.push(
        "a_spent_observation_budget_pauses_and_a_canonical_pass_resumes_the_run",
        fault_refusal.reason == HealthLossReason::Paused,
        format!(
            "the adapter's transport fault spent one observation round: the run persisted Paused, the gate refused with {:?}, and the canonical pass resumed under the same run {run_before} (passes served: {served})",
            fault_refusal.reason
        ),
    );

    shared.stop();
    let end = join_engine_before(
        s.engine
            .take()
            .ok_or_else(|| String::from("the fault rounds lost their run"))?,
        deadline,
        "the fault-round run's administrative stop",
    )?;
    if !matches!(end.outcome, StopReason::Cancelled) {
        return Err(format!(
            "the fault-round run ended {:?}, not its administrative stop",
            end.outcome
        ));
    }
    Ok(())
}

/// Phase 5: the bounded observation budget's terminal arm — three consecutive
/// finalized-null rounds stop the run with the typed reason, the gate refuses
/// it, and the record's declared clear admits the next acquisition.
fn phase_terminal_bound(s: &mut Scenario<'_>) -> Result<(), String> {
    let shared = Arc::clone(&s.shared);
    let probe = s.probe;
    let deadline = s.deadline;
    // Splice the window onto the copy's CURRENT cursor and clear the phase-3
    // fork, so this run's startup proves the stored branch canonical and records
    // its lifecycle: a resume the caller could not prove canonical stays in
    // `starting` until a recovery claims it, which is not this phase's fault.
    reanchor(&shared, s.config.blocks);
    shared.run();
    let engine = spawn_engine(&shared, EvidenceLimits::DEFAULT);
    wait_until(
        "the bounded-budget run to reach Following",
        deadline,
        || lifecycle_of(probe).as_deref() == Some("following"),
    )?;
    shared.hold();
    shared.chain.clone().finalized(TagAnswer::Null);
    shared.note_op(|ops| ops.faults_finality += 1);
    for strike in 1..=3 {
        let served = shared.observer.served();
        shared.admit_one_pass();
        wait_until("a bounded finalized-null round to land", deadline, || {
            shared.observer.served() > served
        })?;
        if strike < 3 {
            wait_until("the paused round to persist", deadline, || {
                lifecycle_of(probe).as_deref() == Some("paused")
            })?;
        }
    }
    wait_until("the bounded budget to stop the run", deadline, || {
        engine.is_finished()
    })?;
    let end = join_engine(engine);
    if end.is_ok() {
        return Err(String::from(
            "three consecutive finalized-null rounds ended the run cleanly instead of stopping it",
        ));
    }
    // Restore a finalized watermark before anything else starts a run: the
    // scripted null is this phase's fault, not the chain's state.
    let head = u64::try_from(current_cursor(probe).0).expect("height");
    shared.chain.clone().head(head + 2, head.saturating_sub(1));
    let terminal_row = run_row(probe).expect("the terminal run's record");
    let terminal_refusal = probe_admit(&shared).expect_err("a terminal run blocks new work");
    s.push(
        "three_consecutive_finalized_null_rounds_stop_the_run_typed",
        terminal_row.stop_reason.as_deref() == Some("finalized_unsupported")
            && terminal_row.lifecycle == "stopped"
            && terminal_refusal.reason == HealthLossReason::Stopped,
        format!(
            "the runner's bounded round ended the run ({:?}); terminal {} / {:?}; gate refuses with {:?}",
            end.err(),
            terminal_row.lifecycle,
            terminal_row.stop_reason,
            terminal_refusal.reason
        ),
    );
    // The strike record's declared clear first: the guarded administrative clear
    // is what admits the next acquisition.
    let strike_clear = {
        let registry = RunRegistry::new(&shared.copy).map_err(|error| error.to_string())?;
        let projection = ProjectionId::aave_market(&shared.copy, shared.market_id)
            .map_err(|error| error.to_string())?;
        registry.acknowledge_updater(&projection, "soak cleared the strike record", now_ms())
    };
    s.strike_clear = Some(strike_clear.map(|_| ()).map_err(|error| error.to_string()));
    Ok(())
}

/// Phase 6: SIGKILL / free-fence stale detection, then restart — the child is a
/// real second process running the SAME runner, and the successor's predecessor
/// evidence is the production proof of the takeover.
fn phase_sigkill_restart(s: &mut Scenario<'_>) -> Result<(), String> {
    let shared = Arc::clone(&s.shared);
    let probe = s.probe;
    let deadline = s.deadline;
    let copy = shared.copy.clone();
    let ready = s.config.work_dir.join("child.ready");
    let _ = std::fs::remove_file(&ready);
    let args = vec![
        String::from("--role"),
        String::from("engine-child"),
        String::from("--database"),
        copy.to_str()
            .ok_or("the copy path is not utf8")?
            .to_string(),
        String::from("--blocks"),
        s.config.blocks.to_string(),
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
        &[ProjectionId::aave_market(&copy, shared.market_id).expect("scope")],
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
    let dead_row = run_row(probe).expect("the dead run's record");
    let stale_refusal =
        probe_admit(&shared).expect_err("a SIGKILLed writer fails the fence probe at once");
    let fresh_heartbeat = killed_at.saturating_sub(heartbeat) < HEARTBEAT_STALE_MS;
    s.push(
        "sigkill_free_fence_refuses_immediately_on_the_fence_probe",
        stale_refusal.reason == HealthLossReason::Stale && fresh_heartbeat,
        format!(
            "refused with {:?} while the record's heartbeat was {}ms old (the {HEARTBEAT_STALE_MS}ms timeout never fired); a mid-run probe was refused as {:?}",
            stale_refusal.reason,
            killed_at.saturating_sub(heartbeat),
            held.err().map(|e| e.to_string())
        ),
    );
    reanchor(&shared, s.config.blocks);
    shared.run();
    let mut engine = spawn_engine(&shared, EvidenceLimits::DEFAULT);
    let restarted = wait_until("the successor run to reach Following", deadline, || {
        lifecycle_of(probe).as_deref() == Some("following")
    });
    if restarted.is_err() {
        // The dead run's record demands its declared clear: the guarded
        // administrative clear, then the successor again.
        let registry = RunRegistry::new(&copy).map_err(|e| e.to_string())?;
        let projection =
            ProjectionId::aave_market(&copy, shared.market_id).map_err(|e| e.to_string())?;
        registry
            .acknowledge_updater(&projection, "soak cleared the dead run", now_ms())
            .map_err(|error| format!("the guarded clear refused: {error}"))?;
        shared.stop();
        let _ = join_engine_before(engine, deadline, "the refused successor");
        shared.run();
        engine = spawn_engine(&shared, EvidenceLimits::DEFAULT);
        wait_until("the successor run after the clear", deadline, || {
            lifecycle_of(probe).as_deref() == Some("following")
        })?;
    }
    let mut successor = probe_admit(&shared);
    let _ = wait_until("the successor run to admit work", deadline, || {
        if successor.is_err() {
            successor = probe_admit(&shared);
        }
        successor.is_ok()
    });
    let successor_row = run_row(probe).expect("the successor record");
    s.push(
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
    );
    s.engine = Some(engine);
    Ok(())
}

/// Phase 7: the sustained concurrent window — Following + frames + a second
/// backup over the declared soak duration, so the resource bounds are measured
/// across real concurrent traffic rather than a quiet instant.
fn phase_sustained_window(s: &mut Scenario<'_>) -> Result<(), String> {
    let shared = Arc::clone(&s.shared);
    let probe = s.probe;
    let soak_seconds = s.config.soak_seconds;
    let mid_backup = s.config.work_dir.join("backup-sustained.db");
    let sustained = Instant::now() + Duration::from_secs(soak_seconds);
    let mut backed_up = false;
    while Instant::now() < sustained {
        if !backed_up && Instant::now() + Duration::from_secs(soak_seconds / 2) >= sustained {
            backed_up = true;
            shared.note_op(|ops| ops.backups += 1);
            let guard =
                degenbot_db::BackupGuard::acquire(&shared.copy).map_err(|e| e.to_string())?;
            let _ = degenbot_db::backup_database(&guard, &mid_backup, &mut |_| true)
                .map_err(|error| format!("the sustained backup refused: {error}"))?;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    evidence_atomic(probe)?;
    let sustained_row = run_row(probe).expect("the sustained run's record");
    s.push(
        "sustained_concurrent_traffic_stays_coherent",
        sustained_row.lifecycle == "following" && mid_backup.exists(),
        format!(
            "{soak_seconds}s of concurrent Following + frames + backup; run {} in {}; backup at {} bytes",
            sustained_row.run_id,
            sustained_row.lifecycle,
            std::fs::metadata(&mid_backup).map_or(0, |m| m.len())
        ),
    );
    Ok(())
}

/// Phase 8: a reorg at the finalized watermark is the typed reset that moves no
/// state, and the record's declared clears gate the next acquisition.
fn phase_watermark_reset(s: &mut Scenario<'_>) -> Result<(), String> {
    let shared = Arc::clone(&s.shared);
    let probe = s.probe;
    let deadline = s.deadline;
    let copy = shared.copy.clone();
    shared.pump_on.store(false, Ordering::SeqCst);
    let height = reanchor(&shared, s.config.blocks);
    let jitter = s.seed.below(2);
    let extension = height + 4 + jitter;
    shared.chain.clone().head(extension + 1, height + 2);
    wait_until("the branch to extend past the watermark", deadline, || {
        cursor_row(probe).is_some_and(|(cursor, _)| u64::try_from(cursor).unwrap_or(0) >= extension)
    })?;
    shared.hold();
    wait_until(
        "the updater to settle before the watermark fault",
        deadline,
        || shared.permits.parked() > 0,
    )?;
    let before = state_dump(probe)
        .into_iter()
        .filter(|(table, _)| table != "aave_v3_markets")
        .collect::<Vec<_>>();
    shared.chain.clone().head(extension + 2, extension);
    shared.chain.clone().reorg(extension);
    shared.note_op(|ops| ops.faults_reorg_watermark += 1);
    shared.run();
    let reset = join_engine_before(
        s.engine
            .take()
            .ok_or_else(|| String::from("the watermark phase lost its run"))?,
        deadline,
        "the reset stop to land",
    );
    let after = state_dump(probe)
        .into_iter()
        .filter(|(table, _)| table != "aave_v3_markets")
        .collect::<Vec<_>>();
    let reset_text = reset
        .as_ref()
        .err()
        .cloned()
        .unwrap_or_else(|| String::from("the run ended cleanly"));
    s.push(
        "a_reorg_at_the_finalized_watermark_stops_typed_and_moves_nothing",
        reset.is_err() && reset_text.contains("ResetRequired") && before == after,
        format!(
            "{reset_text}; the market's relational and evidence state (minus the run's own observed-head mirror) is byte-identical across the refused recovery"
        ),
    );
    // The declared clear: the guarded administrative path that admits the next
    // acquisition after the typed reset.
    let clear = {
        let registry = RunRegistry::new(&copy).map_err(|e| e.to_string())?;
        let projection =
            ProjectionId::aave_market(&copy, shared.market_id).map_err(|e| e.to_string())?;
        registry.acknowledge_updater(&projection, "soak cleared the reset", now_ms())
    };
    shared.run();
    let engine = spawn_engine(&shared, EvidenceLimits::DEFAULT);
    let final_run = join_engine_before(engine, deadline, "the post-clear run");
    let clear_mismatch = matches!(
        &clear,
        Err(degenbot_db::sync::UpdaterClearError::Coordination(
            degenbot_db::sync::SyncError::ClearMismatch { .. }
        ))
    );
    let strike_clear = s
        .strike_clear
        .clone()
        .unwrap_or_else(|| Err(String::from("no strike record was cleared")));
    s.push(
        "the_declared_clears_are_typed_and_gate_the_next_acquisition",
        strike_clear.is_ok() && clear_mismatch && final_run.is_err(),
        format!(
            "the strike record's ClearUpdater clear landed ({strike_clear:?}) and its next acquisition ran; the reset-required record refused the wrong clear with the typed mismatch and gated the next acquisition behind its own declared AaveReset runbook: {:?}; next run: {:?}",
            clear.err().map(|error| error.to_string()),
            final_run.err()
        ),
    );
    Ok(())
}
/// The concurrent-lane and telemetry verdicts, measured over the whole run once
/// every lane has stopped.
fn concurrent_verdicts(s: &mut Scenario<'_>) -> Result<(), String> {
    s.stop();
    let shared = Arc::clone(&s.shared);
    let trace = s.trace.clone();
    let config = s.config.clone();
    let initial_bytes = s.initial_bytes;
    let source_fp = s.source_fp;
    let (refused, dirty) = refused_frames_clean(&trace);
    s.push(
        "refused_frames_end_before_pipeline_state_reads",
        refused > 0 && dirty == 0,
        format!("{refused} refused frames, {dirty} leaked a pipeline stage"),
    );
    let (pinned, mismatched, ungated) = frame_pin_anchors(&trace);
    s.push(
        "admitted_frames_anchor_on_their_own_pin",
        pinned > 0 && mismatched == 0,
        format!("{pinned} pinned frames, {mismatched} mismatched anchors"),
    );
    let (stage_records, zero_heads) = stage_heads_from_events(&trace_events(&trace));
    s.push(
        "no_frame_or_stage_record_carries_a_zero_head",
        stage_records > 0 && zero_heads == 0,
        format!("{stage_records} stage records, {zero_heads} carried a zero (substituted) head"),
    );
    let ops = shared.ops.lock().expect("ops").clone();
    let driven_passes = ops.frames_admitted + ops.frames_refused + ops.frames_pool;
    let measured = shared.measured.lock().expect("measured").clone();
    let skipped = measured.frames_skipped();
    s.push(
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
    );
    s.push(
        "pool_only_frames_are_unchanged",
        ops.frames_pool > 0 && ungated > 0,
        format!(
            "{} pool frames driven with no gate and no pin",
            ops.frames_pool
        ),
    );
    let labels = health_loss_labels(&trace);
    let closed = HealthLossReason::ALL
        .iter()
        .map(|reason| reason.as_str())
        .collect::<Vec<_>>();
    let in_closed_set = labels.keys().all(|label| closed.contains(&label.as_str()));
    let required = ["paused", "stopped", "stale"];
    let all_required = required.iter().all(|name| labels.contains_key(*name));
    s.push(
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
    );
    s.push(
        "checkpoints_and_evidence_stay_bounded",
        measured.checkpoints_max <= config.checkpoint_cap
            && measured.evidence_rows_max <= config.evidence_row_cap,
        format!(
            "checkpoints retained peak {}/{}, evidence rows peak {}/{}",
            measured.checkpoints_max,
            config.checkpoint_cap,
            measured.evidence_rows_max,
            config.evidence_row_cap
        ),
    );
    s.push(
        "wal_and_database_growth_stay_inside_declared_bounds",
        measured.growth_within(config.wal_cap_bytes, config.growth_cap_bytes, initial_bytes),
        format!(
            "wal peak {} (cap {}) · total peak {} over a {}-byte copy (growth cap {})",
            bytes_or_unreadable(measured.wal_max_bytes),
            config.wal_cap_bytes,
            bytes_or_unreadable(measured.db_max_bytes),
            initial_bytes,
            config.growth_cap_bytes
        ),
    );
    let source_after = file_fingerprint(&config.database);
    s.push(
        "the_production_capture_is_byte_identical",
        source_after == source_fp,
        format!(
            "source fingerprint ({}, {}) before and after",
            source_fp.0, source_fp.1
        ),
    );
    Ok(())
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
    let verdicts: Arc<Mutex<Vec<Verdict>>> = Arc::new(Mutex::new(Vec::new()));
    let mut shared_handle: Option<Arc<Shared>> = None;
    let outcome = (|| -> Result<(Ops, Measured), String> {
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
        let boot_config = Arc::new(boot);
        if !degenbot_config::holder::install(Arc::clone(&boot_config)) {
            return Err(
                "a configuration snapshot is already installed; soak::run requires a fresh holder"
                    .to_string(),
            );
        }
        // Compose the production backrun boot over the soak copy through the
        // same resolver the driver uses; the lanes read the resolved product
        // rather than hard-coding a chain id, empty kit, or literal caps.
        let provider_arc = Arc::new(provider.clone());
        let join = BackrunNodeJoin {
            rpc_url: String::from("scripted:soak"),
            provider: Arc::clone(&provider_arc),
            chain_id: degenbot_aave::updater::test_chain::CHAIN_ID,
            capability: Arc::new(ScriptedNodeCapability {
                provider: provider_arc,
            }),
        };
        let backrun_boot = get_runtime().block_on(resolve_backrun_boot(
            Arc::clone(&boot_config),
            copy.clone(),
            join,
        ));
        if let Some(error) = backrun_boot.boot_error() {
            return Err(format!("the soak's backrun boot refused: {error}"));
        }
        let db = Arc::new(
            DegenbotDb::open(&copy)
                .map(|(db, _state)| db)
                .map_err(|error| error.to_string())?,
        );
        let scope = ProjectionId::aave_market(&copy, market_id).map_err(|e| e.to_string())?;
        let dependency =
            AaveStateDependency::new([scope.clone()]).map_err(|error| error.to_string())?;
        let gate = Arc::new(AaveStateGate::new(db, dependency));
        let cancel = Arc::new(AtomicBool::new(false));
        let permits = Arc::new(Permits::gated());
        let measured = Arc::new(Mutex::new(Measured::default()));
        let shared = Arc::new(Shared {
            copy: copy.clone(),
            probe: probe.clone(),
            market_id,
            provider: provider.clone(),
            backrun_boot: Some(backrun_boot),
            chain: chain.clone(),
            gate,
            observer: Arc::new(SoakObservation {
                provider,
                permits: Arc::clone(&permits),
                cancel: Arc::clone(&cancel),
                faults: AtomicUsize::new(0),
                served: AtomicUsize::new(0),
            }),
            sink: Arc::new(SoakSink::new(chain, Arc::clone(&measured))),
            cancel,
            permits,
            control: AtomicU8::new(0),
            stop_frames: AtomicBool::new(false),
            pump_on: AtomicBool::new(true),
            ops: Mutex::new(Ops::default()),
            measured,
        });

        shared_handle = Some(Arc::clone(&shared));
        let mut lanes = Vec::new();
        lanes.push({
            let shared = Arc::clone(&shared);
            std::thread::spawn(move || frame_lane(&shared, true))
        });
        lanes.push({
            let shared = Arc::clone(&shared);
            std::thread::spawn(move || frame_lane(&shared, false))
        });
        lanes.push({
            let shared = Arc::clone(&shared);
            std::thread::spawn(move || lifecycle_watch(&shared))
        });
        lanes.push({
            let shared = Arc::clone(&shared);
            let wal = sidecar(&copy, "-wal");
            let shm = sidecar(&copy, "-shm");
            std::thread::spawn(move || resource_watch(&shared, &wal, &shm))
        });
        lanes.push({
            let shared = Arc::clone(&shared);
            let top = cursor_height + config.blocks;
            std::thread::spawn(move || chain_pump(&shared, top, cursor_height))
        });
        lanes.push({
            let shared = Arc::clone(&shared);
            std::thread::spawn(move || permit_pump(&shared))
        });

        let mut scenario = Scenario {
            config: config.clone(),
            shared: Arc::clone(&shared),
            probe: &probe,
            deadline,
            source_fp,
            initial_bytes,
            trace,
            seed: Seed(config.seed),
            engine: None,
            lanes,
            run_id: None,
            strike_clear: None,
            verdicts: Arc::clone(&verdicts),
        };
        let phases = (|| -> Result<(), String> {
            eprintln!("soak phase: following and maintenance");
            phase_following_and_maintenance(&mut scenario)?;
            eprintln!("soak phase: evidence cap");
            phase_evidence_cap(&mut scenario)?;
            eprintln!("soak phase: branch recovery");
            phase_branch_recovery(&mut scenario)?;
            eprintln!("soak phase: fault rounds");
            phase_fault_rounds(&mut scenario)?;
            eprintln!("soak phase: terminal bound");
            phase_terminal_bound(&mut scenario)?;
            eprintln!("soak phase: SIGKILL and restart");
            phase_sigkill_restart(&mut scenario)?;
            eprintln!("soak phase: sustained window");
            phase_sustained_window(&mut scenario)?;
            eprintln!("soak phase: watermark reset");
            phase_watermark_reset(&mut scenario)?;
            eprintln!("soak phase: concurrent verdicts");
            concurrent_verdicts(&mut scenario)?;
            Ok(())
        })();
        let finished = scenario.finish();
        phases.map(|()| finished)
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
    let reached = verdicts.lock().expect("verdict lock").clone();
    let (ops, measured, failure) = match outcome {
        Ok((ops, measured)) => match reached.iter().find(|verdict| !verdict.passed) {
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
        verdicts: reached,
    };
    match failure {
        None => Ok(report),
        Some(failure) => Err(SoakFailure { report, failure }),
    }
}

#[cfg(test)]
mod resource_sample_tests {
    use super::{bytes_or_unreadable, Measured};

    #[test]
    fn an_unreadable_resource_sample_fails_the_bound_verdict() {
        let measured = Measured::default();
        assert_eq!(
            measured.wal_max_bytes, None,
            "a sampler that read nothing has no peak, not a zero-byte peak"
        );
        assert_eq!(measured.db_max_bytes, None);
        assert!(
            !measured.growth_within(1 << 30, 1 << 30, 0),
            "an unread sample must fail the growth verdict, never satisfy it"
        );
        assert_eq!(bytes_or_unreadable(measured.wal_max_bytes), "unreadable");
        assert_eq!(bytes_or_unreadable(Some(4096)), "4096");
    }
}
