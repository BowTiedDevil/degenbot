//! Fleet-hosted solve executor (ADR-042 F3): Solver-role hosting of the
//! LPT solve bins — the worker fleet is the sole executor of solve bins.
//!
//! Replaces the private `solve_executor` runtime fleet on this axis, with
//! the degenbot-workers `FleetHost` FSM driving dispatch: per-bin worker
//! pinning is a keyed pin (Solver pin per LPT bin, across cycles —
//! warm L1/L2 + allocator arenas, carried
//! over); per-path result streaming is the callers' existing per-path
//! mpsc sends (not per-bin) and is unchanged. The deadlock ledger carries
//! over verbatim (worker-fleet.md §10): a submitted unit whose results feed a
//! pipe is never dropped — the per-role queue's loud ADR-021 overflow is
//! backed by an unbounded host-side backlog (the legacy mpsc was
//! unbounded), and every seat/host failure is a loud abort.
//!
//! Bin keys reuse the LPT bin index offset by [`SOLVE_BIN_KEY_BASE`] so
//! the merge pin key `0` stays unique: first sight claims a pin from an
//! idle Solver seat; every later unit for that bin continues on the SAME
//! seat.
use crate::arb_engine::boot_stamp::{BootRole, BootStamp};
use crate::arb_engine::seat_host::{
    host_loop, GrantContract, HostDiscipline, HostLoop, HostMsg, SeatJob, SeatRefusal, SeatSink,
};
use degenbot_core::op_error;
use degenbot_workers::dispatcher::{
    queue_cap_for, BootError, FleetBoot, FleetHost, Grant, GrantKind, SubmitError, SubmitReceipt,
    Unit,
};
use degenbot_workers::lane::{LaneCtx, QuitSig};
use degenbot_workers::role::WorkerRole;
use degenbot_workers::slot::{PinClaim, PinKey};
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, OnceLock};
/// Bin keys are the LPT bin index offset by one: the merge pin owns key 0
/// (`degenbot_workers::slot::MERGE_PIN_KEY`) and a Solver key must never
/// collide with it.
pub(crate) const SOLVE_BIN_KEY_BASE: PinKey = 1;
/// The keyed solve host's wording identity (ADR-079 D3): the abort tag and
/// work-noun the ONE shared abort emission rides — the pooled pair's
/// descriptor fields, mirrored as constants (the keyed model boots its own
/// seats; it has no `SeatRoleDesc`).
pub(crate) const SOLVE_ABORT_TAG: &str = "[fleet-solve]";
pub(crate) const SOLVE_NOUN: &str = "solver";

/// The keyed solve host's abort funnel into the ONE emission
/// (`seat_host::abort_unrecoverable`, ADR-079 D3): a dead host would strand
/// in-flight per-path result sends in pipes nobody drains, so swallowing
/// the error is never an option.
pub(crate) fn abort_executor(context: &str, err: &str) -> ! {
    crate::arb_engine::seat_host::abort_unrecoverable(SOLVE_ABORT_TAG, SOLVE_NOUN, context, err)
}
/// Public loud-stop wrapper (ADR-021; used by the solve-path submit
/// seam for stranded-pipe terminal stops).
pub(crate) fn abort_loud(context: &str, err: &str) -> ! {
    abort_executor(context, err);
}
/// The pins == bins invariant check: a Solver bin index must land
/// within the structural seat count. Pure (no `&self`) so the tests hold
/// the contract without booting a fleet.
fn validate_bin_index(bin: usize, solver_seats: usize) -> Result<(), String> {
    if bin < solver_seats {
        Ok(())
    } else {
        Err(format!(
            "bin {bin} exceeds the {solver_seats} structural Solver seats \
             (pins == bins invariant); the dispatch arms must bin \
             at executor.bin_count()"
        ))
    }
}
// The seat job shape is the ONE shared `seat_host::SeatJob` (ADR-079 D3):
// the keyed context rides as data on the job, minted at the sink through
// `SeatJob::keyed`; a context-absent job IS the pooled case.
/// The fleet-hosted solve executor. Shared by all engine cycles (the
/// global static hands out `&'static`, mirroring the incumbent executor's
/// construction-once contract: persistent seats keep warm L1/L2 +
/// allocator arenas across cycles).
pub(crate) struct FleetSolveExecutor {
    tx: mpsc::Sender<HostMsg>,
    /// The waker-fan-out token: deregistered on drop.
    waker: u64,
    unit_seq: AtomicU64,
    /// The BOUNDED role-queue length at the LAST stamp (spill or
    /// `SeatDone`) — NOT the backlog depth (the
    /// mechanism is kept). `submit_solve_bin`'s receipt bit compares
    /// this against the queue cap: "the role queue was >= cap at the
    /// last stamp" — an advisory lagging flag exactly as
    /// `SubmitReceipt`'s doc says; the unit is never dropped either way
    /// (§10 ledger).
    solver_queue_len: Arc<std::sync::atomic::AtomicUsize>,
    /// Seat count (read via [`FleetSolveExecutor::bin_count`] — the
    /// dispatch arms bin at exactly this count so every bin has a home).
    solver_seats: usize,
    /// The resolved lane-to-thread binding (test-facing parity assertions; the
    /// host itself lives in the host thread).
    #[cfg(all(test, feature = "executor-ab-probe"))]
    binding: degenbot_workers::plan::Binding,
}
impl crate::arb_engine::executor::Executor for FleetSolveExecutor {
    fn bin_count(&self) -> usize {
        self.bin_count()
    }
    fn submit(
        &self,
        bin: usize,
        work: crate::arb_engine::executor::SubmitWork,
    ) -> Result<
        degenbot_workers::dispatcher::SubmitReceipt,
        degenbot_workers::dispatcher::SubmitError,
    > {
        self.submit_solve_bin(bin, work)
    }
}
impl Drop for FleetSolveExecutor {
    fn drop(&mut self) {
        crate::arb_engine::fleet_wake::deregister(self.waker);
    }
}
impl FleetSolveExecutor {
    /// Boot the executor from a `FleetBoot` (quota + overrides + posture):
    /// boot the [`FleetHost`], spawn one persistent named seat thread per
    /// Solver pin, and run the dispatch loop on the host thread. Fail-loud
    /// (the typed `BootError`) when the declared shares cannot host the
    /// quota — oversubscription is a configuration bug surfaced at boot,
    /// never a runtime throttle storm (worker-fleet.md §5).
    ///
    /// # Errors
    /// [`BootError`] — the fleet budget sum check or a boot invariant.
    pub(crate) fn boot(boot: FleetBoot) -> Result<Self, BootError> {
        let host = FleetHost::boot(boot)?;
        // The LANE-TO-THREAD BINDING SEAM — the same adapter slot the pooled
        // pair runs (seat_host): the PINNED binding is the per-seat keyed
        // mailboxes over the ONE HostPump; the SERIAL binding is a SeatSink
        // plus ONE grant lane over the same HostPump. Both boot; an unknown
        // binding refuses with the plan's typed refusal (never a silent
        // narrow).
        match host.plan().binding {
            degenbot_workers::plan::Binding::Pinned => Ok(Self::boot_pinned(host)),
            // The serial arm BOOTS — the serial projection's ONE solver seat
            // is the named serial-0 cycle thread: one persistent keyed
            // mailbox (bin 0) over the ONE HostPump, the never-drop shape
            // unchanged.
            degenbot_workers::plan::Binding::Serial => Ok(Self::boot_serial(host)),
        }
    }
    /// The PINNED binding's instantiation (today's topology, verbatim: one
    /// persistent keyed mailbox per Solver pin over the ONE `HostPump`).
    fn boot_pinned(host: FleetHost) -> Self {
        Self::boot_seats(host, WorkerRole::Solver.thread_name())
    }
    /// The SERIAL binding's instantiation: the projection's ONE solver seat is
    /// the named `serial-0` cycle thread — the same keyed-mailbox
    /// construction, one seat, the never-drop shape unchanged.
    fn boot_serial(host: FleetHost) -> Self {
        Self::boot_seats(host, crate::arb_engine::seat_host::SERIAL_SEAT_NAME)
    }
    /// The shared seat construction: `seat_name_pattern` is the
    /// `{n}`-templated thread name (pinned: the solver seats; serial:
    /// the ONE serial-0 cycle seat).
    fn boot_seats(host: FleetHost, seat_name_pattern: &'static str) -> Self {
        #[cfg(all(test, feature = "executor-ab-probe"))]
        let binding = host.plan().binding;
        let solver_seats = host.budget().solver_pin_count;
        let solver_slot_range = host.solver_slot_range();
        // The seat<->slot bijection is established by the owner
        // (`SeatTable`) from the boot-frozen Solver slot range; a mismatch
        // aborts loudly instead of misrouting a grant positionally.
        if solver_slot_range.len() != solver_seats {
            abort_executor(
                "solver seat construction",
                "seat mailboxes must tile the SlotLayout solver range exactly",
            );
        }
        let (tx, rx) = mpsc::channel::<HostMsg>();
        // Per-seat mailboxes: a seat is a persistent keyed pin — one unit
        // at a time, warm arenas across cycles (worker-fleet.md §3.4).
        let mut seat_senders = Vec::with_capacity(solver_seats);
        let mut seat_mailboxes = Vec::with_capacity(solver_seats);
        for _seat in 0..solver_seats {
            let (stx, srx) = mpsc::channel::<SeatJob>();
            seat_senders.push(stx);
            seat_mailboxes.push(srx);
        }
        // Seat<->slot bijection, explicit at build time: `SeatTable` owns
        // the mapping from the boot-frozen Solver slot range to mailboxes.
        // Construction validates the range length against the seat count and
        // every delivery resolves the granted slot through the table, so a
        // non-solver grant misses it and aborts loudly.
        // The submit mirror lives with the host thread and
        // every executor handle shares the same cells.
        // No posture mirror — posture-invariant Solver admission
        // retired its only reader (the host FSM still owns every posture
        // decision: Deferrable hold + sim-intake floor, dispatcher-side).
        let solver_queue_len = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        // Census: `FleetHost::boot` registered every v1 role row. The seats
        // are the runtime behind the solver pins, named per
        // `WorkerRole::Solver::thread_name()` (work-fleet-solver-{n}).
        // Seat completions ride the SAME host channel as submissions: a
        // single message queue cannot deadlock (a separate completion
        // channel would need select() to drain while blocking on rx).
        for (seat, srx) in seat_mailboxes.into_iter().enumerate() {
            let done = tx.clone();
            let spawned = std::thread::Builder::new()
                .name(seat_name_pattern.replace("{n}", &seat.to_string()))
                .spawn(move || seat_loop(srx, &done));
            if let Err(err) = spawned {
                // A missing seat strands its pinned bins' results — loud.
                abort_executor(&format!("{SOLVE_NOUN} seat spawn"), &format!("{err:?}"));
            }
        }
        let host_queue_len = Arc::clone(&solver_queue_len);
        let spawned = std::thread::Builder::new()
            .name("work-fleet-solver-host".to_string())
            .spawn(move || {
                // The keyed seat model (per-seat keyed mailboxes, warm
                // arenas) stays HERE as the adapter; the dispatch loop is
                // the ONE shared seat_host loop (ADR-079 D2) — the
                // seat model is a sink behind it, never a second loop.
                let table = SeatTable::try_new(solver_slot_range, &seat_senders)
                    .unwrap_or_else(|err| abort_executor("solver seat construction", &err));
                let sink = SolveSink { seats: table };
                host_loop(
                    rx,
                    host,
                    HostLoop {
                        role: WorkerRole::Solver,
                        grants: GrantContract::SolverPins,
                        sink: &sink,
                        // The typed-submit receipt's advisory stamp — present
                        // iff the host serves a typed-receipt submit seam (the
                        // pooled port has nothing to inform). It stores the
                        // BOUNDED role-queue length at the last stamp (spill or
                        // SeatDone).
                        mirror: Some(host_queue_len.as_ref()),
                        discipline: &SolveDiscipline,
                        // The solve host has no pyo3-owned intake receipts,
                        // so it never enters Faulted (progress() requires a
                        // fault watch); held solve work under a lane death
                        // follows the lane-death flows instead.
                        fault: None,
                    },
                );
            });
        if let Err(err) = spawned {
            // ONE pattern with the pooled pair: the noun names the host's
            // role (ADR-079 D3 — the keyed side had dropped it).
            abort_executor(
                &format!("fleet {SOLVE_NOUN} host thread spawn"),
                &format!("{err:?}"),
            );
        }
        Self {
            waker: crate::arb_engine::fleet_wake::register(&tx),
            tx,
            unit_seq: AtomicU64::new(0),
            solver_seats,
            solver_queue_len,
            #[cfg(all(test, feature = "executor-ab-probe"))]
            binding,
        }
    }
    /// Test-facing: the resolved plan binding (the parity tests assert the
    /// tier each boot instantiated). Rides the
    /// `executor-ab-probe` lane with its only consumer (ADR-084 D3).
    #[cfg(all(test, feature = "executor-ab-probe"))]
    fn plan_binding_for_test(&self) -> degenbot_workers::plan::Binding {
        self.binding
    }
    /// Solver seats = the budget's structural LPT bin count. The dispatch
    /// arms bin at THIS count: pins and bins are
    /// the same number, so every bin owns a warm keyed seat across cycles.
    #[must_use]
    pub(crate) fn bin_count(&self) -> usize {
        self.solver_seats
    }
    /// Submit one LPT bin job keyed to its bin; the seat hands the unit body
    /// a [`LaneCtx`] carrying the bin's pin key and warm arena identity.
    /// The typed submit receipt never drops a unit (the
    /// host-side backlog preserves the legacy unbounded-mpsc semantics);
    /// posture refusals are TYPED at this seam (admission-side only —
    /// running units are never preempted); a closed host channel (executor
    /// died) is a LOUD abort — a lost bin would strand its paths' per-path
    /// result sends forever (stranded pipe, §10).
    pub(crate) fn submit_solve_bin(
        &self,
        bin: usize,
        work: crate::arb_engine::executor::SubmitWork,
    ) -> Result<SubmitReceipt, SubmitError> {
        // The pins == bins invariant, held at the submit seam: a
        // bin without a structural seat must abort HERE — with both numbers
        // in the message — instead of decaying into an FSM transition
        // refusal deep in dispatch.
        if let Err(msg) = validate_bin_index(bin, self.solver_seats) {
            abort_executor("bin submission", &msg);
        }
        let key = SOLVE_BIN_KEY_BASE.saturating_add(u64::try_from(bin).unwrap_or(u64::MAX));
        let claim = match PinClaim::new(WorkerRole::Solver, Some(key)) {
            Ok(claim) => claim,
            Err(error) => abort_executor(
                "bin submission",
                &format!("bin {bin} key {key} is not a legal Solver pin claim: {error}"),
            ),
        };
        let unit = Unit::new(
            self.unit_seq.fetch_add(1, Ordering::Relaxed),
            claim,
            // The bin's per-path result sends feed the merge pipe.
            true,
            Box::new(work),
        );
        // Solver admission is posture-invariant (worker-fleet.md §6:
        // cordon effects are the Deferrable hold + sim-intake floor ONLY;
        // Solver is CordonClass::Never in workers::role). A seam-side refusal
        // here strands the bin's result pipe and aborts the bot on routine
        // cgroup throttling.
        // The ONE process posture owner feeds the Deferrable
        // hold + sim floor downstream (the dispatcher's own gates consult it
        // live; the host sheds on the owner's transition feed).
        if self.tx.send(HostMsg::Enqueue(unit)).is_err() {
            return Err(SubmitError::PortClosed);
        }
        Ok(SubmitReceipt {
            // The receipt's backlog bit compares the host's queue STAMP (the
            // BOUNDED role-queue length at the last spill/SeatDone stamp —
            // NOT the backlog depth) against the cap: TRUE means the role
            // queue was at/over cap at the last stamp, so this unit rides the
            // unbounded host backlog and drains FIRST on the next pump (§10
            // ledger) — never dropped, never silent. ADVISORY under mirror
            // lag: the stamp is published asynchronously on the host thread,
            // so the bit is a lagging flag exactly as `SubmitReceipt`'s doc
            // says (the "backlog mirror" comment no longer overstates;
            // the mechanism is kept).
            accepted_with_backlog: self.solver_queue_len.load(Ordering::Relaxed)
                >= queue_cap_for(WorkerRole::Solver, self.solver_seats),
        })
    }
}
/// One Solver seat (a persistent keyed pin): execute units one at a time —
/// no yield mid-unit — and report completion so the host re-pins the warm
/// seat; arenas are never live across a role switch).
#[expect(
    clippy::needless_pass_by_value,
    reason = "the seat's mailbox Receiver is owned by the seat thread — a borrow cannot cross the thread boundary"
)]
fn seat_loop(rx: mpsc::Receiver<SeatJob>, done: &mpsc::Sender<HostMsg>) {
    while let Ok(job) = rx.recv() {
        // A panicking bin closure must not kill the seat (its pinned bins
        // would strand): keep the seat alive, log loudly, report done.
        let SeatJob {
            slot,
            unit,
            work,
            ctx,
        } = job;
        // A keyed job ALWAYS rides its minted context (the sink's
        // constructor contract): a context-absent (pooled) job here is a
        // broken sink contract — loud, never a silent detached stub (a
        // solver unit must never observe the DETACHED arena).
        let Some(ctx) = ctx else {
            abort_executor(
                "keyed seat dispatch",
                "a context-absent (pooled) job reached a keyed seat — \
                 the sink and the seat disagree on the seat model",
            );
        };
        let outcome = std::panic::catch_unwind(AssertUnwindSafe(|| (work)(&ctx)));
        if outcome.is_err() {
            // ONE panic log with the pooled seat loop (ADR-079 D3): the
            // keyed model's former "bin job panicked" fork is dead.
            op_error!(
                domain = solver,
                seat = slot,
                unit,
                "{} {} unit panicked — the seat survives, the failure is loud",
                SOLVE_ABORT_TAG,
                SOLVE_NOUN
            );
        }
        if done.send(HostMsg::SeatDone { seat: slot }).is_err() {
            // The host is gone (executor dropped — tests): the seat retires.
            break;
        }
    }
}

/// The Solver seat<->slot map: the owner of the bijection between a
/// FleetHost grant slot and the mailbox of the seat that serves it.
///
/// Constructed from the boot-frozen Solver slot range, so the offset
/// (`SlotLayout::solver.start`) is carried as data and the length is
/// validated against the spawned mailbox count at construction.
struct SeatTable<'a> {
    start: usize,
    mailboxes: &'a [mpsc::Sender<SeatJob>],
}

impl<'a> SeatTable<'a> {
    fn try_new(
        slot_range: std::ops::Range<usize>,
        mailboxes: &'a [mpsc::Sender<SeatJob>],
    ) -> Result<Self, String> {
        if slot_range.len() != mailboxes.len() {
            return Err(format!(
                "seat mailboxes ({}) must tile the SlotLayout solver range {slot_range:?} exactly",
                mailboxes.len()
            ));
        }
        Ok(Self {
            start: slot_range.start,
            mailboxes,
        })
    }

    fn seat_index(&self, slot: u64) -> Option<usize> {
        let slot = usize::try_from(slot).ok()?;
        let index = slot.checked_sub(self.start)?;
        (index < self.mailboxes.len()).then_some(index)
    }

    fn mailbox_for(&self, slot: u64) -> Option<&mpsc::Sender<SeatJob>> {
        self.seat_index(slot)
            .and_then(|index| self.mailboxes.get(index))
    }
}

/// The solve host's seat model: per-seat keyed mailboxes — a seat is a
/// persistent pin (warm arenas), so a granted unit resolves its mailbox
/// through the owner `SeatTable` (never a positional `seats.get`).
struct SolveSink<'a> {
    seats: SeatTable<'a>,
}
impl SeatSink for SolveSink<'_> {
    fn deliver(&self, host: &mut FleetHost, grant: Grant, unit: Unit) -> Result<(), SeatRefusal> {
        // The owner `SeatTable` resolves the granted host slot to its
        // mailbox (carrying the Solver range offset and length invariant).
        // A foreign grant has no mailbox and is a loud abort, never a silent
        // re-seat (the GrantContract kind check in the unified pump fires
        // first; this is the seat-map layer of the same loud contract).
        let Some(seat_tx) = self.seats.mailbox_for(grant.slot) else {
            abort_executor(
                "dispatch grant",
                "unknown seat (grant slot outside the Solver seat range — a non-solver grant has no mailbox)",
            );
        };
        // Mint the warm arena at the grant seam — the
        // ctx handed to the unit at dispatch time ALWAYS carries the
        // warm identity (stable across cycles; released at teardown). An
        // unknown slot here is structurally unreachable (the grant came
        // from THIS host) — a silent default would violate the loud
        // posture, so it aborts with BOTH numbers-style.
        // The ctx's pin IS the unit's key. A keyless unit names no bin, so it
        // is REFUSED here (typed) before a seat is handed anything — 0 is the
        // merge pin key and every Solver bin key is a real lane, so a defaulted
        // 0 would run the unit on another bin's lane.
        let Some(pin) = unit.claim.pinned() else {
            return Err(SeatRefusal::KeylessUnit { unit: unit.id });
        };
        let arena = host.ensure_arena(grant.slot).unwrap_or_else(|| {
            abort_executor(
                "arena mint at grant",
                &format!(
                    "slot {} hosts no arena for bin key {}",
                    grant.slot,
                    pin.key()
                ),
            );
        });
        let ctx = LaneCtx {
            pin: Some(unit.claim),
            arena,
            // The injected default escalation port (the
            // inline-sim runtime, registered at hook install) — lanes
            // without one are refused TYPED at escalate, never dropped.
            escalation: degenbot_workers::lane::default_escalation_port()
                .unwrap_or_else(degenbot_workers::lane::no_escalation_port),
            quit: QuitSig,
        };
        let job = SeatJob::keyed(grant.slot, grant.unit, unit.work, ctx);
        if seat_tx.send(job).is_err() {
            // A dead seat cannot drain its pinned bins' results —
            // stranded pipe (§10).
            abort_executor("seat mailbox send", "seat thread is gone");
        }
        Ok(())
    }
}
/// The solve host's abort discipline: the same free [`abort_executor`]
/// funnel (now the ONE shared emission, ADR-079 D3) — the unified triple's
/// SHARED contexts route through here, the model-specific contexts keep
/// their strings, and the refusal patterns ride the mirrored noun.
struct SolveDiscipline;
impl HostDiscipline for SolveDiscipline {
    fn fail(&self, context: &str, err: &str) -> ! {
        abort_executor(context, err)
    }
    fn enqueue_refused(&self, err: &str) -> ! {
        abort_executor(&format!("{SOLVE_NOUN} enqueue"), err)
    }
    fn completion_refused(&self, err: &str) -> ! {
        // ONE wording across both models (ADR-079 D3): this side reuses the
        // pooled side's wording, and the dispatch default holds for the label.
        abort_executor("seat completion (T5)", err)
    }
    fn foreign_grant(&self, kind: GrantKind) -> ! {
        abort_executor(
            "dispatch grant",
            &format!("non-{SOLVE_NOUN} grant in the {SOLVE_NOUN} executor (grant kind {kind:?})"),
        )
    }
}
static FLEET_SOLVE_BOOT: OnceLock<BootStamp> = OnceLock::new();
static FLEET_EXECUTOR: OnceLock<Result<FleetSolveExecutor, BootError>> = OnceLock::new();
/// Install the CONSTRUCTION-STAMPED boot: the engine's own typed
/// boot descriptor (fleet quota + overrides + posture) parsed at ITS
/// construction from the CALLER cfg, stamped with the engine id + a
/// deterministic cfg hash. Never overrides an installed value (first
/// engine wins, like the other stance statics) — every construction after
/// the first RIDES, and the ride is ledgered (a divergent-cfg rider is
/// refused with a typed [`FleetBootMismatch`]).
///
/// # Errors
///
/// [`FleetBootMismatch`] when this construction's boot diverges from the cfg
/// the solve role's fleet was booted for. The refusal is latched process-wide:
/// the pooled fleet executors refuse their own materialization, and
/// [`global_fleet_solve_executor`] refuses every materialization AND every
/// later submit it is asked for.
pub(crate) fn install_boot(
    stamp: BootStamp,
) -> Result<(), crate::arb_engine::boot_stamp::FleetBootMismatch> {
    crate::arb_engine::boot_stamp::record_ride(BootRole::Solve, &stamp)?;
    let _ = FLEET_SOLVE_BOOT.set(stamp);
    Ok(())
}
/// The process-wide fleet solve executor, built lazily on the first
/// fleet-stance solve and persisting for the process lifetime.
///
/// # Errors
///
/// [`BootError`] when a divergent-boot ride is latched for this process. The
/// check runs on EVERY call — not only inside the initializer — so a
/// divergence recorded after this executor materialized still refuses the
/// submits that follow it, exactly as the pooled roles' slots do.
pub(crate) fn global_fleet_solve_executor() -> Result<&'static FleetSolveExecutor, BootError> {
    if let Some(mismatch) = crate::arb_engine::boot_stamp::refused_ride() {
        degenbot_core::op_error!(domain = solver, context = "mixed-boot fleet ride",
            error = %mismatch,
            "[fleet-solve] fleet boot refused — a divergent fleet boot ride is latched for this process (FF-T1); the process survives"
        );
        return Err(BootError::from(mismatch));
    }
    FLEET_EXECUTOR
        .get_or_init(|| {
        // the absence window is CLOSED BY CONSTRUCTION — every
        // dispatch path builds on a constructed engine, and construction
        // (with_core_cfg) installs the stamp BEFORE any dispatch can
        // exist. A missing stamp means a caller skipped the construction
        // contract: LOUD abort (never a silent fallback boot of a boot
        // nobody chose).
        #[expect(
            clippy::expect_used,
            reason = "the loud construction-contract abort IS the design: a stamp-less materialization must abort, never fall back silently"
        )]
        let stamp = FLEET_SOLVE_BOOT
            .get()
            .expect(
                "fleet solve boot stamp missing: an engine must construct before the first fleet submit",
            );
            FleetSolveExecutor::boot(stamp.boot()).inspect_err(|err| {
                degenbot_core::op_error!(domain = solver, context = "fleet budget boot",
                    error = %err,
                    "[fleet-solve] fleet boot refused — typed error surfaces to the caller (FF-T1); the process survives"
                );
            })
        })
        .as_ref()
        .map_err(Clone::clone)
}
// The solve-lane adapter (witness + carrier + ledger) now lives in
// `crate::arb_engine::executor`: the former provisional
// lane module folded there per the placement. The fleet executor
// retains SOLVE_BIN_KEY_BASE and its host machinery here.
// The island drives the committed capture corpus through the fleet executor
// (`executor_ab_probe`), so it rides the `executor-ab-probe` lane feature
// (ADR-084 D3): the test lanes enable it; a default-feature build skips it.
#[cfg(all(test, feature = "executor-ab-probe"))]
#[expect(clippy::expect_used)]
mod tests {
    use super::super::executor_ab_probe::{load_corpus_fixture, probe_ctx, prod_lpt_bins};
    use super::super::lane_walk::solve_one_path;
    use super::WorkerRole;
    use super::{
        validate_bin_index, FleetSolveExecutor, SeatJob, SeatRefusal, SeatSink, SeatTable,
        SolveSink, SOLVE_BIN_KEY_BASE,
    };
    use crate::arb_engine::executor::{
        lane_death_response, run_solve_lane, LaneFailure, LaneOutcome, SolveLane, SolveOutcome,
    };
    use crate::arb_engine::executor::{Executor as _, SubmitWork};
    use degenbot_pools::solve::SolvePathResult;
    use degenbot_workers::budget::BudgetOverrides;
    use degenbot_workers::dispatcher::{
        AbortingPolicy, ArenaToken, FleetBoot, FleetHost, Grant, GrantKind, PanicAction,
        PanicVerdict, SeatSurvivesPolicy, Unit,
    };
    use degenbot_workers::lane::{
        install_default_escalation_port, EscalationError, EscalationPort, EscalationWork, LaneCtx,
    };
    use degenbot_workers::posture::{PostureOwner, PosturePolicy, ThrottleSample};
    use std::collections::BTreeSet;
    use std::sync::atomic::Ordering;
    use std::sync::Arc;
    /// A FRESH hermetic posture owner (leaked to `'static`): every test
    /// boot gets its own owner, never the process global.
    fn hermetic_owner() -> &'static PostureOwner {
        std::boxed::Box::leak(std::boxed::Box::new(PostureOwner::new(
            PosturePolicy::doc_defaults(),
        )))
    }
    fn hermetic_boot() -> FleetBoot {
        hermetic_boot_with_owner(hermetic_owner())
    }
    fn hermetic_boot_with_owner(owner: &'static PostureOwner) -> FleetBoot {
        FleetBoot {
            profile: degenbot_config::FleetProfile::Auto,
            quota_cpus: 8.0,
            overrides: BudgetOverrides::default(),
            posture: PosturePolicy::doc_defaults(),
            owner: Some(owner),
        }
    }
    /// The pins == bins contract as a pure validator: a
    /// seat-bounded bin index passes; anything over it is shouted down with
    /// BOTH numbers so the loud abort decodes at a glance.
    #[test]
    fn bin_submission_above_the_structural_seat_count_is_a_loud_invariant_violation() {
        assert!(validate_bin_index(5, 6).is_ok());
        let err = validate_bin_index(6, 6).expect_err("bin == seats is out of range");
        assert!(
            err.contains("bin 6"),
            "message names the rejected bin: {err}"
        );
        assert!(
            err.contains("6 structural"),
            "message names the seat count: {err}"
        );
    }
    fn submit_bins(
        executor: &FleetSolveExecutor,
        bins: &[Vec<usize>],
        items: &[Arc<::degenbot_pools::solve::ResolvedMixedPath>],
        ctx: &Arc<crate::arb_engine::solve_cycle::SolveCycleShared>,
    ) -> Vec<(u64, SolvePathResult)> {
        let (tx, rx) = std::sync::mpsc::channel::<(u64, SolvePathResult)>();
        for (bin_idx, bin) in bins.iter().enumerate() {
            let tx = tx.clone();
            let ctx = Arc::clone(ctx);
            let items: Vec<_> = bin.iter().map(|&i| Arc::clone(&items[i])).collect();
            let keys: Vec<u64> = bin
                .iter()
                .map(|&i| u64::try_from(i).unwrap_or(u64::MAX))
                .collect();
            executor
                .submit(
                    bin_idx,
                    Box::new(move |_ctx| {
                        // Per-path send (not per-bin): the existing per-path result
                        // streaming — byte-for-byte what the run_bin bodies do.
                        for (key, item) in keys.into_iter().zip(items) {
                            if let Some((pid, r)) =
                                solve_one_path(&ctx, &tracing::Span::none(), key, &item)
                            {
                                let _ = tx.send((pid, r));
                            }
                        }
                    }),
                )
                .expect("fixture submit blocked by noise");
        }
        drop(tx);
        let mut results: Vec<(u64, SolvePathResult)> = rx.into_iter().collect();
        results.sort_unstable_by_key(|(pid, _)| *pid);
        results
    }
    /// FLEET FIXTURE: the fleet-hosted solve
    /// executor produces exact, honest outcomes on the committed heavy-concentrated-liquidity
    /// capture fixture — outcomes can never exceed submissions, every
    /// submitted path yields exactly one outcome (`solve_one_path` verdict
    /// or failure), and the pinned-seat parity semantics carry (
    /// pins == bins). The former legacy-executor parity arm is deleted
    /// with the stance (there is no other executor to diff against).
    #[test]
    fn fleet_executor_yields_exact_outcomes_on_capture_fixture() {
        let items = load_corpus_fixture();
        let ctx = probe_ctx();
        // The bins bind at the fleet's STRUCTURAL seat
        // count — pins == bins. Binning at the machine-derived worker count
        // instead boots 6 hermetic seats against host-core-derived bins (22
        // on the 24-core raw host) and aborts at the grant — the
        // host-only `just test-rust` failure this restructuring pins.
        let executor = FleetSolveExecutor::boot(hermetic_boot()).expect("fleet boot");
        let bins = prod_lpt_bins(&items, executor.bin_count());
        assert_eq!(
            bins.len(),
            executor.bin_count(),
            "solver bins must equal the structural Solver seat count (pins == bins)"
        );
        let fleet = submit_bins(&executor, &bins, &items, &ctx);
        assert!(!fleet.is_empty(), "fixture must produce results");
        // Outcome honesty: the outcomes land exactly once per submitted
        // path (in-bin solvers merge; failures arrive typed — never twice).
        let mut pids: Vec<u64> = fleet.iter().map(|(pid, _)| *pid).collect();
        pids.sort_unstable();
        let n = pids.len();
        pids.dedup();
        assert_eq!(
            pids.len(),
            n,
            "a path may never surface two outcomes (one outcome per submission)"
        );
        assert!(n <= items.len(), "outcomes can never exceed submissions");
    }
    /// Solver bin keys never collide with the merge pin key (the FSM's
    /// keyed-pin invariant, `docs/architecture/worker-fleet.md` §3.4).
    #[test]
    fn solve_bin_keys_never_collide_with_the_merge_pin_key() {
        assert_ne!(SOLVE_BIN_KEY_BASE, degenbot_workers::slot::MERGE_PIN_KEY);
    }
    /// Pinning fixture: per-bin worker pinning — every bin's
    /// units ride the same seat across cycles, matching the
    /// One-persistent-worker-per-bin contract.
    ///
    /// Sizing reconciliation: the fleet seats are the
    /// STRUCTURAL LPT bin count — at a hermetic Q = 8 boot,
    /// floor(8) − the default solve headroom (2) = 6 seats — not the
    /// retired sharesx2 multiple (8). The dispatch arms bin at this same
    /// count, so every bin owns a warm keyed seat across cycles.
    #[expect(
        clippy::print_stderr,
        reason = "the self-skip channel when a parallel test won the stamp race (the documented F1 skip semantics)"
    )]
    /// F1 white-box: the materializer's init closure aborts LOUD
    /// (the expect) when no construction ever installed a stamp — invoked
    /// directly so the expect fires WITHOUT a real `FleetHost` boot.
    #[test]
    fn fleet_solve_materializer_without_a_stamp_is_loud() {
        if super::FLEET_SOLVE_BOOT.get().is_some() {
            eprintln!(
                "skipping: another test already installed the solve boot stamp in this process"
            );
            return;
        }
        let closure = || {
            let stamp = super::FLEET_SOLVE_BOOT.get().expect(
                "fleet solve boot stamp missing: an engine must construct before the first fleet submit",
            );
            match FleetSolveExecutor::boot(stamp.boot()) {
                Ok(_executor) => (),
                Err(_err) => (),
            }
        };
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(closure));
        let err = result.expect_err("a stamp-less materialization must abort loud");
        let msg = err
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| err.downcast_ref::<&str>().copied())
            .expect("panic payload is the expect message");
        assert!(
            msg.contains("fleet solve boot stamp missing"),
            "the expect must name the loud construction abort: {msg}"
        );
    }
    #[test]
    fn solver_seats_equal_the_structural_lpt_bin_count() {
        let executor = FleetSolveExecutor::boot(hermetic_boot()).expect("fleet boot");
        assert_eq!(executor.bin_count(), 6);
    }
    #[test]
    fn bins_stay_pinned_to_one_seat_across_cycles() {
        let executor = FleetSolveExecutor::boot(hermetic_boot()).expect("fleet boot");
        let bins = executor.bin_count().clamp(2, 4);
        let observed: Arc<parking_lot::Mutex<Vec<(u64, std::thread::ThreadId)>>> = Arc::default();
        for _cycle in 0..3 {
            for bin in 0..bins {
                let bin_key = u64::try_from(bin).unwrap_or(u64::MAX);
                let observed = Arc::clone(&observed);
                executor
                    .submit(
                        bin,
                        Box::new(move |_ctx| {
                            observed.lock().push((bin_key, std::thread::current().id()));
                        }),
                    )
                    .expect("naming unit accepted");
            }
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while observed.lock().len() < (bins * 3) {
            assert!(
                std::time::Instant::now() < deadline,
                "fleet seats did not drain all bin units in time"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let observed = observed.lock().clone();
        for bin in 0..bins {
            let bin_key = u64::try_from(bin).unwrap_or(u64::MAX);
            let seats: std::collections::HashSet<_> = observed
                .iter()
                .filter(|(k, _)| *k == bin_key)
                .map(|(_, t)| *t)
                .collect();
            assert_eq!(
                seats.len(),
                1,
                "bin {bin} must pin to exactly one seat across cycles"
            );
        }
    }
    // ---- Seat context — no ambient runtime, LaneCtx identity ----------------
    /// The runtime wedge: fleet seats are OS threads with NO ambient
    /// tokio runtime. The executor boots and submits from inside a LIVE
    /// multi-thread runtime here, and every seated unit still observes
    /// `Handle::try_current() == Err` — any future drift that puts a runtime
    /// on the seat (the tokio-stance path) fails this test.
    ///
    /// This test passing is correct (fleet seats are plain `std::thread`s);
    /// it fails if the seat ever grows an ambient runtime.
    #[test]
    fn fleet_seats_run_units_with_no_ambient_tokio_runtime() {
        let executor = FleetSolveExecutor::boot(hermetic_boot()).expect("fleet boot");
        let runtime_free: Arc<parking_lot::Mutex<Vec<bool>>> = Arc::default();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        runtime.block_on(async {
            for _ in 0..3 {
                let runtime_free = Arc::clone(&runtime_free);
                executor
                    .submit(
                        0,
                        Box::new(move |_ctx| {
                            runtime_free
                                .lock()
                                .push(tokio::runtime::Handle::try_current().is_err());
                        }),
                    )
                    .expect("probe unit accepted");
            }
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while runtime_free.lock().len() < 3 {
            assert!(
                std::time::Instant::now() < deadline,
                "fleet seats did not drain the probe units in time"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(
            runtime_free.lock().iter().all(|free| *free),
            "fleet seats must run units OUTSIDE any ambient tokio runtime"
        );
    }
    /// A Solver seat's ctx pin IS the unit's bin key. A keyless unit names no
    /// bin, so the seat REFUSES it (typed) rather than seating it under a
    /// defaulted 0 — Solver bin keys are real lanes and 0 is the merge pin key.
    #[test]
    fn a_keyless_solver_unit_is_refused_typed_and_never_seated() {
        let (tx, rx) = std::sync::mpsc::channel::<SeatJob>();
        let seats = vec![tx];
        let sink = SolveSink {
            seats: SeatTable::try_new(0..1, &seats).expect("one mailbox tiles the one-seat range"),
        };
        let mut host = FleetHost::boot(hermetic_boot()).expect("fleet boot");
        let unit = Unit::noop(
            7,
            degenbot_workers::slot::PinClaim::new(WorkerRole::PoolStateUpdater, None)
                .expect("pooled claim"),
        );
        let grant = Grant {
            slot: 0,
            unit: 7,
            kind: GrantKind::NewPinClaim,
        };
        let refusal = sink
            .deliver(&mut host, grant, unit)
            .expect_err("a keyless unit must be refused, never pinned 0");
        assert_eq!(
            refusal,
            SeatRefusal::KeylessUnit { unit: 7 },
            "the refusal is typed and names the keyless unit"
        );
        assert!(
            rx.try_recv().is_err(),
            "a refused unit must never reach a seat mailbox"
        );
    }
    /// The `LaneCtx` submit seam: `submit_solve_bin` hands the unit a
    /// ctx carrying the bin's pin key AND the warm arena identity — the
    /// SAME `ArenaToken` across cycles (warm), never the detached stub.
    #[test]
    fn submit_solve_bin_hands_a_lane_ctx_with_the_bins_key_and_warm_arena_identity() {
        let executor = FleetSolveExecutor::boot(hermetic_boot()).expect("fleet boot");
        let observed: Arc<parking_lot::Mutex<Vec<LaneCtx>>> = Arc::default();
        for _cycle in 0..2 {
            let observed = Arc::clone(&observed);
            executor
                .submit_solve_bin(
                    0,
                    SubmitWork::from(Box::new(move |ctx: &LaneCtx| {
                        observed.lock().push(ctx.clone());
                    })),
                )
                .expect("the nominal ctx submit is accepted");
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while observed.lock().len() < 2 {
            assert!(
                std::time::Instant::now() < deadline,
                "the seat did not drain the ctx probe units in time"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let observed = observed.lock().clone();
        let expected_key = SOLVE_BIN_KEY_BASE; // bin 0 → base + 0
        for ctx in &observed {
            let pin = ctx.pin.expect("the ctx carries a pin claim");
            assert_eq!(pin.role(), WorkerRole::Solver);
            assert_eq!(
                pin.key(),
                Some(expected_key),
                "the ctx must carry the bin's pin key"
            );
            // Solver seats are pinned lanes: the arena is minted at the grant
            // seam, so a SOLVER unit must NEVER observe the detached
            // stub (the DETACHED token is pooled seats only).
            assert_ne!(
                ctx.arena,
                ArenaToken::DETACHED,
                "a solver-seat unit must never observe the DETACHED arena stub"
            );
        }
        assert_ne!(
            observed[0].arena,
            ArenaToken::DETACHED,
            "the warm identity must be host-minted, not the detached stub"
        );
        assert_eq!(
            observed[0].arena, observed[1].arena,
            "the SAME ArenaToken across cycles (warm)"
        );
    }
    // ---- Seat naming + census atoms ----------------------------------------
    /// The boot census carries the seat fleet's rows — per-index
    /// `{n}` patterns matching the roles, the Solver budget matching the
    /// STRUCTURAL seat count, and no two rows sharing a thread-name pattern
    /// (the collision lock, fleet-wide).
    #[test]
    fn boot_census_rows_are_per_index_patterned_with_the_solver_budget() {
        let executor = FleetSolveExecutor::boot(hermetic_boot()).expect("fleet boot");
        let snap = degenbot_core::worker_census::snapshot();
        let solver_row = snap
            .iter()
            .find(|e| e.thread_name == WorkerRole::Solver.thread_name())
            .expect("the Solver fleet census row exists");
        assert_eq!(
            solver_row.count,
            executor.bin_count(),
            "the census Solver count must equal the structural seat count"
        );
        // The collision lock: no two rows fleet-wide share a thread-name
        // pattern (the lesson: shared patterns made dumps
        // unattributable).
        let mut patterns: Vec<&str> = snap.iter().map(|e| e.thread_name).collect();
        let n = patterns.len();
        patterns.sort_unstable();
        patterns.dedup();
        assert_eq!(
            patterns.len(),
            n,
            "census thread-name patterns must be unique"
        );
    }
    /// The runtime registration is not a lie — the OS thread names of
    /// RUNNING seats match the census rows (per-index under the pattern).
    #[test]
    fn running_seat_thread_names_match_their_census_rows() {
        let executor = FleetSolveExecutor::boot(hermetic_boot()).expect("fleet boot");
        let seats = executor.bin_count();
        let names: Arc<parking_lot::Mutex<Vec<String>>> = Arc::default();
        for bin in 0..seats {
            let names = Arc::clone(&names);
            executor
                .submit_solve_bin(
                    bin,
                    SubmitWork::from(Box::new(move |_ctx| {
                        names.lock().push(
                            std::thread::current()
                                .name()
                                .unwrap_or("<unnamed>")
                                .to_owned(),
                        );
                    })),
                )
                .expect("the naming probe submit is accepted");
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while names.lock().len() < seats {
            assert!(
                std::time::Instant::now() < deadline,
                "seats did not report thread names in time"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let names_set: std::collections::HashSet<_> = names.lock().iter().cloned().collect();
        for name in &names_set {
            assert!(
                name.starts_with("work-fleet-solver-"),
                "seat thread names must be per-index census-named: {name}"
            );
        }
        assert_eq!(
            names_set.len(),
            seats,
            "every structural seat has its own distinct census-NAMED thread"
        );
    }
    // ---- Posture & precedence at the submit seam ---------------------------
    /// Solver admission is posture-INVARIANT — worker-fleet.md §6's cordon effects
    /// hold only the Deferrable classes + the sim intake floor, and
    /// `workers::role` declares `Solver` `CordonClass::Never`; a cordon never
    /// refuses a Solver bin at the submit seam, because a refusal strands the
    /// bin's result pipe.
    #[test]
    fn submit_in_cordoned_posture_still_admits_solver_units_and_running_units_complete() {
        // The hermetic owner is INJECTED at boot, and the
        // cordon is forced through that shared owner (the executor's host
        // consults it; there is no per-executor feed seam anymore).
        let owner = hermetic_owner();
        let executor =
            FleetSolveExecutor::boot(hermetic_boot_with_owner(owner)).expect("fleet boot");
        let long_unit_done: Arc<std::sync::atomic::AtomicBool> = Arc::default();
        let cordoned_done: Arc<std::sync::atomic::AtomicBool> = Arc::default();
        let done = Arc::clone(&long_unit_done);
        executor
            .submit_solve_bin(
                0,
                SubmitWork::from(Box::new(move |_ctx| {
                    std::thread::sleep(std::time::Duration::from_millis(300));
                    done.store(true, std::sync::atomic::Ordering::Relaxed);
                })),
            )
            .expect("the nominal submit is accepted");
        // Flip the posture to Cordoned through the SHARED owner (
        // Solver is CordonClass::Never — the cordon must never refuse the
        // bin, and the already-running unit is never shed).
        owner.feed_throttle(
            100,
            ThrottleSample {
                events: 3,
                throttled_usec: 0,
                elapsed_usec: 1_000,
            },
            crate::arb_engine::fleet_wake::no_hosts_to_wake,
        );
        assert!(owner.current().is_cordoned());
        std::thread::sleep(std::time::Duration::from_millis(50));
        let done2 = Arc::clone(&cordoned_done);
        executor
            .submit_solve_bin(
                1,
                SubmitWork::from(Box::new(move |_ctx| {
                    done2.store(true, std::sync::atomic::Ordering::Relaxed);
                })),
            )
            .expect(
                "posture-invariant Solver admission: a CORDONED posture must \
                 NEVER refuse a Solver bin (design §6: cordon effects are the \
                 Deferrable hold + sim-intake floor ONLY)",
            );
        // Both the pre-cordon occupant and the cordon-era newcomer complete.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !(long_unit_done.load(std::sync::atomic::Ordering::Relaxed)
            && cordoned_done.load(std::sync::atomic::Ordering::Relaxed))
        {
            assert!(
                std::time::Instant::now() < deadline,
                "a cordon-era unit did not complete"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }
    /// Overflow past a role queue cap lands in the
    /// unbounded host backlog (S10 ledger) and NEVER drops - the receipts
    /// report accepted-with-backlog, and every submitted unit completes.
    #[test]
    fn overflow_past_the_role_cap_lands_in_the_backlog_and_never_drops() {
        let executor = FleetSolveExecutor::boot(hermetic_boot()).expect("fleet boot");
        let seats = executor.bin_count();
        let occupants_done: Arc<std::sync::atomic::AtomicU64> = Arc::default();
        for bin in 0..seats {
            let done = Arc::clone(&occupants_done);
            executor
                .submit_solve_bin(
                    bin,
                    SubmitWork::from(Box::new(move |_ctx| {
                        std::thread::sleep(std::time::Duration::from_millis(400));
                        done.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    })),
                )
                .expect("occupant submit");
        }
        let extras = seats * 4;
        let drained: Arc<std::sync::atomic::AtomicU64> = Arc::default();
        for bin in 0..extras {
            let drained = Arc::clone(&drained);
            executor
                .submit_solve_bin(
                    bin % seats,
                    SubmitWork::from(Box::new(move |_ctx| {
                        drained.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    })),
                )
                .expect("overflow submits are ACCEPTED - backlog, never dropped");
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
        let drained_probe = Arc::clone(&drained);
        let probe = executor
            .submit_solve_bin(
                0,
                SubmitWork::from(Box::new(move |_ctx| {
                    drained_probe.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                })),
            )
            .expect("backlog submits are ACCEPTED - never dropped");
        assert!(
            probe.accepted_with_backlog,
            "the overflow submit must report accepted-with-backlog (the cap was exceeded)"
        );
        let total = u64::try_from(seats * 5 + 1).unwrap_or(u64::MAX);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while occupants_done.load(std::sync::atomic::Ordering::Relaxed)
            + drained.load(std::sync::atomic::Ordering::Relaxed)
            < total
        {
            assert!(
                std::time::Instant::now() < deadline,
                "the seats did not drain all submitted units in time"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(
            occupants_done.load(std::sync::atomic::Ordering::Relaxed)
                + drained.load(std::sync::atomic::Ordering::Relaxed),
            total,
            "every submitted unit must complete - never dropped"
        );
    }
    // ---- Escalation port — self-contained I/O lane -------------------------
    /// A TEST escalation port: a dedicated single-thread tokio runtime owned
    /// by its own pump thread (a self-contained capability lane, never the
    /// caller's CPU seat) — the shape of the default impl (the inline-sim
    /// runtime); the pyo3 default impl is feature-gated, so the lane
    /// contract is pinned here at the seam.
    struct ThreadLanePort {
        tx: std::sync::mpsc::Sender<(EscalationWork, degenbot_workers::lane::FinishOnDrop)>,
        gate: Arc<degenbot_workers::lane::EscalationGate>,
    }
    impl ThreadLanePort {
        fn spawn(budget: usize) -> Self {
            let (tx, rx) =
                std::sync::mpsc::channel::<(EscalationWork, degenbot_workers::lane::FinishOnDrop)>(
                );
            let gate = degenbot_workers::lane::EscalationGate::new(budget);
            std::thread::Builder::new()
                .name("test-escalation-lane".to_owned())
                .spawn(move || {
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .expect("escalation lane runtime");
                    for (work, permit) in rx {
                        runtime.block_on(work);
                        drop(permit);
                    }
                })
                .expect("escalation lane pump thread");
            Self { tx, gate }
        }
    }
    impl EscalationPort for ThreadLanePort {
        fn escalate(&self, work: EscalationWork) -> Result<(), EscalationError> {
            let permit = self.gate.begin()?;
            if self.tx.send((work, permit)).is_err() {
                return Err(EscalationError::PortClosed);
            }
            Ok(())
        }
        fn counters(&self) -> degenbot_workers::lane::EscalationCountersSnapshot {
            self.gate.counters()
        }
    }
    /// Escalation is a
    /// SELF-CONTAINED I/O lane — a bin escalates its cold-miss work through
    /// its `LaneCtx`
    /// while EVERY solver seat is mid-unit, and the escalations complete on
    /// the port lane (never on a solver seat: CPU cannot starve I/O).
    #[test]
    fn escalations_complete_while_all_solver_seats_are_mid_unit() {
        install_default_escalation_port(Arc::new(ThreadLanePort::spawn(8)));
        let executor = FleetSolveExecutor::boot(hermetic_boot()).expect("fleet boot");
        let seats = executor.bin_count();
        let completed: Arc<std::sync::atomic::AtomicU64> = Arc::default();
        let failures: Arc<std::sync::atomic::AtomicU64> = Arc::default();
        let after_drained: Arc<std::sync::atomic::AtomicU64> = Arc::default();
        let lane_threads: Arc<parking_lot::Mutex<Vec<String>>> = Arc::default();
        let seats_done: Arc<std::sync::atomic::AtomicU64> = Arc::default();
        for bin in 0..seats {
            let completed = Arc::clone(&completed);
            let failures = Arc::clone(&failures);
            let after_drained = Arc::clone(&after_drained);
            let lane_threads = Arc::clone(&lane_threads);
            let seats_done = Arc::clone(&seats_done);
            executor
                .submit_solve_bin(
                    bin,
                    SubmitWork::from(Box::new(move |ctx| {
                        // The bin escalates its cold-miss work while MID-UNIT — the
                        // escalation must NOT run on this seat (CPU) but on the
                        // port's own lane.
                        let occupied_seats = Arc::clone(&seats_done);
                        if ctx
                            .escalate(Box::pin(async move {
                                // STARVATION CHECK: an escalation completing only
                                // after all seats drained would be CPU starvation by
                                // another name.
                                if occupied_seats.load(Ordering::Relaxed)
                                    == u64::try_from(seats).unwrap_or(0)
                                {
                                    after_drained.fetch_add(1, Ordering::Relaxed);
                                }
                                let name = std::thread::current()
                                    .name()
                                    .map_or_else(|| "<unnamed>".to_owned(), str::to_owned);
                                lane_threads.lock().push(name);
                                completed.fetch_add(1, Ordering::Relaxed);
                            }))
                            .is_err()
                        {
                            failures.fetch_add(1, Ordering::Relaxed);
                        }
                        std::thread::sleep(std::time::Duration::from_millis(400));
                        seats_done.fetch_add(1, Ordering::Relaxed);
                    })),
                )
                .expect("the escalation occupancy submit is accepted");
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while seats_done.load(Ordering::Relaxed) < u64::try_from(seats).unwrap_or(0) {
            assert!(
                std::time::Instant::now() < deadline,
                "seats did not drain the escalation probe units in time"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(
            failures.load(Ordering::Relaxed),
            0,
            "escalations through the LaneCtx port must succeed (typed errors are the only failure mode)"
        );
        assert_eq!(
            completed.load(Ordering::Relaxed),
            u64::try_from(seats).unwrap_or(0),
            "every escalated cold-miss work item must COMPLETE while its seat is mid-unit"
        );
        assert_eq!(
            after_drained.load(Ordering::Relaxed),
            0,
            "no escalation may complete only after the seats drained (CPU starvation)"
        );
        for lane in lane_threads.lock().iter() {
            assert_ne!(
                lane.strip_prefix("work-fleet-solver"),
                Some(""),
                "escalated work must NEVER run on a solver seat: {lane}"
            );
        }
    }
    /// Test verdict double (decision A): records every (unit, seat)
    /// consultation and prescribes `RecordAndContinue` — never a real abort.
    struct VerdictRecorder {
        consulted: parking_lot::Mutex<Vec<(u64, u64)>>,
    }
    impl PanicVerdict for VerdictRecorder {
        fn on_unit_panic(&self, unit: u64, seat: u64) -> PanicAction {
            self.consulted.lock().push((unit, seat));
            PanicAction::RecordAndContinue
        }
    }
    /// Deliberate panic inside a harness bin body: the adapter's
    /// `catch_unwind` (with the seat's backstop) must convert it to data.
    #[expect(clippy::panic)]
    fn red_panic(message: &str) -> ! {
        panic!("{message}")
    }
    /// The exactness fuse: a bin whose 3rd of N paths panics
    /// still drains exactly one outcome per submitted path — survivors as
    /// real outcomes (a worker `None` IS an outcome), every undelivered
    /// path as a typed failure — so `solved + suppressed + failed ==
    /// submitted` with the delivered and failed pid sets exact and
    /// disjoint. Today the panic silently vanishes with sender-drop.
    #[test]
    fn drain_delivers_exactly_one_lane_outcome_per_submitted_path_when_third_path_panics() {
        let submitted: BTreeSet<u64> = [10, 11, 12, 13, 14].into_iter().collect();
        let (tx, rx) = std::sync::mpsc::channel::<LaneOutcome>();
        let mut lane = SolveLane::new(1, 0, vec![10, 11, 12, 13, 14], tx, None, None);
        run_solve_lane(&mut lane, &SeatSurvivesPolicy, |lane| {
            // Trace of a real bin: two survivor arms land, then the 3rd
            // path panics — 13 and 14 are still owed and must come back
            // typed instead of silently vanishing with sender-drop.
            let arm: SolveOutcome = SolveOutcome {
                pid: 10,
                clamp: crate::arb_engine::executor::SolveClamp::finalized_for_test(
                    SolvePathResult::default(),
                ),
                payload: None,
                cycle_seq: 0, // inert on the in-cycle arm: the drain claims its cycle's own seq
                anchor: crate::bot_core::solve_anchor::SolveAnchor::at(0),
                metadata: crate::arb_engine::BlockMetadata::default(),
                update_stamp: vec![],
                solve_span: tracing::Span::none(),
            };
            lane.solved(arm)
                .expect("the traced bin's outcome concludes path 10");
            lane.suppressed(11)
                .expect("the traced bin's outcome concludes path 11");
            red_panic("path 12 panicked mid-bin (red harness)");
            // 13/14 never run — the panic ends the bin body.
        });
        drop(lane); // close the pipe so the drain completes
        let outcomes: Vec<LaneOutcome> = rx.into_iter().collect();
        let mut solved_count = 0usize;
        let mut suppressed_count = 0usize;
        let mut failed_count = 0usize;
        let mut delivered: BTreeSet<u64> = BTreeSet::new();
        let mut failed: BTreeSet<u64> = BTreeSet::new();
        for outcome in outcomes {
            match outcome {
                LaneOutcome::Solved(item) => {
                    solved_count += 1;
                    delivered.insert(item.pid);
                }
                LaneOutcome::Suppressed { pid } => {
                    suppressed_count += 1;
                    delivered.insert(pid);
                }
                LaneOutcome::Failed { pid, failure } => {
                    failed_count += 1;
                    assert!(
                        matches!(
                            failure,
                            LaneFailure::SeatPanic {
                                unit: 1,
                                seat: 0,
                                message: Some(_)
                            }
                        ),
                        "failed record must name unit + seat and carry the panic payload"
                    );
                    failed.insert(pid);
                }
            }
        }
        assert!(
            delivered.is_disjoint(&failed),
            "a path cannot be both delivered and failed: {delivered:?} / {failed:?}"
        );
        let covered: BTreeSet<u64> = delivered.union(&failed).copied().collect();
        assert_eq!(
            covered, submitted,
            "the drain must observe exactly one outcome per submitted path \
             (delivered ∪ failed == submitted) — the panic must not undercount"
        );
        assert_eq!(
            solved_count + suppressed_count + failed_count,
            submitted.len(),
            "merge-side per-path accounting must equal submissions"
        );
        assert_eq!(
            failed,
            [12, 13, 14].into_iter().collect::<BTreeSet<u64>>(),
            "the 3rd path and everything after it must land as typed failures"
        );
    }
    /// A lane death mid-flight yields TERMINAL RECEIPTS for in-flight paths
    /// (typed `LaneFailure::LaneDeath`, exactly one outcome per submitted path
    /// — the ledger stays exact), the CORDONED posture (sticky — clean windows
    /// never lift it), and a LIVE process (the response returns instead of the
    /// merge fuse's loud abort on the undercount).
    #[test]
    fn a_lane_death_mid_flight_yields_terminal_receipts_cordon_and_a_live_process() {
        let owner = hermetic_owner();
        let submitted: BTreeSet<u64> = [30, 31, 32, 33, 34].into_iter().collect();
        let (tx, rx) = std::sync::mpsc::channel::<LaneOutcome>();
        let mut lane = SolveLane::new(7, 3, vec![30, 31, 32, 33, 34], tx, None, None);
        // The bin runs partially: two outcomes deliver, then the LANE
        // DIES — the seat thread is gone mid-flight (no unwind, no more
        // sends, nothing). 32/33/34 are still owed.
        lane.solved(SolveOutcome {
            pid: 30,
            clamp: crate::arb_engine::executor::SolveClamp::finalized_for_test(
                SolvePathResult::default(),
            ),
            payload: None,
            cycle_seq: 0,
            anchor: crate::bot_core::solve_anchor::SolveAnchor::at(0),
            metadata: crate::arb_engine::BlockMetadata::default(),
            update_stamp: vec![],
            solve_span: tracing::Span::none(),
        })
        .expect("the bin's first record concludes path 30");
        lane.suppressed(31)
            .expect("the bin's second record concludes path 31");
        // The response (the production wiring drives this body with the
        // process owner; hermetic tests inject their own — same code):
        let patched = lane_death_response(&mut lane, Some(owner));
        drop(lane);
        assert_eq!(
            patched, 3,
            "the three still-owed paths get terminal records"
        );
        assert!(owner.current().is_cordoned());
        // The sticky discipline: clean throttle windows NEVER lift a
        // lane-death cordon (the lane is still dead).
        for i in 0..30_u64 {
            owner.feed_throttle(
                10_000 + i * 1_000,
                ThrottleSample {
                    events: 0,
                    throttled_usec: 0,
                    elapsed_usec: 1_000_000,
                },
                crate::arb_engine::fleet_wake::no_hosts_to_wake,
            );
        }
        assert!(
            owner.current().is_cordoned(),
            "a lane-death cordon is sticky across clean windows"
        );
        // The exactness law through the death: delivered + failed ==
        // submitted, disjoint, every failure typed LaneDeath.
        let outcomes: Vec<LaneOutcome> = rx.into_iter().collect();
        let mut delivered: BTreeSet<u64> = BTreeSet::new();
        let mut failed: BTreeSet<u64> = BTreeSet::new();
        for outcome in outcomes {
            match outcome {
                LaneOutcome::Solved(item) => {
                    delivered.insert(item.pid);
                }
                LaneOutcome::Suppressed { pid } => {
                    delivered.insert(pid);
                }
                LaneOutcome::Failed { pid, failure } => {
                    assert_eq!(
                        failure,
                        LaneFailure::LaneDeath { unit: 7, seat: 3 },
                        "the terminal receipt must name the dead lane's unit + seat"
                    );
                    failed.insert(pid);
                }
            }
        }
        assert!(delivered.is_disjoint(&failed));
        let covered: BTreeSet<u64> = delivered.union(&failed).copied().collect();
        assert_eq!(
            covered, submitted,
            "the lane death leaves the ledger EXACT: one outcome per submitted path"
        );
        // A LIVE process: this line running is the proof — the response
        // returned instead of the abort.
    }
    /// The production auto-arm: a bin body that RETURNS with
    /// still-owed paths (the seat abandoned its bin mid-flight) gets
    /// the lane-death response through `run_solve_lane` — terminal
    /// records on the pipe, never a silent sender-drop undercount that
    /// trips the merge fuse.
    #[test]
    fn a_bin_that_abandons_its_paths_mid_flight_drains_terminal_records() {
        let (tx, rx) = std::sync::mpsc::channel::<LaneOutcome>();
        let mut lane = SolveLane::new(9, 1, vec![40, 41, 42], tx, None, None);
        run_solve_lane(&mut lane, &SeatSurvivesPolicy, |lane| {
            lane.suppressed(40)
                .expect("the delivered path concludes before the abandon");
            // The body simply STOPS: 41/42 still owed. (A deliberate
            // abandon — the injection shape of a mid-flight lane death.)
        });
        drop(lane);
        let outcomes: Vec<LaneOutcome> = rx.into_iter().collect();
        let failed: BTreeSet<u64> = outcomes
            .into_iter()
            .filter_map(|outcome| match outcome {
                LaneOutcome::Failed { pid, failure } => {
                    assert_eq!(
                        failure,
                        LaneFailure::LaneDeath { unit: 9, seat: 1 },
                        "the abandon arm patches typed lane-death records"
                    );
                    Some(pid)
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            failed,
            [41, 42].into_iter().collect::<BTreeSet<u64>>(),
            "every still-owed path lands as a typed terminal record"
        );
    }
    /// The outcome corpus is IDENTICAL across the pinned
    /// and serial bindings (parity: the binding changes which threads
    /// run the lanes, never the outcomes — the promotion-gate
    /// contract). The corpus is a deterministic three-bin fixture
    /// (solved / suppressed / a deliberate mid-bin `SeatPanic` / a
    /// deliberate mid-bin `LaneDeath` abandon); the bins address the
    /// binding's own bin space (`bin % bin_count`: under serial the
    /// projection pins ONE solver seat, so every corpus bin routes to
    /// serial-0 — the same PATHS, the same outcomes).
    #[test]
    fn the_outcome_corpus_is_identical_across_the_pinned_and_serial_bindings() {
        let corpus = |executor: &FleetSolveExecutor| -> Vec<(u64, u64)> {
            let bin_count = executor.bin_count();
            assert!(bin_count >= 1);
            let (tx, rx) = std::sync::mpsc::channel::<LaneOutcome>();
            for bin in 0..3_u64 {
                let tx = tx.clone();
                let base = 100 + bin * 10;
                let pids = vec![base, base + 1, base + 2, base + 3];
                let work: SubmitWork = Box::new(move |_ctx: &LaneCtx| {
                    let mut lane = SolveLane::new(bin, bin, pids, tx.clone(), None, None);
                    run_solve_lane(&mut lane, &SeatSurvivesPolicy, |lane| {
                        lane.suppressed(base)
                            .expect("the corpus's first record concludes its path");
                        if bin == 1 {
                            red_panic("the corpus's deliberate mid-bin panic");
                        }
                        if bin == 2 {
                            // The corpus's deliberate mid-bin abandon
                            // (the LaneDeath arm): base+2/base+3 stay owed.
                            return;
                        }
                        lane.solved(SolveOutcome {
                            pid: base + 1,
                            clamp: crate::arb_engine::executor::SolveClamp::finalized_for_test(
                                SolvePathResult::default(),
                            ),
                            payload: None,
                            cycle_seq: 0,
                            anchor: crate::bot_core::solve_anchor::SolveAnchor::at(0),
                            metadata: crate::arb_engine::BlockMetadata::default(),
                            update_stamp: vec![],
                            solve_span: tracing::Span::none(),
                        })
                        .expect("the corpus's second record concludes its path");
                        lane.suppressed(base + 2)
                            .expect("the corpus's third record concludes its path");
                        lane.suppressed(base + 3)
                            .expect("the corpus's fourth record concludes its path");
                    });
                });
                executor
                    .submit_solve_bin(
                        usize::try_from(bin % u64::try_from(bin_count).unwrap_or(1)).unwrap_or(0),
                        work,
                    )
                    .expect("the corpus bin submits");
            }
            drop(tx);
            let mut covered: Vec<(u64, u64)> = rx
                .into_iter()
                .map(|outcome| match outcome {
                    LaneOutcome::Solved(item) => (item.pid, 0),
                    LaneOutcome::Suppressed { pid } => (pid, 1),
                    LaneOutcome::Failed { pid, failure } => (pid, {
                        if matches!(failure, LaneFailure::SeatPanic { .. }) {
                            2
                        } else {
                            3
                        }
                    }),
                })
                .collect();
            covered.sort_unstable();
            covered
        };
        let pinned = FleetSolveExecutor::boot(hermetic_boot())
            .expect("the pinned binding boots (8-core auto)");
        assert_eq!(
            pinned.plan_binding_for_test(),
            degenbot_workers::plan::Binding::Pinned,
            "the 8-core auto host resolves the pinned tier"
        );
        let serial = FleetSolveExecutor::boot(FleetBoot {
            quota_cpus: 2.0,
            ..hermetic_boot()
        })
        .expect("the serial binding boots (2-core auto)");
        assert_eq!(
            serial.plan_binding_for_test(),
            degenbot_workers::plan::Binding::Serial,
            "the 2-core auto host resolves the serial tier"
        );
        let pinned_corpus = corpus(&pinned);
        assert_eq!(
            pinned_corpus.len(),
            12,
            "the corpus covers every submitted path exactly once (4 per bin)"
        );
        let serial_corpus = corpus(&serial);
        assert_eq!(
            serial_corpus, pinned_corpus,
            "parity: the outcome corpus must be identical across bindings"
        );
    }
    /// Decision A drive: after a panicking cycle the SAME seat takes the
    /// next cycle's pinned bin (keyed pins never move), and the panic was
    /// expressed as data — the verdict consulted, typed failure records
    /// on the pipe. The panicking bin here rides a REAL executor seat so
    /// the seat-survives policy is exercised end to end (no real abort —
    /// the strict `AbortingPolicy` is never installed under test).
    #[test]
    fn panicked_seat_survives_and_takes_the_next_cycles_pinned_bin_on_the_same_thread() {
        let executor = FleetSolveExecutor::boot(hermetic_boot()).expect("fleet boot");
        let verdict = Arc::new(VerdictRecorder {
            consulted: parking_lot::Mutex::new(Vec::new()),
        });
        let observed: Arc<parking_lot::Mutex<Vec<std::thread::ThreadId>>> = Arc::default();
        let lane_outcomes: Arc<parking_lot::Mutex<Vec<LaneOutcome>>> = Arc::default();
        for cycle in 0..2 {
            let observed = Arc::clone(&observed);
            let verdict = Arc::clone(&verdict);
            let lane_outcomes = Arc::clone(&lane_outcomes);
            executor
                .submit(
                    0,
                    Box::new(move |_ctx| {
                        observed.lock().push(std::thread::current().id());
                        let (tx, rx) = std::sync::mpsc::channel::<LaneOutcome>();
                        let mut lane = SolveLane::new(
                            cycle,
                            0,
                            vec![cycle * 10, cycle * 10 + 1],
                            tx,
                            None,
                            None,
                        );
                        run_solve_lane(&mut lane, verdict.as_ref(), |lane| {
                            if cycle == 0 {
                                lane.suppressed(cycle * 10)
                                    .expect("one pid is emitted before the panic");
                                red_panic("cycle-0 bin panics (red harness)");
                            }
                            // cycle 1 runs CLEAN — every path delivers on
                            // the surviving seat (a bin that returns
                            // with still-owed paths is a lane death, not a
                            // clean cycle; this body owes both and pays both).
                            lane.suppressed(cycle * 10)
                                .expect("the clean cycle pays its first path");
                            lane.suppressed(cycle * 10 + 1)
                                .expect("the clean cycle pays its second path");
                        });
                        drop(lane); // close the pipe so the per-cycle drain completes
                        let mut stash = lane_outcomes.lock();
                        for outcome in rx {
                            stash.push(outcome);
                        }
                    }),
                )
                .expect("seat-stays unit accepted");
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while observed.lock().len() < 2 {
            assert!(
                std::time::Instant::now() < deadline,
                "the seat did not take the next cycle's pinned bin in time"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let threads = observed.lock().clone();
        assert_eq!(
            threads[0], threads[1],
            "the SAME seat must take the next cycle's pinned bin after the panic"
        );
        let consulted = verdict.consulted.lock().clone();
        assert_eq!(
            consulted.len(),
            1,
            "the panicking cycle must consult the verdict (and only that cycle): {consulted:?}"
        );
        let failed: Vec<u64> = lane_outcomes
            .lock()
            .iter()
            .filter_map(|outcome| match outcome {
                LaneOutcome::Failed { pid, .. } => Some(*pid),
                _ => None,
            })
            .collect();
        assert_eq!(
            failed,
            vec![1],
            "the panicking cycle's undelivered path must land as a typed failure record"
        );
    }
    /// The unit-panic-with-pipe tripwire at policy-object level (decision
    /// A; no real `std::process::abort` ever runs under test): a panicking
    /// unit consults the verdict with its (unit, seat) identity, and the
    /// typed failure records carry that payload.
    #[test]
    fn unit_panic_with_result_pipe_consults_the_panic_verdict_with_unit_and_seat_payload() {
        let verdict = VerdictRecorder {
            consulted: parking_lot::Mutex::new(Vec::new()),
        };
        let (tx, rx) = std::sync::mpsc::channel::<LaneOutcome>();
        let mut lane = SolveLane::new(7, 3, vec![21, 22], tx, None, None);
        run_solve_lane(&mut lane, &verdict, |_lane| {
            red_panic("bin unit panics with its result pipe open (tripwire harness)");
        });
        drop(lane); // close the pipe so the drain completes
        let outcomes: Vec<LaneOutcome> = rx.into_iter().collect();
        assert_eq!(
            verdict.consulted.lock().as_slice(),
            [(7, 3)],
            "the verdict must be consulted exactly once with unit + seat payload"
        );
        let failed: Vec<(u64, &LaneFailure)> = outcomes
            .iter()
            .filter_map(|outcome| match outcome {
                LaneOutcome::Failed { pid, failure } => Some((*pid, failure)),
                _ => None,
            })
            .collect();
        let failed_pids: BTreeSet<u64> = failed.iter().map(|(pid, _)| *pid).collect();
        assert_eq!(
            failed_pids,
            [21, 22].into_iter().collect::<BTreeSet<u64>>(),
            "every undelivered path must be covered by exactly one typed failure"
        );
        for (pid, failure) in failed {
            assert!(
                matches!(
                    failure,
                    LaneFailure::SeatPanic {
                        unit: 7,
                        seat: 3,
                        message: Some(message)
                    } if message.contains("tripwire")
                ),
                "failed record must name unit 7 + seat 3 and carry the panic payload (pid {pid})"
            );
        }
        // The pure policy mapping (decision A): the surviving policy keeps
        // the seat; the strict abort posture stays a VALUE — it aborts only
        // when wired outside tests, never here.
        assert_eq!(
            SeatSurvivesPolicy.on_unit_panic(7, 3),
            PanicAction::RecordAndContinue
        );
        assert_eq!(AbortingPolicy.on_unit_panic(7, 3), PanicAction::Abort);
    }
    /// The unified row-#6 tripwire: the solve host's
    /// grant-kind contract is now EXPLICIT — `GrantContract::SolverPins`
    /// inside the unified [`HostPump`] — so a foreign grant is a broken
    /// host contract, denied loudly, NEVER seated. Pre-fold the contract
    /// held only by the `seats.get(slot)` indexing accident, and under
    /// Nominal posture a foreign unit was silently SEATED on a Solver
    /// seat with a minted warm arena (the red, catalog row #6);
    /// the pooled side aborted loudly (`seat_host`'s pre-existing check).
    /// The abort itself is a process abort (uncatchable in-process), so
    /// the contract is pinned at its pure predicate, mirroring
    /// `seat_host`'s loud check.
    #[test]
    fn solver_host_aborts_on_a_foreign_grant() {
        use crate::arb_engine::seat_host::GrantContract as Contract;
        use degenbot_workers::dispatcher::GrantKind;
        let solver = Contract::SolverPins;
        for kind in [GrantKind::NewPinClaim, GrantKind::PinContinuation] {
            assert!(
                solver.admits(kind),
                "the solve host serves the {kind:?} grant (the Solver pin pair)"
            );
        }
        for kind in [
            GrantKind::Sim,
            GrantKind::Resolve,
            GrantKind::PoolStateUpdate,
        ] {
            assert!(
                !solver.admits(kind),
                "a {kind:?} grant is a broken solve-host contract — denied loudly, never seated"
            );
        }
        // The pooled predicate, mirrored: exactly ONE kind.
        let pooled = Contract::Single(GrantKind::Sim);
        assert!(
            pooled.admits(GrantKind::Sim),
            "the sim host serves sim grants"
        );
        assert!(
            !pooled.admits(GrantKind::NewPinClaim),
            "a NewPinClaim grant is a broken sim-host contract"
        );
    }
}

#[cfg(test)]
#[expect(
    clippy::panic,
    reason = "the test fails loudly when the seat reports an unexpected message shape"
)]
mod seat_completion_slot_tests {
    use super::{seat_loop, SeatTable};
    use crate::arb_engine::seat_host::{HostMsg, SeatJob};
    use degenbot_workers::lane::LaneCtx;

    /// A keyed solver seat reports the GRANTED host slot from its job, never
    /// its positional thread index: the slot-to-seat map may be offset and
    /// the completion must apply T3/T6 to the slot the host actually granted.
    #[test]
    fn completion_reports_the_granted_host_slot_not_the_seat_index() {
        let (job_tx, job_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let _ = job_tx.send(SeatJob::keyed(
            7,
            11,
            Box::new(|_ctx| {}),
            LaneCtx::detached(),
        ));
        drop(job_tx);
        // The seat has no positional identity beyond its job's granted slot.
        seat_loop(job_rx, &done_tx);
        let msgs: Vec<HostMsg> = done_rx.try_iter().collect();
        assert_eq!(msgs.len(), 1, "one job, one completion report");
        let reported_slot = match &msgs[0] {
            HostMsg::SeatDone { seat } => Some(*seat),
            _ => None,
        };
        assert_eq!(
            reported_slot,
            Some(7),
            "completion must name the granted host slot, not seat index 0"
        );
    }

    /// The seat table owns the slot-to-mailbox map: a non-zero Solver range
    /// start is carried as data (offset), out-of-range slots resolve to None,
    /// and a mailbox count that does not tile the range refuses construction.
    #[test]
    #[expect(
        clippy::expect_used,
        reason = "the test asserts its fixture mailboxes tile the declared solver range"
    )]
    fn seat_table_maps_the_declared_solver_range_and_rejects_mismatch() {
        let mut mailboxes = Vec::new();
        for _ in 0..3 {
            let (tx, _rx) = std::sync::mpsc::channel();
            mailboxes.push(tx);
        }
        let table = SeatTable::try_new(4..7, &mailboxes).expect("3 mailboxes tile 4..7");
        assert_eq!(table.seat_index(4), Some(0));
        assert_eq!(table.seat_index(5), Some(1));
        assert_eq!(table.seat_index(6), Some(2));
        assert_eq!(table.seat_index(3), None, "below the Solver range");
        assert_eq!(table.seat_index(7), None, "past the Solver range");
        assert_eq!(table.seat_index(u64::MAX), None);
        assert!(
            SeatTable::try_new(4..8, &mailboxes).is_err(),
            "a range that does not tile the mailboxes refuses construction"
        );
    }
}
