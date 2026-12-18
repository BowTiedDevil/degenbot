//! The process-shared JIT runner holder (ADR-089): one
//! `JitBackend` per process, Arc-shared into per-epoch handles, gated by
//! `simulation.sim_jit`.
//!
//! The runner type the engine holds is the evm2-core trait
//! (`InterpreterRunner`), not the JIT crate's types, so the engine compiles
//! identically with and without the `evm2-jit` feature: without the
//! feature (or with the key off) [`shared_runner`] is `None` and every EVM
//! runs the stock interpreter. Fail-soft is the runner's own contract —
//! any lookup miss interprets — so a miss can never diverge a verdict.
//!
//! The backend opens the durable AOT artifact store under the configured
//! `persistence.state_dir`, so a later process's first frame already executes
//! the artifact a prep run persisted. A store that cannot be opened or linked
//! costs that attempt its persisted artifacts, never the process its JIT: the
//! holder serves a store-less backend, and the ladder in [`armed::HolderSlot`]
//! re-opens the store on a later attempt, because a damaged or unmounted cache
//! directory is repaired out of band and says nothing about the next minute.
//!
//! # Compile mode: the worker pool
//!
//! Production runs the worker pool (`blocking: false`): a lookup miss returns
//! `NotReady`, that frame interprets, and the compiled program takes over a
//! later frame once the pool delivers it. `blocking: true` — every lookup
//! compiles synchronously before its frame runs — survives only as the
//! JIT-parity gate's configuration, because it makes the first frame wait on
//! LLVM, which no per-block latency budget can afford.
//!
//! # Tuning
//!
//! [`production_tuning`] sizes the pool from the fleet's declared fan-out
//! width (`simulation.pipeline_concurrency`: sims in flight per block) instead
//! of taking every upstream default. Each decision, and the default it
//! replaces, lives in `armed::runtime_tuning`'s field comments.
//!
//! # Out-of-process compilation: not wired
//!
//! The upstream runtime can also compile in a helper process
//! (`JitMode::OutOfProcess` + `maybe_run_jit_helper`), re-exec'd from the host
//! binary and driven over stdio. This backend stays in-process, because:
//!
//! - The helper entry must run in the HOST process at startup. Under the
//!   Python-driven bot the host is CPython, so `EVM2_JIT_HELPER=1` would brand
//!   a plain interpreter run that never calls the entry — the parent would
//!   wait out `jit_timeout` and restart a helper on every job.
//! - An explicit `jit_helper_path` could name a helper-capable binary, but the
//!   one console binary (`degenbot-cli`) is chartered to name no
//!   domain-engine dependency (`just check-cli-shell-purity`), so its entry
//!   point cannot reach the JIT crate; the Python shim that also lands in
//!   `run_args` would pay a CPython start plus an extension import per helper
//!   spawn.
//! - The isolation it buys is crash containment for compiling untrusted code,
//!   and this backend only submits bytecode that passes
//!   `RuntimeTuning::should_compile`, whose compile failure is already
//!   fail-soft (the frame interprets). Out-of-process is also incompatible
//!   with `aot: true`, the AOT prep lane's mode.
//!
//! So `jit_mode` stays `JitMode::InProcess`, and the helper's memory/CPU-limit
//! knobs stay at `0` (unused).
//!
//! # Telemetry
//!
//! [`shared_runner`] samples the backend's cumulative counters into the
//! pipeline census on every call ([`sample_telemetry`], greedy delta sampling)
//! and the backend's `on_compilation` callback reports each compilation attempt
//! as it completes, so the compile rate and compile time are visible without a
//! probe attached.
//!
//! A backend whose generation changed — or whose counters restarted — between
//! two samples reports that interval as absent, never as a zero delta and never
//! as a measurement. The generation is stamped where the backend is created
//! (`attempt_holder`), so the epoch is a fact about the swap this code owns;
//! a counter rewind is only the fallback signal for a restart it does not.

use std::sync::Arc;

use ::evm2::evm::InterpreterRunner;
use ::evm2::BaseEvmTypes;

/// The process-shared interpreter runner for production sequence EVMs, or
/// `None` when the JIT is unavailable or unconfigured. `simulation.sim_jit`
/// arms it once from the resolved config (worker-pool compile mode); a failed
/// artifact-store attempt is retried rather than latched, so a store-less
/// backend is never a process-permanent capability. Every call reports the
/// backend's counters into the metrics census as a side effect.
#[must_use]
pub fn shared_runner() -> Option<Arc<dyn InterpreterRunner<BaseEvmTypes>>> {
    #[cfg(feature = "evm2-jit")]
    {
        let holder = armed::holder()?;
        armed::sample_into_census(&holder);
        Some(Arc::clone(&holder.runner))
    }
    #[cfg(not(feature = "evm2-jit"))]
    {
        None
    }
}

/// Drains the process-shared JIT pool for exit: terminal for the process.
///
/// Takes the holder out of the process slot and drops it, which joins every
/// compile worker before it returns; no later [`shared_runner`] arms a pool
/// again. Both this public entry point and the process-exit hook installed at
/// arming use the tracing-free exit reporter (silent on a clean drain); a
/// residual handle or an overrun names itself on stderr without tracing or TLS.
/// A compile still in codegen is joined before libc's exit handlers reach
/// LLVM's `cl::opt` statics.
pub fn shutdown() {
    #[cfg(feature = "evm2-jit")]
    armed::shutdown();
}

/// The armed backend's cumulative compile/lookup telemetry, or `None` when the
/// JIT is not armed in this process (feature off, or `simulation.sim_jit` off).
///
/// A probe/test accessor: the bot's metrics ride [`sample_telemetry`] and the
/// compile callback, which read the same snapshot.
#[cfg(feature = "evm2-jit")]
#[must_use]
pub fn backend_stats() -> Option<::evm2_jit::runtime::RuntimeStatsSnapshot> {
    armed::holder().map(|holder| holder.backend.stats())
}

/// Reports the armed backend's counter deltas and live gauges into the bot's
/// metrics census. [`shared_runner`] already samples on every call (each
/// per-epoch handle build); this entry point is for a host that wants a sample
/// from its own cadence. A quiet sample reports nothing.
#[cfg(feature = "evm2-jit")]
pub fn sample_telemetry() {
    if let Some(holder) = armed::holder() {
        armed::sample_into_census(&holder);
    }
}

/// The production worker pool's tuning, sized from the resolved config — the
/// same value the armed backend is built with. Exposed for the offline
/// benchmarks that must measure the production configuration rather than
/// upstream defaults.
#[cfg(feature = "evm2-jit")]
#[must_use]
pub fn production_tuning() -> ::evm2_jit::runtime::RuntimeTuning {
    armed::runtime_tuning(armed::sim_fanout_width())
}

#[cfg(feature = "evm2-jit")]
mod armed {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex, OnceLock};
    use std::time::{Duration, Instant};

    use ::evm2::evm::InterpreterRunner;
    use ::evm2::BaseEvmTypes;
    use ::evm2_jit::runtime::{
        ArtifactStore, CompilationEvent, CompilationKind, JitBackend, LookupCode, LookupRequest,
        RuntimeCacheKey, RuntimeConfig, RuntimeStatsSnapshot, RuntimeTuning,
    };
    use alloy::primitives::keccak256;
    use degenbot_bot::instruments::{record, CensusEvent};
    use degenbot_core::exit_report;
    use degenbot_core::process_exit;
    use degenbot_core::{op_error, op_info, op_warn};

    use crate::sim::evm2::handle::EVM2_PRODUCTION_SPEC;

    /// The generation stamp of one backend.
    ///
    /// Minted where this code CREATES a backend for a holder — the one place it
    /// owns a backend swap — so a sample's epoch is a fact about which backend
    /// it looked at, never an inference from the counters. A replacement
    /// backend's counters begin at zero and can reach, or pass, the previous
    /// snapshot's totals before the next sample, and a rewind alone would then
    /// measure straight across the swap.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) struct BackendEpoch(u64);

    impl std::fmt::Display for BackendEpoch {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "{}", self.0)
        }
    }

    /// Mints the next backend generation stamp. Starts at 1 so `0` stays free
    /// for "no backend yet".
    static BACKEND_EPOCHS: AtomicU64 = AtomicU64::new(1);

    /// The stamp the NEXT backend created for a holder carries.
    pub(super) fn next_backend_epoch() -> BackendEpoch {
        BackendEpoch(BACKEND_EPOCHS.fetch_add(1, Ordering::Relaxed))
    }

    /// The cumulative snapshot the previous sample reported, and the backend
    /// generation it belonged to.
    #[derive(Debug, Clone, Copy)]
    pub(super) struct LastSample {
        pub(super) epoch: BackendEpoch,
        pub(super) stats: RuntimeStatsSnapshot,
    }

    /// What one sample says about the interval since the previous one.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum IntervalSample {
        /// Nothing happened in the interval: no lookup and no gauge movement.
        Quiet,
        /// The interval names no measurement: the backend generation changed
        /// under it, or one generation restarted its counters. Reported absent
        /// and named, never as a zero delta and never as a measurement.
        Indeterminate {
            /// The generation the next baseline belongs to.
            epoch: BackendEpoch,
        },
        /// The interval's lookup deltas and the sample's live gauges.
        Measured {
            lookup_hits: u64,
            lookup_misses: u64,
            resident_entries: u64,
            jit_code_bytes: u64,
        },
    }

    /// The interval one sample names against `previous`, which is `None` on the
    /// first sample of a generation — there the cumulative counters ARE the
    /// interval, because the generation began at zero.
    pub(super) fn interval_sample(
        previous: Option<LastSample>,
        epoch: BackendEpoch,
        snapshot: RuntimeStatsSnapshot,
    ) -> IntervalSample {
        let previous = match previous {
            Some(previous) if previous.epoch != epoch => {
                // A different backend generation: its counters began again at
                // whatever the fresh backend has already reached, so nothing
                // spans the swap — whatever the numbers happen to say.
                return IntervalSample::Indeterminate { epoch };
            }
            // The fallback: one generation whose counters went backwards was
            // restarted in place (a recycle this code does not own). The rewind
            // can only ever name the interval absent, never a measurement.
            Some(previous) if counters_rewound(&snapshot, &previous.stats) => {
                return IntervalSample::Indeterminate { epoch };
            }
            previous => previous,
        };
        // Inside one epoch the counters are cumulative, so these subtractions
        // are exact: [`counters_rewound`] has already excluded the rewind a
        // saturating subtraction absorbs as a zero.
        let (hits, misses) =
            previous.map_or((snapshot.lookup_hits, snapshot.lookup_misses), |previous| {
                (
                    snapshot.lookup_hits - previous.stats.lookup_hits,
                    snapshot.lookup_misses - previous.stats.lookup_misses,
                )
            });
        let gauges_changed = previous.is_none_or(|previous| {
            previous.stats.resident_entries != snapshot.resident_entries
                || previous.stats.jit_code_bytes != snapshot.jit_code_bytes
        });
        if hits == 0 && misses == 0 && !gauges_changed {
            return IntervalSample::Quiet;
        }
        IntervalSample::Measured {
            lookup_hits: hits,
            lookup_misses: misses,
            resident_entries: snapshot.resident_entries,
            jit_code_bytes: snapshot.jit_code_bytes,
        }
    }

    /// Whether the backend restarted its cumulative counters between the two
    /// snapshots.
    ///
    /// Every field named here only ever grows. The gauges (`resident_entries`,
    /// the queue depths, the byte totals, and the derived `pending_jobs`) move
    /// either way, so they name no epoch.
    fn counters_rewound(after: &RuntimeStatsSnapshot, before: &RuntimeStatsSnapshot) -> bool {
        macro_rules! rewound {
            ($($field:ident),* $(,)?) => {
                $(after.$field < before.$field)||*
            };
        }
        rewound!(
            lookup_hits,
            lookup_misses,
            events_dropped,
            interpreter_fallbacks,
            commands_dropped,
            evictions,
            compilations_dispatched,
            compilations_succeeded,
            compilations_failed,
            compilations_discarded,
            jit_helper_spawns,
            jit_helper_spawn_failures,
            jit_helper_restarts,
            jit_helper_timeouts,
            jit_helper_disconnects,
            jit_helper_pause_requests,
            jit_helper_pause_acknowledgements,
            jit_helper_pause_failures,
            jit_helper_pause_timeouts,
            jit_helper_resume_requests,
            jit_helper_resume_failures,
        )
    }

    /// The process-shared holder: the backend (its telemetry and its durable
    /// store) plus the runner the engine holds.
    pub(super) struct Holder {
        pub(super) backend: JitBackend,
        pub(super) runner: Arc<dyn InterpreterRunner<BaseEvmTypes>>,
        /// The generation stamp of `backend`, minted where it was built.
        pub(super) epoch: BackendEpoch,
        /// The last sample reported, with the generation it belonged to.
        ///
        /// Guarding the whole sampling section, not just its arithmetic: the
        /// counters are read while this is held, so no read can straddle another
        /// sampler's interval.
        pub(super) last_sample: Mutex<Option<LastSample>>,
    }

    /// The process-shared holder slot: the serving holder plus the store ladder
    /// that decides when the durable store is tried again.
    ///
    /// `simulation.sim_jit` is resolved once, because a config switch is a
    /// boot-time decision; a store attempt is not, because its failure names
    /// nothing about the process's future.
    static SLOT: OnceLock<Option<Mutex<HolderSlot>>> = OnceLock::new();

    /// The holder this process serves, attempting the durable store when the
    /// ladder admits an attempt.
    pub(super) fn holder() -> Option<Arc<Holder>> {
        let slot = SLOT.get_or_init(arm).as_ref()?;
        let mut slot = match slot.lock() {
            Ok(slot) => slot,
            // The slot carries the holder and the retry clock only, so a
            // poisoned lock still serves — and still recovers.
            Err(poisoned) => poisoned.into_inner(),
        };
        slot.acquire(Instant::now(), durable_store)
    }

    /// How long a drain waits for the compile workers to be joined.
    ///
    /// The same window upstream's `sync_compile_timeout` gives a synchronous
    /// compile; a worker still inside LLVM past it is not waited for at exit,
    /// where the process has already reached the exit handlers.
    pub(super) const DRAIN_DEADLINE: Duration = Duration::from_secs(25);

    /// The status the exit drain leaves the process with when it overruns
    /// [`DRAIN_DEADLINE`].
    ///
    /// An exit handler is given no exit status to preserve, so the overrun
    /// names its own: fail-closed (a run that could not drain exits non-zero)
    /// rather than `0`, which would mask the failure.
    pub(super) const DRAIN_OVERRUN_EXIT_STATUS: i32 = 1;

    /// One opcode: the warm-up compile's whole program.
    const WARMUP_CODE: &[u8] = &[0x00];

    /// The warm-up compile request: a program that compiles in one translation
    /// unit, run only to construct LLVM's static state.
    fn warmup_request() -> LookupRequest<'static> {
        LookupRequest {
            key: RuntimeCacheKey {
                code_hash: keccak256(WARMUP_CODE),
                spec_id: EVM2_PRODUCTION_SPEC,
            },
            code: LookupCode::Bytes(WARMUP_CODE),
        }
    }

    /// Whether `simulation.sim_jit` arms the JIT in this process.
    fn arm() -> Option<Mutex<HolderSlot>> {
        if !degenbot_config::holder::config().simulation.sim_jit {
            return None;
        }
        let mut slot = HolderSlot::new();
        // LLVM constructs the statics its target-init path uses lazily, on the
        // first compile, and registers their destructors with the C exit
        // machinery THEN — after an earlier exit-handler installation, and
        // therefore (LIFO) running ahead of it. One tiny synchronous compile
        // here constructs that state before the exit handler is installed, so
        // those destructors sit behind the drain instead of ahead of it.
        if let Some(holder) = slot.acquire(Instant::now(), durable_store) {
            let warm = holder.backend.compile_jit_sync(warmup_request());
            if let Err(error) = warm {
                op_warn!(
                    domain = sim,
                    error = %error,
                    "the JIT warm-up compile failed; the exit drain may run after LLVM's lazily-constructed statics are destroyed"
                );
            }
        }
        register_process_hooks();
        Some(Mutex::new(slot))
    }

    /// Installs this process's JIT teardown, once per process: [`arm`] runs
    /// once, from `SLOT`'s `get_or_init`.
    ///
    /// The exit handler is installed only now — after the warm-up compile
    /// constructed LLVM's lazily-registered statics — so its LIFO position is
    /// ahead of every one of their destructors. The exit hook drains the slot
    /// terminally there; the clean-stop hook drains it at a session stop and
    /// leaves the slot serving, so a later session arms a fresh pool.
    fn register_process_hooks() {
        process_exit::install_exit_handler();
        process_exit::register_exit("evm2-jit", shutdown);
        process_exit::register_clean_stop("evm2-jit", release);
    }

    /// Takes the serving holder out of the slot under its lock.
    ///
    /// The caller drops the returned `Arc` OUTSIDE the lock: the drop joins the
    /// compile workers, and a `holder()` caller arriving during that join must
    /// not wait behind the slot lock for it.
    fn take_from_slot(
        take: impl FnOnce(&mut HolderSlot) -> Option<Arc<Holder>>,
    ) -> Option<Arc<Holder>> {
        let slot = SLOT.get()?.as_ref()?;
        let mut slot = match slot.lock() {
            Ok(slot) => slot,
            Err(poisoned) => poisoned.into_inner(),
        };
        take(&mut slot)
    }

    /// What one drain did, for the line both callers report.
    struct DrainOutcome {
        /// Whether the join finished inside [`DRAIN_DEADLINE`].
        joined: bool,
        /// Compiles dispatched and not yet settled when the drain began.
        in_flight: u64,
        /// Handles still holding the runner when the drain began: each keeps the
        /// backend (and with it the pool) alive past the holder's drop.
        shared_runners: usize,
        /// How long the drain took, in milliseconds.
        elapsed_ms: u64,
    }

    /// One drain defect, shared by both reporters so their condition ladders
    /// cannot drift.
    enum DrainAnomaly {
        ResidualHandles(usize),
        Overrun { elapsed_ms: u64, in_flight: u64 },
    }

    impl DrainOutcome {
        fn anomalies(&self) -> impl Iterator<Item = DrainAnomaly> {
            let residual = (self.shared_runners > 0)
                .then_some(DrainAnomaly::ResidualHandles(self.shared_runners));
            let overrun = (!self.joined).then_some(DrainAnomaly::Overrun {
                elapsed_ms: self.elapsed_ms,
                in_flight: self.in_flight,
            });
            residual.into_iter().chain(overrun)
        }
    }

    /// The label both clean-stop tracing reports carry.
    const CLEAN_STOP_DRAIN: &str = "clean-stop";

    /// Drops `holder` on a detached thread, waiting at most [`DRAIN_DEADLINE`]
    /// for the drop to finish.
    ///
    /// The drop IS the pool's join: the last `JitBackend` clone drops the
    /// backend thread, whose `WorkerPool` joins every compile worker. An
    /// in-process LLVM codegen cannot be cancelled (`cancel_in_flight` only
    /// reaches the out-of-process helper), so the deadline is the only bound.
    fn drain(holder: Option<Arc<Holder>>) -> DrainOutcome {
        let Some(holder) = holder else {
            return DrainOutcome {
                joined: true,
                in_flight: 0,
                shared_runners: 0,
                elapsed_ms: 0,
            };
        };
        let in_flight = in_flight_compiles(&holder.backend);
        let shared_runners = Arc::strong_count(&holder.runner).saturating_sub(1);
        let started = Instant::now();
        let handed = Arc::new(Mutex::new(Some(holder)));
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let worker_side = Arc::clone(&handed);
        let spawned = std::thread::Builder::new()
            .name("evm2-jit-drain".to_owned())
            .spawn(move || {
                let holder = match worker_side.lock() {
                    Ok(mut slot) => slot.take(),
                    Err(poisoned) => poisoned.into_inner().take(),
                };
                drop(holder);
                let _ = done_tx.send(());
            });
        let joined = if spawned.is_ok() {
            done_rx.recv_timeout(DRAIN_DEADLINE).is_ok()
        } else {
            // No thread to bound: the drop runs on this thread rather than
            // leaving the pool undrained.
            let holder = match handed.lock() {
                Ok(mut slot) => slot.take(),
                Err(poisoned) => poisoned.into_inner().take(),
            };
            drop(holder);
            true
        };
        let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        DrainOutcome {
            joined,
            in_flight,
            shared_runners,
            elapsed_ms,
        }
    }

    /// Compiles dispatched through `backend` and not yet settled.
    fn in_flight_compiles(backend: &JitBackend) -> u64 {
        let stats = backend.stats();
        stats.compilations_dispatched.saturating_sub(
            stats
                .compilations_succeeded
                .saturating_add(stats.compilations_failed)
                .saturating_add(stats.compilations_discarded),
        )
    }

    /// Reports one clean-stop drain through structured tracing (ADR-043).
    fn report_clean_stop_drain(outcome: &DrainOutcome) {
        for anomaly in outcome.anomalies() {
            match anomaly {
                DrainAnomaly::ResidualHandles(shared_runners) => op_warn!(
                    domain = sim,
                    drain = CLEAN_STOP_DRAIN,
                    shared_runners,
                    "handles still hold the JIT runner after the drain; the pool stays alive with them"
                ),
                DrainAnomaly::Overrun {
                    elapsed_ms,
                    in_flight,
                } => op_error!(
                    domain = sim,
                    drain = CLEAN_STOP_DRAIN,
                    elapsed_ms,
                    in_flight,
                    "the JIT drain overran its deadline; the compile workers are still running"
                ),
            }
        }
        if outcome.joined {
            op_info!(
                domain = sim,
                drain = CLEAN_STOP_DRAIN,
                elapsed_ms = outcome.elapsed_ms,
                in_flight = outcome.in_flight,
                "the JIT pool drained"
            );
        }
    }

    /// Reports an exit drain without tracing or TLS: a clean drain is silent,
    /// while a residual handle or an overrun names itself on fd 2.
    fn report_exit_drain(outcome: &DrainOutcome) {
        for anomaly in outcome.anomalies() {
            match anomaly {
                DrainAnomaly::ResidualHandles(shared_runners) => {
                    exit_report::write_line(format_args!(
                        "evm2-jit: handles still hold the JIT runner after the exit drain (shared_runners={shared_runners}); the pool stays alive with them"
                    ));
                }
                DrainAnomaly::Overrun {
                    elapsed_ms,
                    in_flight,
                } => {
                    exit_report::write_line(format_args!(
                        "evm2-jit: drain overran its deadline (elapsed_ms={elapsed_ms}, in_flight={in_flight}); compile workers still running"
                    ));
                }
            }
        }
    }

    /// The exit drain: seals the slot (terminal) and drops the holder, joining
    /// the compile workers inside [`DRAIN_DEADLINE`].
    ///
    /// Past the deadline the process leaves without running the remaining exit
    /// handlers: those are the C++ static destructors that would otherwise run
    /// against the compile the deadline did not wait out.
    pub(super) fn shutdown() {
        let outcome = drain(take_from_slot(HolderSlot::seal));
        report_exit_drain(&outcome);
        if !outcome.joined {
            process_exit::exit_without_handlers(DRAIN_OVERRUN_EXIT_STATUS);
        }
    }

    /// The clean-stop drain: drops the holder and joins the compile workers
    /// inside [`DRAIN_DEADLINE`], leaving the slot serving so the next demand
    /// arms a fresh pool.
    pub(super) fn release() {
        report_clean_stop_drain(&drain(take_from_slot(HolderSlot::release)));
    }

    /// Whether the slot may still serve or build a holder.
    ///
    /// [`HolderSlot::seal`] is terminal: the process is going away, and a
    /// demand that re-armed a pool after the exit drain would leave its workers
    /// alive while libc's exit handlers destroy the statics they use.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) enum SlotPhase {
        /// Serving and re-armable.
        Open,
        /// Exited: no holder is served, and none is built again.
        Sealed,
    }

    /// The holder currently serving this process, and what the last durable
    /// store attempt concluded.
    pub(super) struct HolderSlot {
        holder: Option<Arc<Holder>>,
        /// The last store attempt's conclusion — the ladder's own state.
        pub(super) store: StoreAttempt,
        /// Failed attempts in the current streak, for the warning's text.
        failures: u32,
        /// Whether the slot may still build or serve a holder.
        phase: SlotPhase,
    }

    /// What one durable-store attempt concluded, and when the next one is
    /// admitted.
    ///
    /// The store is a cache of persisted artifacts and every miss already
    /// compiles or interprets, so no attempt can cost the process its JIT: the
    /// fallback is a store-less holder. What a failed attempt must never do is
    /// decide the CAPABILITY — a damaged, unmounted or unreadable directory is
    /// repaired out of band, so this ladder keeps trying instead of
    /// remembering. A latch is the masked failure: one transient incident would
    /// make every later frame of the process recompile what a persisted
    /// artifact already covers.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) enum StoreAttempt {
        /// No attempt yet: the first [`HolderSlot::acquire`] makes one.
        Unmade,
        /// The serving holder preloaded the durable store; nothing to retry.
        Durable,
        /// The attempt at `failed_at` got no durable store, so the holder
        /// serving until the next admitted attempt is the store-less fallback.
        StoreLess {
            /// When the attempt failed, sized against [`STORE_RETRY_COOLDOWN`]
            /// for the next admitted attempt.
            failed_at: Instant,
        },
    }

    /// How long a store-less holder serves before the next open attempt.
    ///
    /// An attempt is a directory scan plus a link of every persisted artifact,
    /// so it cannot ride every [`holder`] call (that is once per per-epoch
    /// handle) — and it does not have to: the store only ever saves compile
    /// time, so recovering within a minute is indistinguishable from recovering
    /// on the first frame after the fault clears.
    pub(super) const STORE_RETRY_COOLDOWN: Duration = Duration::from_secs(60);

    impl HolderSlot {
        pub(super) fn new() -> Self {
            Self {
                holder: None,
                store: StoreAttempt::Unmade,
                failures: 0,
                phase: SlotPhase::Open,
            }
        }

        /// Takes the serving holder out for a clean stop and resets the store
        /// ladder, leaving the slot open: the next demand opens a fresh pool.
        pub(super) fn release(&mut self) -> Option<Arc<Holder>> {
            if self.phase == SlotPhase::Sealed {
                return None;
            }
            self.store = StoreAttempt::Unmade;
            self.failures = 0;
            self.holder.take()
        }

        /// Takes the serving holder out and seals the slot for good: nothing
        /// after the exit drain builds or serves a holder.
        pub(super) fn seal(&mut self) -> Option<Arc<Holder>> {
            self.phase = SlotPhase::Sealed;
            self.holder.take()
        }

        /// The holder to serve at `now`, attempting the durable store only when
        /// the ladder admits an attempt.
        ///
        /// `open` is the attempt itself (production: [`durable_store`]),
        /// injected so the ladder is testable without a filesystem.
        pub(super) fn acquire(
            &mut self,
            now: Instant,
            open: impl FnOnce() -> Option<Arc<dyn ArtifactStore>>,
        ) -> Option<Arc<Holder>> {
            if self.phase == SlotPhase::Sealed {
                return None;
            }
            if self.attempt_due(now) {
                match attempt_holder(open()) {
                    Some(built) => {
                        self.holder = Some(Arc::clone(&built.holder));
                        self.store = match built.store {
                            StoreCapability::Durable => StoreAttempt::Durable,
                            StoreCapability::StoreLess => self.record_failure(now),
                        };
                    }
                    // The JIT itself could not start. That cause names no
                    // permanent conclusion either (a failed thread spawn is
                    // usually resource pressure), so the next admitted attempt
                    // tries again instead of latching a runner-less process.
                    None => self.store = self.record_failure(now),
                }
            }
            self.holder.clone()
        }

        /// Whether the ladder admits a store attempt at `now`.
        fn attempt_due(&self, now: Instant) -> bool {
            match self.store {
                StoreAttempt::Unmade => true,
                StoreAttempt::Durable => false,
                StoreAttempt::StoreLess { failed_at } => {
                    now.saturating_duration_since(failed_at) >= STORE_RETRY_COOLDOWN
                }
            }
        }

        /// Counts one failed attempt and names it, then hands back the retryable
        /// conclusion it licenses.
        fn record_failure(&mut self, now: Instant) -> StoreAttempt {
            use degenbot_core::op_warn;

            self.failures = self.failures.saturating_add(1);
            op_warn!(
                domain = sim,
                attempt = self.failures,
                retry_after_secs = STORE_RETRY_COOLDOWN.as_secs(),
                "the durable AOT artifact store is unavailable; serving a store-less JIT and \
                 re-opening the store on a later attempt",
            );
            StoreAttempt::StoreLess { failed_at: now }
        }
    }

    /// One holder built from one store attempt, with what that attempt got.
    pub(super) struct Built {
        pub(super) holder: Arc<Holder>,
        /// Whether the backend preloaded the store this attempt handed it.
        pub(super) store: StoreCapability,
    }

    /// Whether a built holder's backend preloaded the durable store.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) enum StoreCapability {
        /// The backend preloaded the store: persisted artifacts are live.
        Durable,
        /// No store was handed in, or the backend refused the one it was: the
        /// build is the store-less fallback for THIS attempt.
        StoreLess,
    }

    /// Builds one holder from one store attempt.
    ///
    /// `None` only when the JIT itself cannot start. A store the backend refuses
    /// to preload (an unlinkable object, an unreadable directory) must not cost
    /// the process its JIT: the build falls back to a store-less backend and
    /// reports the capability the fallback serves.
    pub(super) fn attempt_holder(store: Option<Arc<dyn ArtifactStore>>) -> Option<Built> {
        use degenbot_core::op_warn;

        let handed = store.is_some();
        let mut capability = if handed {
            StoreCapability::Durable
        } else {
            StoreCapability::StoreLess
        };
        let backend = match JitBackend::new(backend_config(store)) {
            Ok(backend) => backend,
            Err(error) if handed => {
                capability = StoreCapability::StoreLess;
                op_warn!(
                    domain = sim,
                    error = %error,
                    "the AOT artifact store was rejected; the JIT continues without persisted artifacts",
                );
                JitBackend::new(backend_config(None)).ok()?
            }
            Err(_) => return None,
        };
        let runner: Arc<dyn InterpreterRunner<BaseEvmTypes>> = Arc::new(
            ::evm2_jit::evm2_evm::JitInterpreterRunner::new(backend.clone()),
        );
        Some(Built {
            holder: Arc::new(Holder {
                backend,
                runner,
                epoch: next_backend_epoch(),
                last_sample: Mutex::new(None),
            }),
            store: capability,
        })
    }

    /// The production runner's backend config: worker-pool compile mode over
    /// the durable artifact store when one opens, tuned by [`runtime_tuning`],
    /// with the compile-telemetry callback installed.
    pub(super) fn backend_config(store: Option<Arc<dyn ArtifactStore>>) -> RuntimeConfig {
        let tuning = runtime_tuning(sim_fanout_width());
        let on_compilation: Arc<dyn Fn(CompilationEvent) + Send + Sync> =
            Arc::new(report_compilation);
        RuntimeConfig {
            enabled: true,
            blocking: false,
            store,
            tuning,
            on_compilation: Some(on_compilation),
            ..RuntimeConfig::default()
        }
    }

    /// `simulation.pipeline_concurrency` — sims in flight per block, the width
    /// every pool decision below is sized against (the schema clamps it to at
    /// least 1 at the use site, so this clamps too).
    pub(super) fn sim_fanout_width() -> usize {
        degenbot_config::holder::config()
            .simulation
            .pipeline_concurrency
            .max(1)
    }

    /// The worker pool's tuning, sized from the sim fan-out width.
    ///
    /// Two knobs track the fleet, because upstream's values are machine-generic
    /// in a backend that sits inside a declared per-block fan-out:
    ///
    /// - `jit_hot_threshold` (upstream 8) becomes the fan-out width: that is how
    ///   many sims touch the same bytecode inside ONE block, so a contract any
    ///   single block's candidate set exercises is promoted within that block's
    ///   own latency budget instead of after several blocks of counting. On the
    ///   reference fleet (width 8) the value coincides with the default;
    ///   a widened or narrowed fan-out tracks with it.
    /// - `jit_worker_count` (upstream `clamp(ceil(cpus/2), 1, 4)`) becomes half
    ///   the fan-out width, capped by that upstream ceiling: compilation
    ///   competes for the same cores the fan-out runs on, so the pool takes a
    ///   smaller slice than the sims it serves, and more workers than distinct
    ///   hot contracts would only idle threads.
    /// - `shutdown_timeout` (upstream 5 s) becomes [`DRAIN_DEADLINE`] plus a
    ///   margin: the pool's join runs inside the backend's drop, which waits at
    ///   most this long for the workers to finish. A timeout that fires before
    ///   the drain's own deadline would leave the compile workers alive while
    ///   reporting the backend dropped.
    ///
    /// Every other knob stays at [`RuntimeTuning::default`], for these reasons:
    ///
    /// - `channel_capacity` / `max_events_per_drain` (4096): one lookup event
    ///   per executed frame. A full fan-out wave is a few dozen events, three
    ///   orders below the ring, and the overflow cost is only hotness credit
    ///   (the next wave re-counts).
    /// - `event_drain_interval` (100 ms): the promotion is dispatched within
    ///   100 ms of the miss; the compile itself costs hundreds of ms and only
    ///   helps LATER blocks anyway, so this granularity is not the binding term.
    /// - `jit_max_pending_jobs` (2048): it also sizes the hotness bookkeeping
    ///   table at 10x (20480 keys), the room the tracked contract set needs;
    ///   the in-flight job cap itself is never approached, since jobs are one
    ///   per distinct hot code hash.
    /// - `jit_worker_queue_capacity` (64 per worker): queued jobs are distinct
    ///   hot keys, not frames.
    /// - `jit_max_bytecode_len` (24 KiB): above the injected executor runtime
    ///   (~15 KiB, the hottest contract), so the legitimate set compiles; larger
    ///   one-offs interpret rather than paying a multi-second compile.
    /// - `resident_code_cache_bytes` (1 GiB), `idle_evict_duration` (600 s),
    ///   `eviction_sweep_interval` (60 s): a few hundred compiled pool contracts
    ///   cost tens of MB, so the byte budget only watches for a runaway, while
    ///   the idle sweep keeps one-off bytecode (an attacker's throwaway
    ///   contracts) from accumulating — the hot set is re-hit every block and
    ///   never idle.
    /// - `compiler_recycle_threshold` (1000): a process that runs for days
    ///   reclaims LLVM's accumulated memory periodically.
    /// - `sync_compile_timeout` (30 s), `jit_timeout` (5 s), and the helper
    ///   memory/CPU limits: the first is unreachable in pool mode (no
    ///   synchronous waits on the lookup path), and the rest belong to the
    ///   out-of-process helper this backend does not use.
    /// - the JIT/AOT optimization levels and the `single_error` / dedup / DSE /
    ///   debug-assertion switches: compiler correctness and speed knobs, not
    ///   fleet sizing.
    pub(super) fn runtime_tuning(fanout_width: usize) -> RuntimeTuning {
        let upstream = RuntimeTuning::default();
        RuntimeTuning {
            jit_hot_threshold: fanout_width,
            jit_worker_count: (fanout_width / 2).clamp(1, upstream.jit_worker_count),
            shutdown_timeout: DRAIN_DEADLINE + Duration::from_secs(5),
            ..upstream
        }
    }

    /// Opens the durable AOT artifact store the prep lane
    /// (`aot-prepare-executor`) fills.
    ///
    /// A store that fails to open is a warn-and-continue `None`: a damaged
    /// cache directory must never keep the engine from running, and the JIT is
    /// fine without it (misses compile or interpret exactly as before).
    pub(super) fn durable_store() -> Option<Arc<dyn ArtifactStore>> {
        use degenbot_core::op_warn;

        let dir = crate::sim::evm2::aot_store::default_artifact_dir();
        match crate::sim::evm2::aot_store::DurableArtifactStore::new(&dir) {
            Ok(store) => Some(Arc::new(store)),
            Err(error) => {
                op_warn!(
                    domain = sim,
                    dir = %dir.display(),
                    error = %error,
                    "the AOT artifact store did not open; the JIT runs without persisted artifacts",
                );
                None
            }
        }
    }

    /// The backend's `on_compilation` callback: one census event per
    /// compilation attempt, carrying the event's own wall time.
    fn report_compilation(event: CompilationEvent) {
        record(CensusEvent::JitCompilation {
            kind: match event.kind {
                CompilationKind::Jit => "jit",
                CompilationKind::Aot => "aot",
            },
            success: event.success,
            secs: event.duration.as_secs_f64(),
        });
    }

    /// Reports the backend's counters as deltas since the previous sample, plus
    /// its live gauges. A quiet sample (no lookups since the last one, gauges
    /// unchanged) reports nothing, so the emit site may call this as
    /// often as it likes and the totals stay exact regardless of cadence.
    ///
    /// A backend whose generation changed, or whose counters restarted, between
    /// the two samples has no interval to report: the sample is named and
    /// dropped, and the new snapshot becomes the next baseline. Emitting that
    /// interval as a zero (or as the counters' coincidence) would bury the
    /// reset in the numbers.
    pub(super) fn sample_into_census(holder: &Holder) {
        match sample_with(holder, JitBackend::stats) {
            IntervalSample::Quiet => {}
            IntervalSample::Indeterminate { epoch } => op_warn!(
                domain = sim,
                epoch = %epoch,
                "the JIT backend's counters do not name this interval (a replaced backend or a restarted counter set); the lookup delta is absent, not zero",
            ),
            IntervalSample::Measured {
                lookup_hits,
                lookup_misses,
                resident_entries,
                jit_code_bytes,
            } => record(CensusEvent::JitBackendSample {
                lookup_hits,
                lookup_misses,
                resident_programs: resident_entries,
                code_bytes: jit_code_bytes,
            }),
        }
    }

    /// One sampling critical section: reads the backend's counters through
    /// `read`, names the interval against the baseline and advances the
    /// baseline — all under the sampler lock.
    ///
    /// Serializing the READ with the apply is the point: a snapshot taken
    /// outside the lock can belong to either side of another sampler's interval,
    /// and no post-hoc stamp can repair that (an ordered stamp over unordered
    /// reads still measures a delta backwards).
    ///
    /// `read` is injected so a test can hold the section open; production
    /// passes [`JitBackend::stats`].
    pub(super) fn sample_with<F>(holder: &Holder, read: F) -> IntervalSample
    where
        F: FnOnce(&JitBackend) -> RuntimeStatsSnapshot,
    {
        let mut last = match holder.last_sample.lock() {
            Ok(last) => last,
            // The section only passes the previous snapshot through, so a
            // poisoned lock still carries a usable baseline.
            Err(poisoned) => poisoned.into_inner(),
        };
        let snapshot = read(&holder.backend);
        let previous = *last;
        let interval = interval_sample(previous, holder.epoch, snapshot);
        let epoch = match interval {
            IntervalSample::Indeterminate { epoch } => epoch,
            IntervalSample::Quiet | IntervalSample::Measured { .. } => {
                previous.map_or(holder.epoch, |previous| previous.epoch)
            }
        };
        last.replace(LastSample {
            epoch,
            stats: snapshot,
        });
        interval
    }
}

#[cfg(all(test, feature = "evm2-jit"))]
#[expect(clippy::expect_used)]
mod tests {
    use std::ffi::OsStr;
    use std::path::Component;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use ::evm2_jit::eyre;
    use ::evm2_jit::runtime::{
        ArtifactKey, ArtifactManifest, ArtifactStore, JitBackend, LookupCode, LookupDecision,
        LookupMissReason, LookupRequest, RuntimeCacheKey, RuntimeConfig, RuntimeStatsSnapshot,
        RuntimeTuning, StoredArtifact,
    };
    use alloy::primitives::keccak256;
    use degenbot_core::telemetry::test_support::Capture;

    use crate::sim::evm2::aot_store;
    use crate::sim::evm2::handle::EVM2_PRODUCTION_SPEC;

    /// A store every read fails on — the damaged cache directory.
    struct BrokenStore;

    impl ArtifactStore for BrokenStore {
        fn load_all(&self) -> eyre::Result<Vec<(ArtifactKey, StoredArtifact)>> {
            Err(eyre::eyre!("read artifact store directory failed"))
        }

        fn load(&self, _key: &ArtifactKey) -> eyre::Result<Option<StoredArtifact>> {
            Ok(None)
        }

        fn store(
            &self,
            _key: &ArtifactKey,
            _manifest: &ArtifactManifest,
            _object_bytes: &[u8],
        ) -> eyre::Result<()> {
            Ok(())
        }

        fn delete(&self, _key: &ArtifactKey) -> eyre::Result<()> {
            Ok(())
        }

        fn clear(&self) -> eyre::Result<()> {
            Ok(())
        }
    }

    /// A one-opcode program: compilable, and fast enough that the blocking
    /// contrast below costs one translation rather than a contract's worth.
    fn lookup_request() -> LookupRequest<'static> {
        const CODE: &[u8] = &[0x00];
        LookupRequest {
            key: RuntimeCacheKey {
                code_hash: keccak256(CODE),
                spec_id: EVM2_PRODUCTION_SPEC,
            },
            code: LookupCode::Bytes(CODE),
        }
    }

    #[test]
    fn the_holder_opens_the_durable_store_under_the_state_dir() {
        let dir = aot_store::default_artifact_dir();
        assert_eq!(
            dir.file_name(),
            Some(OsStr::new(aot_store::ARTIFACT_DIR_NAME)),
            "the store is the state root's artifact subdirectory: {}",
            dir.display()
        );
        assert!(
            !dir.components()
                .any(|component| matches!(component, Component::Normal(name) if name == "~")),
            "the state root expands instead of leaving a literal `~` component: {}",
            dir.display()
        );

        let root = {
            use std::sync::atomic::{AtomicU64, Ordering};
            static SEQUENCE: AtomicU64 = AtomicU64::new(0);
            let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
            std::env::temp_dir().join(format!(
                "degenbot-jit-store-{}-{sequence}",
                std::process::id()
            ))
        };
        let store = aot_store::DurableArtifactStore::new(&root)
            .expect("the durable store opens at a temp root");
        assert!(
            store.load_all().expect("the opened store lists").is_empty(),
            "a fresh temp store lists empty"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_broken_store_costs_the_artifacts_not_the_jit() {
        let built = super::armed::attempt_holder(Some(Arc::new(BrokenStore))).expect(
            "a store the backend cannot preload must fall back to a store-less backend, \
             never to no runner",
        );
        assert_eq!(
            built.store,
            super::armed::StoreCapability::StoreLess,
            "the fallback names the capability it serves, so the ladder can retry it"
        );
    }

    /// A store the backend accepts and finds empty — the "the fault cleared"
    /// half of the store ladder's tests.
    struct EmptyStore;

    impl ArtifactStore for EmptyStore {
        fn load_all(&self) -> eyre::Result<Vec<(ArtifactKey, StoredArtifact)>> {
            Ok(Vec::new())
        }

        fn load(&self, _key: &ArtifactKey) -> eyre::Result<Option<StoredArtifact>> {
            Ok(None)
        }

        fn store(
            &self,
            _key: &ArtifactKey,
            _manifest: &ArtifactManifest,
            _object_bytes: &[u8],
        ) -> eyre::Result<()> {
            Ok(())
        }

        fn delete(&self, _key: &ArtifactKey) -> eyre::Result<()> {
            Ok(())
        }

        fn clear(&self) -> eyre::Result<()> {
            Ok(())
        }
    }

    fn healthy_store() -> Arc<dyn ArtifactStore> {
        Arc::new(EmptyStore)
    }

    /// The store-less holder — the shape every backend-only test drives.
    fn store_less_holder() -> Arc<super::armed::Holder> {
        super::armed::attempt_holder(None)
            .expect("the store-less backend starts")
            .holder
    }

    /// The store ladder's contract: an unusable store is a fact about ONE
    /// attempt, never a capability the process concludes.
    ///
    /// An unmounted, damaged or unreadable artifact directory is repaired out of
    /// band, so an attempt that failed must leave the process able to open the
    /// store later. A process-permanent store-less latch is the masked failure:
    /// one incident, and every frame of the process's life interprets or
    /// compiles what a persisted artifact already covers.
    #[test]
    fn a_transient_store_failure_recovers_on_the_next_attempt_and_never_latches_store_less() {
        use std::cell::Cell;
        use std::time::Instant;

        use super::armed::{HolderSlot, StoreAttempt, STORE_RETRY_COOLDOWN};

        let mut slot = HolderSlot::new();
        let now = Instant::now();
        let opens = Cell::new(0_u32);
        let fail_open = || {
            opens.set(opens.get() + 1);
            None
        };
        let open_healthy = || {
            opens.set(opens.get() + 1);
            Some(healthy_store())
        };

        // Attempt 1: the store does not open — the transient cause.
        let store_less = slot
            .acquire(now, fail_open)
            .expect("a store that does not open must not cost the process its JIT");
        assert_eq!(
            slot.store,
            StoreAttempt::StoreLess { failed_at: now },
            "a failed attempt is recorded as retryable, never as the process's capability"
        );
        assert_eq!(opens.get(), 1);

        // The hot path (`holder()` once per per-epoch handle) serves the
        // fallback without re-opening the store on every call.
        let served = slot
            .acquire(now, open_healthy)
            .expect("the store-less fallback keeps serving");
        assert_eq!(opens.get(), 1, "no attempt is admitted before the cooldown");
        assert!(
            Arc::ptr_eq(&store_less, &served),
            "the same fallback holder serves the cooldown out"
        );

        // The next admitted attempt opens the store the repair restored.
        let recovered = slot
            .acquire(now + STORE_RETRY_COOLDOWN, open_healthy)
            .expect("the recovered holder serves");
        assert_eq!(opens.get(), 2);
        assert_eq!(
            slot.store,
            StoreAttempt::Durable,
            "the recovered attempt's durable store is the process's capability now"
        );
        assert!(
            !Arc::ptr_eq(&store_less, &recovered),
            "recovery builds a holder over the store; it never re-serves the store-less one"
        );
    }

    /// The backend can refuse a store it opened (an unlinkable object, a
    /// mismatched manifest): the fallback names THIS attempt's artifact set, so
    /// it rides the same ladder instead of latching store-less.
    #[test]
    fn a_refused_store_preload_is_retried_rather_than_latched() {
        use std::time::Instant;

        use super::armed::{HolderSlot, StoreAttempt, STORE_RETRY_COOLDOWN};

        let mut slot = HolderSlot::new();
        let now = Instant::now();

        slot.acquire(now, || Some(Arc::new(BrokenStore)))
            .expect("a store the backend refuses to preload must not cost the process its JIT");
        assert_eq!(
            slot.store,
            StoreAttempt::StoreLess { failed_at: now },
            "a refused preload is this attempt's conclusion, not the process's capability"
        );

        slot.acquire(now + STORE_RETRY_COOLDOWN, || Some(healthy_store()))
            .expect("the recovered holder serves");
        assert_eq!(slot.store, StoreAttempt::Durable);
    }

    /// The production backend starts in worker-pool mode: the config says
    /// `blocking: false`, and a cold lookup answers `NotReady` — the frame
    /// interprets instead of waiting on LLVM. The blocking contrast below pins
    /// the same lookup the other way, so this cannot pass on a backend that
    /// silently ignored the knob.
    #[test]
    fn the_production_backend_starts_in_pool_mode() {
        let config = super::armed::backend_config(None);
        assert!(
            !config.blocking,
            "production must never compile on the lookup path"
        );
        assert!(config.enabled, "the armed holder enables the backend");

        let backend = JitBackend::new(config).expect("the pool-mode backend starts");
        let decision = backend.lookup(lookup_request());
        assert!(
            matches!(
                decision,
                LookupDecision::Unavailable(LookupMissReason::NotReady)
            ),
            "a cold pool-mode lookup defers to the interpreter; got {decision:?}"
        );
    }

    /// The blocking mode the JIT-parity gate keeps is the opposite behaviour on
    /// the same lookup: it compiles before the frame runs.
    #[test]
    fn blocking_mode_compiles_where_the_pool_defers() {
        let backend = JitBackend::new(RuntimeConfig {
            enabled: true,
            blocking: true,
            ..RuntimeConfig::default()
        })
        .expect("the blocking backend starts");
        let decision = backend.lookup(lookup_request());
        assert!(
            matches!(decision, LookupDecision::Compiled(_)),
            "blocking mode compiles synchronously; got {decision:?}"
        );
    }

    /// The tuning is the fleet's, not upstream's machine-generic guess: the hot
    /// threshold is the declared fan-out width, the worker count is half of it
    /// capped by upstream's machine-aware ceiling, and everything else is the
    /// upstream default the tuning rationale argues for.
    #[test]
    fn the_production_tuning_tracks_the_sim_fanout() {
        let upstream = RuntimeTuning::default();
        for width in [1_usize, 2, 8, 64] {
            let tuning = super::armed::runtime_tuning(width);
            assert_eq!(tuning.jit_hot_threshold, width);
            assert_eq!(
                tuning.jit_worker_count,
                (width / 2).clamp(1, upstream.jit_worker_count),
                "workers track half the fan-out width, capped by upstream's ceiling"
            );
            assert!(
                tuning.jit_worker_count >= 1,
                "a pool with no worker never compiles"
            );
            assert_eq!(tuning.channel_capacity, upstream.channel_capacity);
            assert_eq!(tuning.max_events_per_drain, upstream.max_events_per_drain);
            assert_eq!(tuning.jit_max_pending_jobs, upstream.jit_max_pending_jobs);
            assert_eq!(tuning.jit_max_bytecode_len, upstream.jit_max_bytecode_len);
            assert_eq!(
                tuning.resident_code_cache_bytes,
                upstream.resident_code_cache_bytes
            );
        }

        let configured = super::armed::sim_fanout_width();
        assert_eq!(
            super::armed::backend_config(None).tuning.jit_hot_threshold,
            configured,
            "the armed backend is tuned from the sim fan-out width"
        );
    }

    /// The holder keeps the backend reachable for telemetry, and the sampler
    /// reads the compile it reports: a compile through the holder's backend
    /// lands in the snapshot the metrics sampler turns into deltas.
    #[test]
    fn the_holder_exposes_the_backend_compile_telemetry() {
        let holder = store_less_holder();
        holder
            .backend
            .compile_jit_sync(lookup_request())
            .expect("a one-opcode program compiles");
        let stats = holder.backend.stats();
        assert!(
            stats.compilations_succeeded >= 1,
            "the adapter reports the backend's successful compilations: {stats:?}"
        );

        // The sampler reports first-seen counters, then goes quiet.
        super::armed::sample_into_census(&holder);
        super::armed::sample_into_census(&holder);
    }

    /// A backend that restarted its counters between two samples names no
    /// interval: the sample is absent and flagged, never the 0/0 a saturating
    /// subtraction reports for it.
    ///
    /// A fresh backend IS the reset: nothing zeroes a live backend's counters in
    /// place (the compiler recycle restarts LLVM's dylib, not the counters), so
    /// the counters a sample sees restart exactly when the holder's backend is
    /// replaced.
    #[test]
    fn a_backend_reset_between_samples_is_absent_not_a_zero_delta() {
        use super::armed::{interval_sample, IntervalSample, LastSample};

        let busy = store_less_holder();
        busy.backend
            .compile_jit_sync(lookup_request())
            .expect("a one-opcode program compiles");
        let previous = LastSample {
            epoch: busy.epoch,
            stats: busy.backend.stats(),
        };

        let fresh = store_less_holder();
        let after = fresh.backend.stats();
        assert!(
            previous.stats.compilations_succeeded > after.compilations_succeeded,
            "the fresh backend's counters restart at zero: {after:?}"
        );
        assert_eq!(
            interval_sample(Some(previous), fresh.epoch, after),
            IntervalSample::Indeterminate { epoch: fresh.epoch },
            "a replaced backend names no interval; the sample must be flagged, not reported as 0/0"
        );
        assert!(
            after.lookup_hits == 0 && after.lookup_misses == 0,
            "the 0/0 a saturating subtraction would report is exactly what the absent sample must not carry"
        );

        // The replacement's snapshot is the next baseline, so the sample after
        // it measures again instead of staying quiet.
        let mut next = after;
        next.lookup_hits = 1;
        assert_eq!(
            interval_sample(
                Some(LastSample {
                    epoch: fresh.epoch,
                    stats: after
                }),
                fresh.epoch,
                next
            ),
            IntervalSample::Measured {
                lookup_hits: 1,
                lookup_misses: 0,
                resident_entries: next.resident_entries,
                jit_code_bytes: next.jit_code_bytes,
            },
        );
    }

    /// The counter read happens INSIDE the sampling critical section: a sample
    /// cannot read the backend unless it also holds the lock that closes the
    /// previous interval, which is what makes an ordering stamp unnecessary.
    #[test]
    fn the_counter_read_happens_under_the_sampler_lock() {
        use super::armed::{sample_with, IntervalSample, LastSample};

        let holder = store_less_holder();
        let base = holder.backend.stats();
        // The baseline first, so the measured interval below is the movement
        // after it.
        let baseline = sample_with(&holder, |_| base);
        assert!(
            !matches!(baseline, IntervalSample::Indeterminate { .. }),
            "the first sample of a generation measures, it does not claim a reset"
        );

        let mut held_during_read = false;
        let interval = sample_with(&holder, |_| {
            // Nobody else can be inside a sample while this read runs.
            held_during_read = holder.last_sample.try_lock().is_err();
            RuntimeStatsSnapshot {
                lookup_hits: base.lookup_hits.saturating_add(5),
                ..base
            }
        });
        assert!(
            held_during_read,
            "the read must run while the sampler lock is held, or a read can straddle another interval"
        );
        assert_eq!(
            interval,
            IntervalSample::Measured {
                lookup_hits: 5,
                lookup_misses: 0,
                resident_entries: base.resident_entries,
                jit_code_bytes: base.jit_code_bytes,
            },
            "the section reads, names and applies as one step"
        );
        let last: Option<LastSample> =
            *holder.last_sample.lock().expect("the lock is not poisoned");
        assert_eq!(
            last.map(|last| last.stats.lookup_hits),
            Some(base.lookup_hits.saturating_add(5)),
            "the baseline advanced to the snapshot the read returned"
        );
    }

    /// Two samplers running at once account for every counter move exactly
    /// once.
    ///
    /// The movement and the read are one step here (the move happens inside the
    /// injected read), because a live backend drains its lookup counters on its
    /// own loop: sampling that cadence would pin the backend, not this section.
    #[test]
    fn concurrent_samplers_account_for_every_counter_move_exactly_once() {
        use std::sync::mpsc;

        use super::armed::{sample_with, IntervalSample};

        const MOVES: u64 = 64;
        let holder = store_less_holder();
        let base = holder.backend.stats();
        // The zero baseline: the counters as they stand.
        let _ = sample_with(&holder, |_| base);

        let movement = std::sync::atomic::AtomicU64::new(0);
        let (sender, receiver) = mpsc::channel();
        std::thread::scope(|scope| {
            for _ in 0..2 {
                let sender = sender.clone();
                let movement = &movement;
                let holder = Arc::clone(&holder);
                scope.spawn(move || {
                    for _ in 0..MOVES {
                        let interval = sample_with(&holder, |_| {
                            let hits = movement
                                .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                                .saturating_add(1);
                            RuntimeStatsSnapshot {
                                lookup_hits: base.lookup_hits.saturating_add(hits),
                                ..base
                            }
                        });
                        sender.send(interval).expect("the collector is open");
                    }
                });
            }
        });
        drop(sender);
        let intervals: Vec<IntervalSample> = receiver.iter().collect();
        assert_eq!(
            intervals.len() as u64,
            2 * MOVES,
            "every sample returned an interval"
        );
        assert!(
            intervals
                .iter()
                .all(|interval| !matches!(interval, IntervalSample::Indeterminate { .. })),
            "no interval is absent when the read and the apply cannot interleave"
        );
        let measured: u64 = intervals
            .iter()
            .filter_map(|interval| match interval {
                IntervalSample::Measured { lookup_hits, .. } => Some(*lookup_hits),
                IntervalSample::Quiet | IntervalSample::Indeterminate { .. } => None,
            })
            .sum();
        assert_eq!(
            measured,
            2 * MOVES,
            "the applied deltas sum to the counter movement — every move counted once, none twice"
        );
    }

    /// A replacement backend whose counters have already CAUGHT UP with (here:
    /// passed) the previous snapshot is still named a reset: the generation
    /// stamp is minted at the backend's creation, so no counter coincidence can
    /// make the interval look like a measurement taken across the swap.
    #[test]
    fn a_replacement_backend_that_caught_up_is_indeterminate_not_measured() {
        use super::armed::{interval_sample, next_backend_epoch, IntervalSample, LastSample};

        let busy = store_less_holder();
        busy.backend
            .compile_jit_sync(lookup_request())
            .expect("a one-opcode program compiles");
        let previous_stats = busy.backend.stats();
        let previous = LastSample {
            epoch: busy.epoch,
            stats: previous_stats,
        };

        // The replacement backend's cumulative counters are ABOVE the snapshot
        // the previous sample reported, so a rewind cannot betray the swap —
        // exactly the case a counter-only heuristic measures straight through.
        let caught_up = RuntimeStatsSnapshot {
            lookup_hits: previous_stats.lookup_hits.saturating_add(10),
            lookup_misses: previous_stats.lookup_misses.saturating_add(10),
            ..previous_stats
        };
        let replacement = next_backend_epoch();
        assert_eq!(
            interval_sample(Some(previous), replacement, caught_up),
            IntervalSample::Indeterminate {
                epoch: replacement
            },
            "the generation stamp names the swap the counters hide; the interval must be absent, never measured"
        );

        // One generation whose counters went backwards is the fallback signal,
        // and it too names the interval absent rather than a measurement. The
        // compile above guarantees this counter is non-zero, so the rewind is a
        // real decrease.
        let rewound = RuntimeStatsSnapshot {
            compilations_succeeded: previous_stats.compilations_succeeded.saturating_sub(1),
            ..previous_stats
        };
        assert_eq!(
            interval_sample(Some(previous), busy.epoch, rewound),
            IntervalSample::Indeterminate { epoch: busy.epoch },
            "a restarted counter set inside one generation is absent, never a measurement"
        );
    }

    // ── Process teardown ────────────────────────────────────────────────────
    //
    // The pool's exit drain can only be observed from outside the test that
    // leaves a compile in flight: the child below arms the process slot,
    // dispatches one slow compile and returns from its body while the worker is
    // still inside LLVM, and the parent reads the child's exit status.

    /// The child's own verdicts, so the parent reads one number rather than
    /// reconstructing the failure from prose.
    const CHILD_EXIT_NOT_SEALED: i32 = 71;
    /// The drain returned while the pool's compile workers were still alive:
    /// the join did not happen.
    const CHILD_EXIT_WORKERS_ALIVE: i32 = 72;
    /// The clean-stop chain did not drain the pool: the slot served the same
    /// holder again.
    const CHILD_EXIT_REARM_SAME_POOL: i32 = 73;

    const CHILD_TEST_TIMEOUT: Duration = Duration::from_secs(30);

    /// The compile workers the upstream pool names `evm2_jit-<NN>`, counted by
    /// reading `/proc/self/task`. Outside unix the count is zero, and the parent
    /// tests are unix-only (so is the exit handler).
    fn live_jit_workers() -> usize {
        let Ok(tasks) = std::fs::read_dir("/proc/self/task") else {
            return 0;
        };
        tasks
            .filter_map(Result::ok)
            .filter(|task| {
                std::fs::read_to_string(task.path().join("comm"))
                    .is_ok_and(|comm| comm.trim_start().starts_with("evm2_jit-"))
            })
            .count()
    }

    /// A joined thread can remain visible in `/proc/self/task` for a short
    /// scheduler window after join returns; wait it out so the child probe
    /// observes a real leak rather than the transient task entry.
    fn jit_workers_drained(timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if live_jit_workers() == 0 {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// A compile large enough that codegen outlives the milliseconds between the
    /// dispatch observation and the process leaving `main`: straight-line code
    /// just under the tuning's `jit_max_bytecode_len`.
    fn slow_lookup_request() -> LookupRequest<'static> {
        const REPEATS: usize = 3800;
        let mut code = Vec::with_capacity(REPEATS * 6 + 1);
        for _ in 0..REPEATS {
            // PUSH1 1, PUSH1 2, ADD, POP
            code.extend_from_slice(&[0x60, 0x01, 0x60, 0x02, 0x01, 0x50]);
        }
        code.push(0x00);
        let code: &'static [u8] = Box::leak(code.into_boxed_slice());
        LookupRequest {
            key: RuntimeCacheKey {
                code_hash: keccak256(code),
                spec_id: EVM2_PRODUCTION_SPEC,
            },
            code: LookupCode::Bytes(code),
        }
    }

    /// One child-process scenario spawned by the parent tests.
    #[cfg(unix)]
    #[derive(Clone, Copy, Debug)]
    enum ChildScenario {
        ExitWhileCompileInFlight,
        CleanStopReleasesThenRearmsThenExitSeals,
        ExitWithFmtSubscriber,
        PanickingExitHookWithFmtSubscriber,
        CleanStopDrainEmitsTracingEvent,
    }

    #[cfg(unix)]
    impl ChildScenario {
        const ALL: [Self; 5] = [
            Self::ExitWhileCompileInFlight,
            Self::CleanStopReleasesThenRearmsThenExitSeals,
            Self::ExitWithFmtSubscriber,
            Self::PanickingExitHookWithFmtSubscriber,
            Self::CleanStopDrainEmitsTracingEvent,
        ];

        fn name(self) -> &'static str {
            match self {
                Self::ExitWhileCompileInFlight => "exit_while_a_compile_is_in_flight",
                Self::CleanStopReleasesThenRearmsThenExitSeals => {
                    "clean_stop_releases_then_rearms_then_exit_seals"
                }
                Self::ExitWithFmtSubscriber => "exit_with_fmt_subscriber",
                Self::PanickingExitHookWithFmtSubscriber => {
                    "panicking_exit_hook_with_fmt_subscriber"
                }
                Self::CleanStopDrainEmitsTracingEvent => "clean_stop_drain_emits_tracing_event",
            }
        }

        fn from_name(name: &str) -> Option<Self> {
            Self::ALL
                .into_iter()
                .find(|scenario| scenario.name() == name)
        }
    }

    /// Spawns the single ignored child dispatcher for `scenario` in this test
    /// binary and returns its exit status plus captured stderr.
    #[cfg(unix)]
    fn run_child_scenario(scenario: ChildScenario) -> (std::process::ExitStatus, String) {
        let exe = std::env::current_exe().expect("the running test binary");
        let module = module_path!();
        let module = module
            .strip_prefix("degenbot_simulation::")
            .unwrap_or(module);
        let child = std::process::Command::new(exe)
            .env("DEGENBOT_TEST_CHILD_SCENARIO", scenario.name())
            .args([
                "--ignored",
                "--exact",
                "--nocapture",
                &format!("{module}::child_scenario"),
            ])
            .output()
            .expect("spawn the child test");
        let stderr = String::from_utf8_lossy(&child.stderr).into_owned();
        (child.status, stderr)
    }

    /// The single ignored child entry point: dispatches on the scenario env var
    /// set by `run_child_scenario`, so parent/child names cannot drift.
    #[cfg(unix)]
    #[test]
    #[ignore = "spawned by run_child_scenario"]
    fn child_scenario() {
        let name = std::env::var("DEGENBOT_TEST_CHILD_SCENARIO")
            .expect("the parent sets the child scenario");
        let scenario = ChildScenario::from_name(&name).expect("a known child scenario");
        run_child_scenario_impl(scenario);
    }

    #[cfg(unix)]
    fn run_child_scenario_impl(scenario: ChildScenario) {
        match scenario {
            ChildScenario::ExitWhileCompileInFlight => exit_while_a_compile_is_in_flight(),
            ChildScenario::CleanStopReleasesThenRearmsThenExitSeals => {
                clean_stop_releases_then_rearms_then_exit_seals();
            }
            ChildScenario::ExitWithFmtSubscriber => exit_with_fmt_subscriber_returns_cleanly(),
            ChildScenario::PanickingExitHookWithFmtSubscriber => {
                panicking_exit_hook_with_fmt_subscriber_returns_cleanly();
            }
            ChildScenario::CleanStopDrainEmitsTracingEvent => {
                clean_stop_drain_emits_tracing_event();
            }
        }
    }

    /// The child: arms the process slot, dispatches one slow compile, and returns
    /// while that compile is still in the pool. Nothing in the child drains the
    /// slot itself — the only drain is the one the exit hook performs.
    #[cfg(unix)]
    fn exit_while_a_compile_is_in_flight() {
        // Registered BEFORE the slot arms: the exit chain drains in reverse
        // registration order, so the JIT's own drain runs first and this hook
        // observes the pool it left behind.
        degenbot_core::process_exit::register_exit("test-observe-drained-jit", || {
            if super::shared_runner().is_some() {
                degenbot_core::process_exit::exit_without_handlers(CHILD_EXIT_NOT_SEALED);
            }
            if !jit_workers_drained(Duration::from_millis(250)) {
                degenbot_core::process_exit::exit_without_handlers(CHILD_EXIT_WORKERS_ALIVE);
            }
        });

        let holder = super::armed::holder().expect("the slot arms: sim_jit defaults on");
        holder.backend.compile_jit(slow_lookup_request());
        let started = Instant::now();
        loop {
            let stats = holder.backend.stats();
            let settled = stats
                .compilations_succeeded
                .saturating_add(stats.compilations_failed)
                .saturating_add(stats.compilations_discarded);
            if stats.compilations_dispatched > settled {
                break;
            }
            assert!(
                started.elapsed() < CHILD_TEST_TIMEOUT,
                "the dispatched compile never left the queue: {stats:?}"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        // The slot must be the pool's only remaining owner: a live handle keeps
        // the backend, and therefore the workers, alive past the drain.
        drop(holder);
    }

    /// The exit hook drains and joins the pool while a compile is still in
    /// flight: the observing hook that runs after it finds the slot sealed and
    /// no compile worker left in the process.
    #[cfg(unix)]
    #[test]
    fn the_exit_drain_joins_a_compile_in_flight() {
        let (status, stderr) = run_child_scenario(ChildScenario::ExitWhileCompileInFlight);
        assert_eq!(
            status.code(),
            Some(0),
            "the child exited {status:?}; 71 = the slot was not sealed by the exit drain, \
             72 = the drain returned with the compile workers still alive (stderr: {stderr})"
        );
    }

    /// The child: the clean-stop chain drains the pool — its workers gone — but
    /// leaves the slot serving, so the next demand builds a fresh pool; the exit
    /// drain seals it.
    #[cfg(unix)]
    fn clean_stop_releases_then_rearms_then_exit_seals() {
        let first = super::armed::holder().expect("the slot arms: sim_jit defaults on");
        let first_epoch = first.epoch;
        drop(first);
        degenbot_core::process_exit::drain_clean_stop();
        if !jit_workers_drained(Duration::from_millis(250)) {
            degenbot_core::process_exit::exit_without_handlers(CHILD_EXIT_WORKERS_ALIVE);
        }
        let second = super::armed::holder().expect("a clean stop leaves the slot serving");
        if second.epoch == first_epoch {
            degenbot_core::process_exit::exit_without_handlers(CHILD_EXIT_REARM_SAME_POOL);
        }
        drop(second);
        super::shutdown();
        if super::shared_runner().is_some() {
            degenbot_core::process_exit::exit_without_handlers(CHILD_EXIT_NOT_SEALED);
        }
        if !jit_workers_drained(Duration::from_millis(250)) {
            degenbot_core::process_exit::exit_without_handlers(CHILD_EXIT_WORKERS_ALIVE);
        }
    }

    /// The clean-stop chain drains the armed pool at a session stop — its workers
    /// gone, and the process able to arm again; the exit drain is what ends the
    /// process's ability to serve a pool.
    #[cfg(unix)]
    #[test]
    fn the_clean_stop_releases_the_pool_and_the_next_demand_rearms_it() {
        let (status, stderr) =
            run_child_scenario(ChildScenario::CleanStopReleasesThenRearmsThenExitSeals);
        assert_eq!(
            status.code(),
            Some(0),
            "the child exited {status:?}; 73 = the clean-stop chain served the same pool again, \
             71 = a sealed slot still served a holder, 72 = the pool's workers outlived the \
             drain (stderr: {stderr})"
        );
    }

    /// Installs the Python driver's subscriber shape — a `fmt` layer over the
    /// registry with a silenced writer — and emits one event on this thread so
    /// the layer's thread-local `BUF` is initialized, and its destructor
    /// registered, on the thread that later exits.
    fn install_fmt_sink_subscriber() {
        use tracing_subscriber::layer::SubscriberExt as _;

        let subscriber = tracing_subscriber::registry()
            .with(tracing_subscriber::fmt::layer().with_writer(std::io::sink));
        tracing::subscriber::set_global_default(subscriber)
            .expect("the child installs its only subscriber");
        degenbot_core::op_info!(
            domain = sim,
            probe = true,
            "initialize the fmt layer buffer"
        );
    }

    /// The child: initializes the fmt layer's thread-local buffer on this
    /// test-worker thread, arms the JIT, and exits from the same thread so
    /// libc runs this thread's TLS destructors before `on_exit`. Nothing in
    /// the child drains the slot itself.
    #[cfg(unix)]
    #[expect(
        clippy::exit,
        reason = "the child exits from the test-worker thread so glibc runs its TLS destructors before on_exit"
    )]
    fn exit_with_fmt_subscriber_returns_cleanly() {
        install_fmt_sink_subscriber();
        let holder = super::armed::holder().expect("the slot arms: sim_jit defaults on");
        drop(holder);
        std::process::exit(0);
    }

    /// Exiting through the libc exit handler with a `fmt` subscriber installed
    /// and its thread-local buffer initialized on the exiting thread must stay
    /// clean: the exit drain is TLS-free and emits nothing on the happy path.
    #[cfg(unix)]
    #[test]
    fn a_clean_exit_with_a_fmt_subscriber_does_not_abort() {
        let (status, stderr) = run_child_scenario(ChildScenario::ExitWithFmtSubscriber);
        assert_eq!(
            status.code(),
            Some(0),
            "the child exited {status:?}; expected a clean exit with a fmt subscriber \
             installed (stderr: {stderr})"
        );
        assert!(
            !stderr.contains("thread panicked while processing panic"),
            "no double panic at exit: {stderr}"
        );
        assert!(
            !stderr.contains("thread/local.rs"),
            "no destroyed-TLS panic at exit: {stderr}"
        );
        assert!(
            stderr.trim().is_empty(),
            "a clean exit drain emits nothing on stderr: {stderr}"
        );
    }

    /// The child: under the same fmt subscriber and the installed panic hook,
    /// registers an observer hook (which reverse drain order runs last), a
    /// panicking hook, then arms the JIT (its exit hook runs first), and exits
    /// from this thread. The panic must be caught and reported without aborting
    /// and the observer must still run.
    #[cfg(unix)]
    #[expect(
        clippy::exit,
        clippy::panic,
        reason = "the child registers a deliberately panicking exit hook and exits from the test-worker thread"
    )]
    fn panicking_exit_hook_with_fmt_subscriber_returns_cleanly() {
        install_fmt_sink_subscriber();
        degenbot_core::telemetry::install_panic_hook();
        degenbot_core::process_exit::register_exit("exit-observer-marker", || {
            degenbot_core::exit_report::write_line(core::format_args!("TEST-OBSERVER-EXIT-MARKER"));
        });
        degenbot_core::process_exit::register_exit("exit-panic-marker", || {
            panic!("EXIT-PANIC-PAYLOAD-MARKER");
        });
        let holder = super::armed::holder().expect("the slot arms: sim_jit defaults on");
        drop(holder);
        std::process::exit(0);
    }

    /// A panicking exit hook under a fmt subscriber and the installed panic
    /// hook is caught, reported through the TLS-free exit reporters, and the
    /// drain continues to the observer without a SIGABRT.
    #[cfg(unix)]
    #[test]
    fn a_panicking_exit_hook_under_a_fmt_subscriber_is_caught_and_reported() {
        let (status, stderr) =
            run_child_scenario(ChildScenario::PanickingExitHookWithFmtSubscriber);
        assert_eq!(
            status.code(),
            Some(0),
            "the child exited {status:?}; a caught exit-hook panic must not abort (stderr: {stderr})"
        );
        assert!(
            !stderr.contains("thread panicked while processing panic"),
            "no double panic at exit: {stderr}"
        );
        assert!(
            !stderr.contains("thread/local.rs"),
            "no destroyed-TLS panic at exit: {stderr}"
        );
        assert!(
            stderr.contains("[degenbot exit] panic at "),
            "the panic hook's TLS-free exit line carries location and payload: {stderr}"
        );
        assert!(
            stderr.contains("EXIT-PANIC-PAYLOAD-MARKER"),
            "the panic payload marker reaches stderr: {stderr}"
        );
        assert!(
            stderr.contains("hook 'exit-panic-marker' panicked"),
            "run_guarded's TLS-free exit line names the panicking hook: {stderr}"
        );
        assert!(
            stderr.contains("TEST-OBSERVER-EXIT-MARKER"),
            "the drain continues past the caught panic to the observer: {stderr}"
        );
    }

    /// The child: arms the JIT and runs the clean-stop drain with a capturing
    /// subscriber installed, proving the clean-stop path still reports through
    /// tracing at normal runtime.
    #[cfg(unix)]
    fn clean_stop_drain_emits_tracing_event() {
        use tracing_subscriber::layer::SubscriberExt as _;

        let capture = Capture::default();
        let subscriber = tracing_subscriber::registry().with(capture.clone());
        tracing::subscriber::set_global_default(subscriber)
            .expect("the child installs its only subscriber");
        let holder = super::armed::holder().expect("the slot arms: sim_jit defaults on");
        drop(holder);
        degenbot_core::process_exit::drain_clean_stop();
        let events = capture.events().join("\n");
        assert!(
            events.contains("the JIT pool drained"),
            "clean-stop drain emits its info report: {events}"
        );
        assert!(
            events.contains("drain=clean-stop"),
            "clean-stop report names its drain phase: {events}"
        );
    }

    /// The clean-stop path keeps its structured tracing report while the exit
    /// path is tracing-free.
    #[cfg(unix)]
    #[test]
    fn the_clean_stop_drain_reports_through_tracing() {
        let (status, stderr) = run_child_scenario(ChildScenario::CleanStopDrainEmitsTracingEvent);
        assert_eq!(
            status.code(),
            Some(0),
            "the child exited {status:?}; the clean-stop drain must still report through \
             tracing (stderr: {stderr})"
        );
    }
}
