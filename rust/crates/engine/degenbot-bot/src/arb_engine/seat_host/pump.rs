//! The ONE host-message/waiting shape (ADR-079 D1): the unified
//! [`HostPump`] — `apply_host_msg` + the backlog-draining grant pump +
//! the recv loop — with the `HostMsg` vocabulary, the progress states,
//! and the seat-model / discipline seams ([`SeatSink`], [`HostDiscipline`]).

use super::admission::{
    admission, AdmissionInputs, GrantContract, NoProgressGuard, NoProgressStep, PassHold,
};
use degenbot_core::{op_error, op_warn};
use degenbot_workers::dispatcher::{EnqueueError, FleetHost, Grant, GrantKind, Unit};
use degenbot_workers::posture::FleetPosture;
use degenbot_workers::role::{CordonClass, WorkerRole};
use degenbot_workers::slot::SlotState;
use std::collections::VecDeque;
#[cfg(test)]
use std::sync::atomic::AtomicU64;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::Duration;
/// Host-bound message — ONE shape for all three fleet hosts: a
/// submitted unit, or a seat reporting how its unit ended. A FINISHED unit
/// applies the slot's own completion row ([`FleetHost::complete`] keys off the
/// slot FSM state: T5 pooled → idle, T3 Solver → warm re-pin); a PANICKED one
/// is a different message, because the completion row would report a unit that
/// never finished as done. Neither needs a per-role arm.
pub(crate) enum HostMsg {
    Enqueue(Unit),
    /// A seat's unit finished. The host applies the slot's completion row.
    SeatDone {
        seat: u64,
    },
    /// A seat's unit PANICKED: the seat survives, the unit never finished.
    ///
    /// A message of its own, never a `SeatDone`: completion applies the slot's
    /// completion row (T5 pooled run → idle, T3 Solver run → warm re-pin), which
    /// would report a unit that never finished as finished — and, on a pinnable
    /// role, mint the warm pin its aborted work must not inherit.
    SeatPanicked {
        seat: u64,
    },
    /// An untrusted posture-transition hint (T3): it carries NO value — the
    /// pump that follows re-reads the live owner, so a spurious, lost, or
    /// coalesced edge is benign. It can only cause an earlier wake.
    PostureEdge,
}
/// What the host's own queues hold — a PROJECTION recomputed from the live
/// host on every call, never stored:
///
/// - [`ProgressState::Backed`]: the unbounded backlog holds work. It outranks
///   the other two: the backlog drain runs FIRST, so a backed host is never
///   reported by the bounded queue behind it.
/// - [`ProgressState::Active`]: work is in flight — the bounded role queue
///   holds admitted units, or a seat of the hosted role is leased/running.
/// - [`ProgressState::Idle`]: nothing held anywhere.
///
/// A sticky fault is NOT a posture here. It is this host's durable
/// [`FaultResolution`], so a latched host still reports what its queues hold
/// and the two facts can never fight over one enum.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProgressState {
    /// A unit is queued for dispatch or running on a seat of the hosted role.
    Active,
    /// Nothing held: an empty backlog, an empty role queue, no seat of the
    /// hosted role in flight.
    Idle,
    /// The backlog is non-empty — held units await admission.
    Backed,
}
/// The typed OUTCOME of one fault drain on this host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FaultDrain {
    /// Units THIS drain resolved — they ran zero times: resolution is not
    /// execution, so a held unit runs at most once and here not at all.
    pub(crate) resolved: usize,
    /// Units this host has resolved since the latch was taken.
    pub(crate) total: usize,
}
/// The per-host fault-RESOLUTION state: the durable fact a first-wins global
/// cause cannot carry. [`ProgressState`] answers what the host is doing right
/// now; this answers what a sticky fault has already resolved HERE, so a unit
/// that arrives after the first drain is counted and reported instead of
/// vanishing behind an already-published cause.
///
/// Sticky by construction: `Latched` has no edge out, mirroring the latch it
/// follows (only a fresh process clears it).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FaultResolution {
    /// No fault watch: this host owns no intake receipt to resolve, so held
    /// work follows the lane-death flows instead of resolving here. Such a
    /// host can never latch — the faulted posture requires a watch.
    Unwatched,
    /// Watched, no lane death seen: nothing resolved.
    Clear,
    /// Watched and latched: `resolved` is this host's running total.
    Latched { resolved: usize },
}
impl FaultResolution {
    /// The state a host boots in. `watched` is whether the host was handed a
    /// fault watch — the process-global cause lives there, never here.
    pub(crate) const fn new(watched: bool) -> Self {
        if watched {
            Self::Clear
        } else {
            Self::Unwatched
        }
    }
    /// Whether a sticky fault is latched on this host.
    pub(crate) const fn latched(&self) -> bool {
        matches!(self, Self::Latched { .. })
    }
    /// The units this host has resolved under the latch.
    #[cfg(test)]
    pub(crate) const fn resolved(&self) -> usize {
        match self {
            Self::Latched { resolved } => *resolved,
            Self::Unwatched | Self::Clear => 0,
        }
    }
    /// Take the latch. Answers `true` on the FIRST entry only — the one time
    /// the cause is published — so a double lane-death delivery is idempotent.
    /// `Unwatched` never latches.
    fn latch(&mut self) -> bool {
        match self {
            Self::Unwatched | Self::Latched { .. } => false,
            Self::Clear => {
                *self = Self::Latched { resolved: 0 };
                true
            }
        }
    }
    /// Account one drain's resolution, or `None` when nothing is latched.
    fn drain(&mut self, resolved: usize) -> Option<FaultDrain> {
        match self {
            Self::Latched { resolved: total } => {
                *total += resolved;
                Some(FaultDrain {
                    resolved,
                    total: *total,
                })
            }
            Self::Unwatched | Self::Clear => None,
        }
    }
}
/// The seat failures a host has retired: the named record a panicked unit
/// leaves instead of a completion.
///
/// A `SeatDone` would report the unit as finished, so the panic is counted HERE
/// — by the host thread, across every pump pass of its life — and the slot is
/// retired through the drain edges (T7 → T8).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct SeatPanicCensus {
    panicked: usize,
}
impl SeatPanicCensus {
    /// A census with nothing retired yet.
    pub(crate) const fn new() -> Self {
        Self { panicked: 0 }
    }
    /// How many seat failures this host has retired.
    #[must_use]
    pub(crate) const fn panicked(self) -> usize {
        self.panicked
    }
    /// Account one panicked unit.
    fn record(&mut self) {
        self.panicked += 1;
    }
}
/// The cause a fault watch publishes: the sticky lane-death latch, the only
/// fault the fleet intake can latch.
const FAULT_CAUSE: &str = "lane-death";
/// The seat-model split of the unified host-message triple. The
/// triple (admission, backlog drain, grant loop) is ONE shape; routing a
/// GRANTED unit to its seat stays per host kind — the pooled `WorkQueue`
/// condvar pair vs the solve host's per-seat keyed mailboxes (warm arenas,
/// typed `LaneCtx`). Folding the seat models themselves is the
/// misfit; this trait is the seam that keeps them apart.
pub(crate) trait SeatSink {
    /// Route one T2-started grant to its seat. `host` is handed back
    /// because the solve sink mints the grant slot's warm arena
    /// (`ensure_arena`) at the same seam the pre-fold loop did.
    ///
    /// # Errors
    /// A [`SeatRefusal`] when the seat model cannot host the unit it was
    /// handed — the typed fact, never a defaulted lane.
    fn deliver(&self, host: &mut FleetHost, grant: Grant, unit: Unit) -> Result<(), SeatRefusal>;
}

/// Why a seat model REFUSED a granted unit. The seats are handed units the
/// FSM already admitted, so a refusal is a typed host-contract fact, never a
/// silent re-seat: the pump funnels it through the host's own loud refusal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub(crate) enum SeatRefusal {
    /// The unit carries no pin key, so it names no lane to run on. Absence is
    /// not bin 0 — every Solver bin key and the merge key are real seats.
    #[error("unit {unit} carries no pin key: a keyless unit names no lane (0 is a real key)")]
    KeylessUnit { unit: u64 },
}
/// The per-host loud-abort + wording seam of the unified triple: the
/// model-specific CONTEXT strings stay owned by their host module (the
/// pooled pair's ride the descriptor; solve's are its own), while the
/// stranded-pipe EMISSION is the ONE shared template (ADR-079 D3 —
/// `seat_host::abort_unrecoverable`). The unified code calls the SEMANTIC
/// operations only.
pub(crate) trait HostDiscipline {
    /// Unrecoverable host failure at a SHARED context ("backlog drain",
    /// "grant start (T2)") — never returns.
    fn fail(&self, context: &str, err: &str) -> !;
    /// The apply-time enqueue refusal — ONE pattern on both models:
    /// `"{noun} enqueue"` (the keyed host rides its mirrored noun).
    fn enqueue_refused(&self, err: &str) -> !;
    /// The `SeatDone` completion refusal — ONE wording on both models
    /// (ADR-079 D3): `"seat completion (T5)"` (the applied T-row itself is
    /// slot-FSM data, keyed off the slot state — see [`HostMsg::SeatDone`]).
    fn completion_refused(&self, err: &str) -> !;
    /// The row-#6 grant-kind contract denial (context `"dispatch grant"`).
    fn foreign_grant(&self, kind: GrantKind) -> !;
}
/// THE one host-message/waiting shape: `apply_host_msg` + the
/// backlog-draining grant pump + the recv loop, folded ONCE behind all
/// three fleet hosts. The pooled pair (sim + registration) and the solve
/// host parameterize it — everything the diverged pair actually
/// differed on is a field:
///
/// - [`SeatSink`] — the seat model split: the pooled
///   `WorkQueue` vs the solve host's per-seat keyed mailboxes.
/// - `mirror: Option<&AtomicUsize>` — the typed-submit receipt's
///   advisory stamp (solve only; `None` on the fire-and-forget pooled
///   port). It stores the BOUNDED role-queue length at the last stamp
///   (spill or `SeatDone`) — NOT the backlog depth: the receipt bit means
///   "the role queue was >= cap at the last stamp", an advisory lagging
///   flag exactly as `SubmitReceipt`'s doc says. (the
///   "backlog mirror" comment no longer overstates; the mechanism is kept.)
/// - [`GrantContract`] — the row-#6 grant-kind contract, now explicit on
///   all three hosts (solve GAINED it: pre-fold a foreign grant reached
///   the solve pump only to die by the `seats.get(slot)` indexing
///   accident — or, under Nominal, to be silently SEATED on a Solver
///   seat; the pooled side aborted loudly).
/// - [`HostDiscipline`] — the per-host abort funnel into the ONE
///   emission (ADR-079 D3; the contexts stay model-owned).
///
/// # Posture consult (behavior-EXACT for solve — spike-proven)
///
/// The consult runs UNCONDITIONALLY in the apply pre-check and the drain
/// guard. For the solve host this is provably a no-op:
/// `FleetHost::posture_admits_role` is `posture.admits_lease(role.
/// cordon_class())`, and `admits_lease` blocks ONLY the
/// `(FleetPosture::Cordoned(_), CordonClass::Deferrable)` pair
/// (`degenbot_workers::posture`), while `WorkerRole::Solver.cordon_class()`
/// is `CordonClass::Never` (`degenbot_workers::role`) — so the consult is
/// constant-true for Solver and the guard reduces to the cap-only check
/// the solve loop had pre-fold. The same proof covers the `try_enqueue`
/// hand-back arm: `EnqueueError::PostureHeld` fires only for Deferrable
/// units, never a Solver unit — the consult's unconditional presence here is
/// the point (one shape, one consult, class-derived).
///
/// # Wake discipline (the ratified contract — ADR-044)
///
/// The pump runs on a message AND on the `BackstopTick`: `recv_timeout` is
/// armed iff the backlog is non-empty (T2), so a guard change that arrives
/// with no message — a posture lift from the block-pump thread — still
/// re-runs the pump within the backstop. The posture owner does not signal
/// host channels directly (layering); instead every owner-mutating feeder
/// emits a `PostureEdge` (an untrusted, seq-stamped hint) through the
/// bot-side waker (`arb_engine::fleet_wake`), which promptly wakes parked
/// hosts. Both paths re-read the LIVE owner — neither carries a posture
/// value. A held backlog is therefore drained by the next tick at the
/// latest, never parked forever and never dropped (§10).
pub(crate) struct HostPump<'a> {
    /// The FSM — exclusively owned by this host thread.
    pub(crate) host: &'a mut FleetHost,
    /// The unbounded §10 backlog (FIFO; drains FIRST on every pass).
    pub(crate) backlog: &'a mut VecDeque<Unit>,
    /// The hosted role — the descriptor's pooled role or the Solver pin
    /// role; drives the queue len/cap keys and the posture consult.
    pub(crate) role: WorkerRole,
    /// The row-#6 grant-kind contract (loud on all three hosts).
    pub(crate) grants: GrantContract,
    /// The seat model.
    pub(crate) sink: &'a dyn SeatSink,
    /// The typed-receipt advisory mirror (solve only; `None` = pooled).
    pub(crate) mirror: Option<&'a AtomicUsize>,
    /// The per-host abort wording owner.
    pub(crate) discipline: &'a dyn HostDiscipline,
    /// The recv-timeout backstop (T2): armed iff the backlog is non-empty,
    /// so a guard change arriving with no message (a posture lift from the
    /// block-pump thread) still re-runs the pump. Read once per host loop
    /// from the typed config.
    pub(crate) backstop: Duration,
    /// The T4 no-progress guard (K consecutive STARVED passes trip the loud
    /// fail). Borrowed so it persists across every pump pass of one host
    /// thread.
    pub(crate) no_progress: &'a mut NoProgressGuard,
    /// The fault watch: the host publishes its CAUSE here (first-wins) so
    /// every parked intake receipt resolves terminally. `None` on hosts
    /// whose receipts are not pyo3-owned (sim/solve): such a host owns
    /// nothing to resolve, so it never latches and its held work follows the
    /// lane-death flows.
    pub(crate) fault: Option<&'a crate::arb_engine::fleet_intake::IntakeFaultWatch>,
    /// The per-host fault resolution (see [`FaultResolution`]) — the durable
    /// half, borrowed so it survives every pump pass of one host thread.
    pub(crate) resolution: &'a mut FaultResolution,
    /// The seat failures retired on this host (see [`SeatPanicCensus`]) — the
    /// durable half, borrowed across every pump pass like the resolution.
    pub(crate) panics: &'a mut SeatPanicCensus,
    /// Test seam (T2): counts timeout-driven backstop pumps so the tick rate
    /// can be asserted bounded. Absent from production builds.
    #[cfg(test)]
    pub(crate) ticks: Option<&'a AtomicU64>,
}
impl HostPump<'_> {
    /// Build the complete admission input tuple from the live host — the
    /// ONLY host read that feeds [`admission`].
    fn admission_inputs(&self) -> AdmissionInputs {
        AdmissionInputs {
            queue_len: self.host.queue_len(self.role),
            queue_cap: self.host.queue_cap(self.role),
            posture_admits: self.host.posture_admits_role(self.role),
        }
    }
    /// The work-posture projection (see [`ProgressState`]) — pure, and
    /// read live on every call so no caller can hold a stale copy.
    fn progress(&self) -> ProgressState {
        if !self.backlog.is_empty() {
            ProgressState::Backed
        } else if self.host.queue_len(self.role) > 0 || self.seats_busy() {
            ProgressState::Active
        } else {
            ProgressState::Idle
        }
    }
    /// Whether a cordon is ACTUALLY holding this host's intake right now —
    /// read live from the posture owner, and kept a separate fact from the
    /// admission verdict so `HeldOnCordon` is justified by an engaged cordon
    /// and never inferred from a verdict that merely names the posture term.
    fn cordon_holds_role(&self) -> bool {
        matches!(self.host.posture(), FleetPosture::Cordoned(_))
            && self.role.cordon_class() == CordonClass::Deferrable
    }
    /// Whether a seat of the hosted role is OCCUPIED by a unit: `Leased` or
    /// `Running` (in flight) and `Draining` (T7's shed — the unit still
    /// completes, then T8 frees the seat). A `Pinned` slot is a warm lease
    /// held across cycles (the Solver pin), not work, so it never makes a host
    /// `Active` nor a held pass capacity.
    fn seats_busy(&self) -> bool {
        self.host.slot_states().iter().any(|(_, state)| {
            matches!(
                state,
                SlotState::Leased { .. } | SlotState::Running { .. } | SlotState::Draining { .. }
            ) && state.role() == Some(self.role)
        })
    }
    /// Whether the host must resolve held work instead of admitting it: the
    /// sticky lane-death latch is held AND this host owns a fault watch.
    /// The watch condition is load-bearing — every host consults the same
    /// process posture owner, so a sticky latch there must never fault a
    /// host with no receipts to resolve (sim/solve share it with the
    /// registration intake).
    fn faulted(&self) -> bool {
        self.fault.is_some() && self.host.lane_death_held()
    }
    /// Publish the live backlog depth to the `degenbot_fleet_intake_backlog`
    /// gauge. Called at every pump exit and after a fault drain,
    /// so a stalled held backlog is observable.
    fn publish_backlog(&self) {
        crate::instruments::record(crate::instruments::CensusEvent::IntakeBacklog {
            role: self.role.label(),
            depth: self.backlog.len() as u64,
        });
    }
    /// The faulted arm: take the latch (publishing the watch's cause ONCE),
    /// drain the backlog AND the role queue, and report what THIS drain
    /// resolved on this host.
    ///
    /// Every pass reports, so a unit that arrives after the first drain is
    /// counted and voiced instead of being cleared behind an
    /// already-published cause. A repeat pass with nothing held resolves
    /// zero and changes nothing — the latch and the cause are first-wins.
    ///
    /// Granted in-flight units are untouched (they complete naturally). A
    /// held unit runs ZERO times here: resolution is not execution, so holds
    /// stay at-most-once.
    fn resolve_fault(&mut self) {
        // An unwatched host owns nothing to resolve (`FaultResolution::Unwatched`
        // never latches, and the pump gates on the same watch presence), so
        // held work must never be cleared through here.
        let Some(fault) = self.fault else {
            return;
        };
        let first = self.resolution.latch();
        // A state that did not take the latch has nothing to report: clearing
        // held work here would resolve it unaccounted, so it stays held.
        if !self.resolution.latched() {
            return;
        }
        // What the drain REMOVED is what gets reported: the backlog's length is
        // read at the clear, and the role queue answers its own count. A
        // pre-read of the queue was a second number for one removal — and the
        // discarded answer here was exactly the count this line reported.
        let backlogged = self.backlog.len();
        self.backlog.clear();
        let queued = self.host.drain_role_queue(self.role);
        let held = backlogged + queued;
        self.publish_backlog();
        if first {
            fault.set(crate::arb_engine::fleet_intake::IntakeFault { cause: FAULT_CAUSE });
        }
        let Some(FaultDrain { resolved, total }) = self.resolution.drain(held) else {
            return;
        };
        if !first && resolved == 0 {
            return;
        }
        op_error!(domain = solver, role = ?self.role,
            resolved,
            total,
            "lane-death latch held — {resolved} queued/backlogged unit(s) resolved terminally (never executed), {total} resolved on this host; in-flight units complete naturally"
        );
    }
    /// The ONE dispatch loop (worker-fleet.md §4): recv → apply → pump. Exits
    /// when the submission channel closes (all executor handles dropped —
    /// process teardown).
    ///
    /// # Lint note
    /// `rx` is taken by value under an explicit lint expectation: the
    /// Receiver's ownership moves into the spawned host thread — a borrow
    /// cannot cross the thread boundary.
    #[expect(
        clippy::needless_pass_by_value,
        reason = "the host Receiver's ownership moves into the spawned host thread — a borrow cannot cross the thread boundary"
    )]
    pub(crate) fn run(mut self, rx: mpsc::Receiver<HostMsg>) {
        loop {
            // Arm the backstop IFF a backlog exists (T2): a held backlog is
            // the only state whose guards can change with NO message (the
            // posture owner is fed by the block-pump thread). A Backed host
            // therefore wakes on the timer and re-runs the pump; an empty
            // host keeps the blocking recv (no busy-spin when parked empty).
            let msg = if self.progress() == ProgressState::Backed {
                match rx.recv_timeout(self.backstop) {
                    Ok(msg) => Some(msg),
                    // The mandatory liveness input: re-evaluate every mutable
                    // guard, then drain whatever the lift unblocked.
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        #[cfg(test)]
                        if let Some(ticks) = self.ticks {
                            ticks.fetch_add(1, Ordering::Relaxed);
                        }
                        None
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            } else {
                match rx.recv() {
                    Ok(msg) => Some(msg),
                    Err(_) => break,
                }
            };
            if let Some(msg) = msg {
                self.apply_host_msg(msg);
            }
            self.pump();
        }
    }
    /// Apply one submission or completion (both arrive on the single host
    /// channel — completions can never starve behind a blocking recv).
    pub(crate) fn apply_host_msg(&mut self, msg: HostMsg) {
        match msg {
            HostMsg::Enqueue(unit) => {
                // Pre-check capacity INSTEAD of failing enqueue: the host
                // thread owns every queue mutation, so the check is exact.
                // Units that do not fit spill to the backlog (unbounded,
                // like the legacy pipelines) and drain FIRST on the next
                // pump — never dropped (§10 ledger).
                //
                // The pre-check ALSO consults the ONE shared posture owner
                //, unconditionally. For Solver this is
                // provably a no-op (the struct doc's proof:
                // `admits_lease` blocks only `(Cordoned, Deferrable)`;
                // `Solver` is `CordonClass::Never`) — the consult's
                // presence is the unified shape, not a new gate.
                if !admission(self.admission_inputs()).admits() {
                    self.backlog.push_back(unit);
                    if let Some(mirror) = self.mirror {
                        // The spill stamp: the receipt's advisory reads the
                        // BOUNDED role-queue length at the stamp — not the
                        // backlog depth.
                        mirror.store(self.host.queue_len(self.role), Ordering::Relaxed);
                    }
                } else if let Err((err, unit)) = self.host.try_enqueue(unit) {
                    if matches!(err, EnqueueError::PostureHeld(_)) {
                        // The shared owner is fed from the throttle-poller
                        // thread (the block pump), NOT this host thread — a
                        // cordon can onset between the check and the
                        // enqueue. Hold, never drop, never abort (§10): the
                        // gate handed the unit BACK (`try_enqueue`), so it
                        // waits in the backlog and re-queues on the next
                        // pump. (For Solver this arm is dead — the proof
                        // above; its presence is the unified hand-back
                        // seam, which the pre-fold solve loop LACKED: the
                        // same input aborted the process.)
                        self.backlog.push_back(unit);
                    } else {
                        // v1-active, non-merge units of this host's role
                        // cannot hit RoleNotActive / MergeNeverQueued, and
                        // QueueFull cannot fire behind the exact same-thread
                        // capacity check. Any such error is a broken
                        // invariant, not a drop.
                        self.discipline.enqueue_refused(&err.to_string());
                    }
                }
            }
            HostMsg::SeatPanicked { seat } => {
                // The failure first, the slot after: a panicked unit is retired
                // through the drain edges (T7 → T8), NEVER the completion row —
                // the slot must not report a unit that never finished as done,
                // nor inherit the warm pin a completed one would.
                self.panics.record();
                op_warn!(
                    domain = solver,
                    seat,
                    retired = self.panics.panicked(),
                    "a seat's unit panicked — the slot is retired as a FAILURE, not completed"
                );
                if let Err(err) = self
                    .host
                    .shed(seat)
                    .and_then(|()| self.host.drain_done(seat))
                {
                    self.discipline.completion_refused(&err.to_string());
                }
                if let Some(mirror) = self.mirror {
                    mirror.store(self.host.queue_len(self.role), Ordering::Relaxed);
                }
            }
            HostMsg::SeatDone { seat } => {
                if let Err(err) = self.host.complete(seat) {
                    // Completion applies the slot's own T-row (T5 pooled →
                    // idle / T3 Solver → warm re-pin) — keyed off the slot
                    // FSM state, so ONE shape serves all three hosts.
                    self.discipline.completion_refused(&err.to_string());
                }
                if let Some(mirror) = self.mirror {
                    mirror.store(self.host.queue_len(self.role), Ordering::Relaxed);
                }
            }
            // T3: an untrusted posture hint. No value is read — the pump
            // that follows re-reads the live owner.
            HostMsg::PostureEdge => {}
        }
    }
    /// The one precedence grant loop pass (worker-fleet.md §4): backlog first,
    /// then dispatch grants onto the seats. Grants apply T2 (start) at
    /// grant time — the seat-model delivery IS the claim — and completion
    /// arrives via [`HostMsg::SeatDone`].
    pub(crate) fn pump(&mut self) {
        // The faulted posture FIRST: the sticky lane-death latch means no
        // admit can ever arrive, so held work is resolved terminally. This
        // returns BEFORE the no-progress guard — resolving under the latch is
        // not a stalled pass, so a faulted host never accrues toward K.
        if self.faulted() {
            self.resolve_fault();
            return;
        }
        // T4: snapshot the pre-pass shape for the no-progress guard. The
        // input is the TYPED hold — "nothing to do", "deliberately held" and
        // "starved" are different facts, and only the last may accrue: a
        // cordon actually engaged for this role, or a busy host, is a wait, so
        // classifying it as held work would abort a healthy host exactly K
        // backstop passes into the wait. The cordon is passed as the live
        // posture fact, never inferred from the verdict, so a posture hold
        // with no cordon is the starvation it is. The arm the hold sat under
        // rides along for the fault's wording.
        let backlog_before = self.backlog.len();
        let hold = PassHold::classify(
            self.backlog.is_empty(),
            admission(self.admission_inputs()),
            self.seats_busy(),
            self.cordon_holds_role(),
        );
        // Backlog drains FIRST (FIFO across the loud-overflow seam). A
        // backed backlog that cannot enqueue (the cordon hold of Deferrable
        // intake, or a full per-role queue) parks here until the next host
        // message — the awaiting callers already submitted, and retrying on
        // every wake matches the legacy worker semantics (work waits, never
        // drops). Every unit in this host's backlog carries the host's role
        // by construction (the submit seams stamp it), so the role check is
        // the host's own role.
        while self.progress() == ProgressState::Backed {
            // The per-pop guard re-reads the WHOLE admission tuple live
            // (no mirrors): the cap and the posture consult (Solver:
            // provably constant-true — the struct doc's proof; the term
            // exists so nobody re-adds a Solver cordon gate by hand).
            if !admission(self.admission_inputs()).admits() {
                break;
            }
            let Some(unit) = self.backlog.pop_front() else {
                break;
            };
            if let Err((err, unit)) = self.host.try_enqueue(unit) {
                if matches!(err, EnqueueError::PostureHeld(_)) {
                    // The shared owner is fed from the throttle-poller
                    // thread — a cordon can onset between the check and the
                    // enqueue. The gate handed the unit BACK
                    // (`try_enqueue`): the head goes back (FIFO order
                    // preserved) and the drain parks until the next host
                    // message — hold, never drop, never abort (§10).
                    self.backlog.push_front(unit);
                    break;
                }
                self.discipline.fail("backlog drain", &err.to_string());
            }
        }
        let mut granted = 0usize;
        loop {
            let grants = self.host.dispatch();
            if grants.is_empty() {
                break;
            }
            for (grant, unit) in grants {
                // Row #6, loud on ALL THREE hosts: this host
                // only enqueues its own role's units, so every grant must
                // be one of its contracted kinds. Anything else is a broken
                // host contract, not a drop. (The solve host GAINED this
                // check — pre-fold a foreign grant reached it only to die
                // by the `seats.get` indexing accident, or — under
                // Nominal — to be silently SEATED on a Solver seat.)
                if !self.grants.admits(grant.kind) {
                    self.discipline.foreign_grant(grant.kind);
                }
                if let Err(err) = self.host.start(grant.slot, &unit) {
                    self.discipline.fail("grant start (T2)", &err.to_string());
                }
                if let Err(refusal) = self.sink.deliver(self.host, grant, unit) {
                    // The seat model cannot host a unit the FSM admitted: a
                    // broken host contract, never a drop — the ONE loud funnel.
                    self.discipline.fail("dispatch grant", &refusal.to_string());
                }
                granted += 1;
            }
        }
        let progressed = granted > 0 || self.backlog.len() < backlog_before;
        self.publish_backlog();
        if let NoProgressStep::Tipping { consecutive, hold } =
            self.no_progress.step(hold, progressed)
        {
            self.discipline.fail(
                "no progress (T4)",
                &format!(
                    "held work sat under admission={} for {consecutive} consecutive pump passes with no progress (K = {}): the backlog cannot move and would park forever",
                    hold.label(),
                    self.no_progress.limit()
                ),
            );
        }
    }
}

#[cfg(test)]
use super::admission::{intake_no_progress_ticks, Admission};

#[cfg(test)]
#[expect(clippy::expect_used, clippy::panic)]
mod tests {
    // -----------------------------------------------------------------------
    // The cross-host property suite. The unified HostPump is driven
    // DIRECTLY in both parameterizations (the dispatcher::harness precedent —
    // the core is exercised by a deterministic script, not by production
    // callers), with the seat-model artifacts (seat counts, keyed-pin chain,
    // mailbox routing, arena ids) normalized away by a recording sink.
    // -----------------------------------------------------------------------
    use super::{
        admission, intake_no_progress_ticks, Admission, AdmissionInputs, FaultResolution,
        GrantContract, HostDiscipline, HostMsg, HostPump, NoProgressGuard, NoProgressStep,
        PassHold, ProgressState, SeatPanicCensus, SeatSink,
    };
    use crate::arb_engine::fleet_intake::IntakeFault;
    use crate::arb_engine::fleet_solve_executor::SOLVE_BIN_KEY_BASE;
    use crate::arb_engine::seat_host::pump::SeatRefusal;
    use degenbot_workers::budget::BudgetOverrides;
    use degenbot_workers::dispatcher::{FleetBoot, FleetHost, Grant, GrantKind, Unit};
    use degenbot_workers::posture::{
        CordonCause, FleetPosture, PostureOwner, PosturePolicy, ThrottleSample,
    };
    use degenbot_workers::role::WorkerRole;
    use proptest::prelude::*;

    fn claim(role: WorkerRole, key: Option<u64>) -> degenbot_workers::slot::PinClaim {
        degenbot_workers::slot::PinClaim::new(role, key).expect("valid test pin claim")
    }
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;
    /// A FRESH hermetic posture owner (leaked to 'static): every test boot
    /// gets its own owner, never the process global.
    /// Per-file hermeticity stays per-file (the kill list): this
    /// suite owns its helper and does not couple the other test binaries.
    fn hermetic_owner() -> &'static PostureOwner {
        std::boxed::Box::leak(std::boxed::Box::new(PostureOwner::new(
            PosturePolicy::doc_defaults(),
        )))
    }
    /// Force the shared owner Cordoned (the event-burst trigger the
    /// dispatcher fixtures use).
    fn force_cordoned(owner: &'static PostureOwner) {
        owner.feed_throttle(
            0,
            ThrottleSample {
                events: 3,
                throttled_usec: 0,
                elapsed_usec: 100_000,
            },
            crate::arb_engine::fleet_wake::no_hosts_to_wake,
        );
        assert!(owner.current().is_cordoned());
    }
    /// Feed the full clean hysteresis (10 s of virtual clean ticks since
    /// the dirty sample at now = 0) — the lift.
    fn lift_cordon(owner: &'static PostureOwner) {
        let mut now = 1_000;
        loop {
            owner.feed_throttle(
                now,
                ThrottleSample {
                    events: 0,
                    throttled_usec: 0,
                    elapsed_usec: 1_000,
                },
                crate::arb_engine::fleet_wake::no_hosts_to_wake,
            );
            if owner.current() == FleetPosture::Nominal {
                break;
            }
            now += 1_000;
            assert!(now <= 60_000, "the cordon never lifted");
        }
    }
    /// The hermetic fleet boot shared by the driven host and the real-thread
    /// backstop test (T2).
    fn hermetic_fleet_boot(owner: &'static PostureOwner) -> FleetBoot {
        FleetBoot {
            profile: degenbot_config::FleetProfile::Auto,
            quota_cpus: 8.0,
            overrides: BudgetOverrides::default(),
            posture: PosturePolicy::doc_defaults(),
            owner: Some(owner),
        }
    }
    /// The recorded outcome of a driven pass — seat-model artifacts
    /// (`SeatJob` shapes, mailbox routing, arena ids, seat-thread identity)
    /// normalized away to what the cross-host property asserts: WHICH unit
    /// got seated WHERE, and which contract denial fired.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Outcome {
        /// A granted unit reached a seat (unit id, granted slot).
        Seated { unit: u64, slot: u64 },
        /// The row-#6 grant-kind denial fired (recorded, not aborted).
        ForeignGrant(GrantKind),
        /// T4: the no-progress loud fail fired (recorded, then panicked so
        /// the drive can catch it — production aborts the process).
        NoProgressAbort,
    }
    /// One shared recorder behind the sink + the discipline.
    struct Recorder {
        outcomes: parking_lot::Mutex<Vec<Outcome>>,
    }
    impl Recorder {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                outcomes: parking_lot::Mutex::new(Vec::new()),
            })
        }
        fn record(&self, outcome: Outcome) {
            self.outcomes.lock().push(outcome);
        }
        fn snapshot(&self) -> Vec<Outcome> {
            self.outcomes.lock().clone()
        }
    }
    /// Recording sink: grants land here instead of real seats (the seat
    /// models themselves are pinned by the executors' own suites — the
    /// property normalizes them away).
    struct RecordingSink {
        recorder: Arc<Recorder>,
    }
    impl SeatSink for RecordingSink {
        fn deliver(
            &self,
            _host: &mut FleetHost,
            grant: Grant,
            _unit: Unit,
        ) -> Result<(), SeatRefusal> {
            self.recorder.record(Outcome::Seated {
                unit: grant.unit,
                slot: grant.slot,
            });
            Ok(())
        }
    }
    /// Recording discipline: the row-#6 denial becomes DATA (the
    /// `VerdictRecorder` idiom — never a real process abort under test);
    /// any other failure is an unexpected shape and panics loudly.
    struct RecordingDiscipline {
        recorder: Arc<Recorder>,
    }
    impl HostDiscipline for RecordingDiscipline {
        fn fail(&self, context: &str, err: &str) -> ! {
            self.recorder.record(Outcome::NoProgressAbort);
            panic!("host failure recorded at {context}: {err}")
        }
        fn enqueue_refused(&self, err: &str) -> ! {
            panic!("unexpected enqueue refusal: {err}")
        }
        fn completion_refused(&self, err: &str) -> ! {
            panic!("unexpected completion refusal: {err}")
        }
        fn foreign_grant(&self, kind: GrantKind) -> ! {
            self.recorder.record(Outcome::ForeignGrant(kind));
            panic!("Row-#6 denial recorded: {kind:?}");
        }
    }
    /// The two host kinds the property drives (the parameterization IS the
    /// fold map).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum HostKind {
        /// The pooled pair's registration arm: `PoolStateUpdater` (Deferrable
        /// the cordon hold is reachable), one grant kind, no
        /// receipt mirror (the fire-and-forget port).
        Pooled,
        /// The solve host: `Solver` (`CordonClass::Never`), the pin-pair
        /// grant contract, the receipt mirror present.
        Solve,
    }
    /// One driven host: a REAL hermetic `FleetHost` behind the unified
    /// `HostPump`, driven by direct `HostMsg` sequences — no seat threads,
    /// fully deterministic; the sink records the grants.
    struct DrivenHost {
        kind: HostKind,
        host: FleetHost,
        backlog: VecDeque<Unit>,
        sink: RecordingSink,
        discipline: RecordingDiscipline,
        recorder: Arc<Recorder>,
        mirror: Option<Arc<AtomicUsize>>,
        cursor: usize,
        in_flight: VecDeque<u64>,
        unit_seq: u64,
        /// T4: the persistent no-progress guard (a real drive reuses ONE
        /// guard across passes, mirroring production).
        guard: NoProgressGuard,
        /// The fault watch this driven host publishes its cause to (leaked
        /// to 'static — hermetic per test); `None` for the unwatched
        /// sim/solve shape, which can never latch a fault.
        fault: Option<&'static crate::arb_engine::fleet_intake::IntakeFaultWatch>,
        /// The host's durable fault resolution — the value one real host
        /// thread holds across every pump pass.
        resolution: FaultResolution,
        /// The host's durable seat-panic census (same lifetime as above).
        panics: SeatPanicCensus,
        /// T2: the recv-timeout backstop used by a real-thread drive.
        backstop: Duration,
    }
    impl DrivenHost {
        fn boot(kind: HostKind) -> Self {
            Self::boot_with(kind, hermetic_owner())
        }
        fn boot_with(kind: HostKind, owner: &'static PostureOwner) -> Self {
            Self::boot_inner(kind, owner, true)
        }
        /// The unwatched shape (sim/solve): no fault watch, so no latch.
        fn boot_unwatched(kind: HostKind, owner: &'static PostureOwner) -> Self {
            Self::boot_inner(kind, owner, false)
        }
        /// A fresh watch leaked to 'static (hermetic per test).
        fn leaked_watch() -> &'static crate::arb_engine::fleet_intake::IntakeFaultWatch {
            std::boxed::Box::leak(std::boxed::Box::new(
                crate::arb_engine::fleet_intake::IntakeFaultWatch::new(),
            ))
        }
        fn boot_inner(kind: HostKind, owner: &'static PostureOwner, watched: bool) -> Self {
            let host = FleetHost::boot(hermetic_fleet_boot(owner)).expect("hermetic fleet boot");
            let recorder = Recorder::new();
            let mirror = match kind {
                HostKind::Pooled => None,
                HostKind::Solve => Some(Arc::new(AtomicUsize::new(0))),
            };
            Self {
                kind,
                host,
                backlog: VecDeque::new(),
                sink: RecordingSink {
                    recorder: Arc::clone(&recorder),
                },
                discipline: RecordingDiscipline {
                    recorder: Arc::clone(&recorder),
                },
                recorder,
                mirror,
                cursor: 0,
                in_flight: VecDeque::new(),
                unit_seq: 0,
                guard: NoProgressGuard::new(intake_no_progress_ticks()),
                fault: watched.then(Self::leaked_watch),
                resolution: FaultResolution::new(watched),
                panics: SeatPanicCensus::new(),
                backstop: Duration::from_millis(50),
            }
        }
        fn role(&self) -> WorkerRole {
            match self.kind {
                HostKind::Pooled => WorkerRole::PoolStateUpdater,
                HostKind::Solve => WorkerRole::Solver,
            }
        }
        /// The role's next unit (pooled: no key; solve: the ONE bin key —
        /// the single-key chain keeps the drive deterministic: a hot key
        /// waits for its own seat's T6 continuation, so grants are
        /// strictly ordered).
        fn next_unit(&mut self) -> Unit {
            self.next_unit_keyed(Some(SOLVE_BIN_KEY_BASE))
        }
        /// The role's next unit with an EXPLICIT solve pin key (the Q3.4
        /// drive pins TWO seats so the role queue dips below cap while the
        /// backlog is still non-empty — the honest-mirror window).
        fn next_unit_keyed(&mut self, solve_key: Option<u64>) -> Unit {
            self.unit_seq += 1;
            let key = match self.kind {
                HostKind::Pooled => None,
                HostKind::Solve => solve_key,
            };
            let claim = claim(self.role(), key);
            Unit::new(self.unit_seq, claim, false, Box::new(|_ctx| {}))
        }
        fn pump_handle(&mut self) -> HostPump<'_> {
            // Read the copy fields BEFORE the mutable borrows (disjoint
            // field borrows read fine, but the role() method call would
            // re-borrow all of self).
            let role = self.role();
            let grants = match self.kind {
                HostKind::Pooled => GrantContract::Single(GrantKind::PoolStateUpdate),
                HostKind::Solve => GrantContract::SolverPins,
            };
            HostPump {
                host: &mut self.host,
                backlog: &mut self.backlog,
                role,
                grants,
                sink: &self.sink,
                mirror: self.mirror.as_deref(),
                discipline: &self.discipline,
                backstop: self.backstop,
                no_progress: &mut self.guard,
                fault: self.fault,
                resolution: &mut self.resolution,
                panics: &mut self.panics,
                #[cfg(test)]
                ticks: None,
            }
        }
        /// The seat failures this host has retired (the panic census).
        fn panicked(&self) -> usize {
            self.panics.panicked()
        }
        /// Apply one host message + run one grant pass (the `run()` loop's
        /// per-message shape, driven directly).
        fn apply_and_pump(&mut self, msg: HostMsg) {
            let mut pump = self.pump_handle();
            pump.apply_host_msg(msg);
            pump.pump();
        }
        /// Like `Self::apply_and_pump`, but the row-#6 denial (a recorded,
        /// deliberate panic under the recording discipline) is caught —
        /// the discipline makes the loud abort DATA for the property;
        /// production uses the real process abort.
        fn apply_and_pump_catching_denial(&mut self, msg: HostMsg) {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                self.apply_and_pump(msg);
            }));
            let _ = result;
        }
        /// Absorb newly recorded grants into the in-flight queue (the
        /// slots awaiting their `SeatDone` message).
        fn absorb_new_grants(&mut self) {
            let snap = self.recorder.snapshot();
            while self.cursor < snap.len() {
                if let Outcome::Seated { slot, .. } = snap[self.cursor] {
                    self.in_flight.push_back(slot);
                }
                self.cursor += 1;
            }
        }
        /// Complete the oldest in-flight grant (one `SeatDone` message +
        /// pass — what a real seat thread does).
        fn complete_oldest_in_flight(&mut self) {
            self.absorb_new_grants();
            let slot = self
                .in_flight
                .pop_front()
                .expect("an in-flight grant to complete");
            self.apply_and_pump(HostMsg::SeatDone { seat: slot });
        }
        /// `SeatDone` choreography: complete outstanding grants, one message
        /// + pass at a time, until want units are seated.
        fn drain_until_seated(&mut self, want: usize) {
            loop {
                self.absorb_new_grants();
                if self.seated_units().len() >= want {
                    break;
                }
                let slot = self
                    .in_flight
                    .pop_front()
                    .expect("an in-flight grant to complete — the drive must have granted first");
                self.apply_and_pump(HostMsg::SeatDone { seat: slot });
            }
            self.absorb_new_grants();
        }
        /// Complete EVERY outstanding grant (the drive runs the host to
        /// quiescence: no unit left running, the final stamp reads the
        /// empty role queue).
        fn run_to_quiescence(&mut self) {
            loop {
                self.absorb_new_grants();
                if self.in_flight.is_empty() {
                    break;
                }
                self.complete_oldest_in_flight();
            }
            self.absorb_new_grants();
        }
        fn seated_units(&self) -> Vec<u64> {
            self.recorder
                .snapshot()
                .iter()
                .filter_map(|outcome| match outcome {
                    Outcome::Seated { unit, .. } => Some(*unit),
                    Outcome::ForeignGrant(_) | Outcome::NoProgressAbort => None,
                })
                .collect()
        }
        /// The cause this host published, if any.
        fn fault(&self) -> Option<IntakeFault> {
            self.fault
                .and_then(crate::arb_engine::fleet_intake::IntakeFaultWatch::snapshot)
        }
        /// The units this host has resolved under the sticky latch.
        fn resolved(&self) -> usize {
            self.resolution.resolved()
        }
        /// Whether this host holds the fault latch.
        fn latched(&self) -> bool {
            self.resolution.latched()
        }
    }
    /// THE cross-host property: drive IDENTICAL unit sequences
    /// into both host kinds and assert IDENTICAL backlog ORDER outcomes —
    /// every unit seated exactly once, in SUBMISSION order (the §10
    /// spill-to-backlog + drain-first FIFO), with the backlog empty at the
    /// end. Seat-model artifacts (when the spill begins, seat counts,
    /// keyed-pin chaining) are normalized away; the queue-cap geometry is
    /// the one legitimate host-kind difference the catalog preserves.
    #[test]
    fn cross_host_identical_unit_sequences_yield_identical_backlog_order() {
        for kind in [HostKind::Pooled, HostKind::Solve] {
            let mut driven = DrivenHost::boot(kind);
            // cap + 2 with seats left busy: the queue fills to the role
            // cap, the last units spill to the unbounded backlog, and the
            // drain-first pump must reorder NOTHING (the same N = cap + 7
            // units into both kinds — the SAME sequence shape, both spill).
            let n = driven.host.queue_cap(driven.role()) + 7;
            for _ in 0..n {
                let unit = driven.next_unit();
                driven.apply_and_pump(HostMsg::Enqueue(unit));
            }
            driven.drain_until_seated(n);
            driven.run_to_quiescence();
            let want: Vec<u64> = (1..=n as u64).collect();
            assert_eq!(
                driven.seated_units(),
                want,
                "{kind:?}: the backlog ORDER outcome must be the submission order                  (the spill never reorders, the drain-first pump is FIFO)"
            );
            assert!(
                driven.backlog.is_empty(),
                "{kind:?}: the backlog must drain empty (never dropped, §10)"
            );
            if let Some(mirror) = &driven.mirror {
                assert_eq!(
                    mirror.load(Ordering::Relaxed),
                    0,
                    "{kind:?}: at rest the role queue is empty and the stamp says so"
                );
            }
        }
    }
    /// Q3.3 (the `push_front` head-preservation pin): hold three pooled
    /// units under a forced cordon (forced BEFORE any unit is in flight —
    /// a cordon onset SHEDS running Deferrable units to Draining (T7),
    /// whose completion rides T8, not the T5 `SeatDone` arm), lift, and
    /// wake the host with ONE message — the held three drain in
    /// SUBMISSION order (the backlog head order survived the hold; the
    /// drain re-queues FIFO).
    #[test]
    fn held_backlog_requeues_fifo_after_the_cordon_lifts() {
        let owner = hermetic_owner();
        let mut driven = DrivenHost::boot_with(HostKind::Pooled, owner);
        // Force the shared owner Cordoned first — Deferrable intake HOLDS.
        force_cordoned(owner);
        for _ in 0..3 {
            let unit = driven.next_unit();
            driven.apply_and_pump(HostMsg::Enqueue(unit));
        }
        assert!(
            driven.seated_units().is_empty(),
            "the cordon HOLDS Deferrable intake — nothing granted"
        );
        assert_eq!(
            driven.backlog.len(),
            3,
            "the held units wait in the unbounded backlog, never dropped"
        );
        // Lift, then wake the parked backlog with ONE submission message.
        lift_cordon(owner);
        let unit = driven.next_unit();
        driven.apply_and_pump(HostMsg::Enqueue(unit));
        driven.run_to_quiescence();
        let seated = driven.seated_units();
        assert_eq!(seated.len(), 4, "all four units seated — nothing dropped");
        let held: Vec<u64> = seated.iter().filter(|u| **u <= 3).copied().collect();
        assert_eq!(
            held,
            vec![1, 2, 3],
            "the held units drain in submission order after the lift              (FIFO head order preserved: 1 before 2 before 3)"
        );
        assert!(
            driven.backlog.is_empty(),
            "the backlog drained empty (never dropped, §10)"
        );
    }
    /// THE posture-consult unification, behavior-pinned (catalog row #1
    /// dissolved): the SAME input — one unit submitted under a FORCED
    /// CORDON — into both host kinds. The unified shape consults posture
    /// unconditionally; the outcomes differ ONLY by the role's own cordon
    /// class, never by host-kind code: the Deferrable registration host
    /// HOLDS intake in the backlog, while the solve host ADMITS
    /// and grants under the cordon — the consult is provably
    /// constant-true for `CordonClass::Never`, so the unconditional consult
    /// is behavior-EXACT for solve).
    #[test]
    fn cross_host_cordon_holds_the_deferrable_host_and_never_the_solver_host() {
        // Pooled (registration): held.
        let owner = hermetic_owner();
        let mut pooled = DrivenHost::boot_with(HostKind::Pooled, owner);
        force_cordoned(owner);
        let unit = pooled.next_unit();
        pooled.apply_and_pump(HostMsg::Enqueue(unit));
        assert!(
            pooled.seated_units().is_empty(),
            "Deferrable intake is HELD under cordon"
        );
        assert_eq!(
            pooled.backlog.len(),
            1,
            "held = the unbounded backlog, never a drop"
        );
        // Solve: admitted + granted under the SAME cordon.
        let owner = hermetic_owner();
        let mut solve = DrivenHost::boot_with(HostKind::Solve, owner);
        force_cordoned(owner);
        let unit = solve.next_unit();
        solve.apply_and_pump(HostMsg::Enqueue(unit));
        assert_eq!(
            solve.seated_units(),
            vec![1],
            "Solver intake is posture-INVARIANT (CordonClass::Never): the              unified consult admits and grants under the same cordon"
        );
        assert!(
            solve.backlog.is_empty(),
            "the consult never holds a Solver unit"
        );
    }
    /// THE rows-#2 + #6 dissolution, made observable cross-host: a
    /// foreign-role unit reaching each host's pump under a forced cordon.
    /// Pre-fold, the solve host ABORTED THE PROCESS on this exact input
    /// (the red: no `try_enqueue` hand-back arm — the pooled host
    /// held the identical input) and, under Nominal, silently SEATED a
    /// foreign grant via the seats.get indexing accident. The unified
    /// shape: BOTH hosts hold the unit in the backlog during the cordon
    /// (never dropped, §10) and BOTH deny the foreign grant at dispatch
    /// (recorded here, aborted in prod) — the unit is NEVER seated.
    #[test]
    fn cross_host_foreign_unit_is_held_never_dropped_and_denied_at_grant_on_both_hosts() {
        // Solve host + a Deferrable registration unit, cordoned.
        let owner = hermetic_owner();
        let mut solve = DrivenHost::boot_with(HostKind::Solve, owner);
        force_cordoned(owner);
        let foreign = Unit::new(
            9_001,
            claim(WorkerRole::PoolStateUpdater, None),
            false,
            Box::new(|_ctx| {}),
        );
        solve.apply_and_pump(HostMsg::Enqueue(foreign));
        assert!(
            !solve.backlog.is_empty(),
            "solve: the foreign Deferrable unit is HELD by the unified              try_enqueue hand-back (pre-fold: process abort — the row-#2 red)"
        );
        assert!(
            solve.recorder.snapshot().is_empty(),
            "nothing seated while held"
        );
        // Lift, then wake the drain with a legal Solver unit: the backlog
        // head (the foreign unit) re-queues into the PoolStateUpdater
        // queue, dispatch grants it — and the unified SolverPins contract
        // DENIES it loudly (recorded), before it could reach any seat.
        lift_cordon(owner);
        let unit = solve.next_unit();
        solve.apply_and_pump_catching_denial(HostMsg::Enqueue(unit));
        let outcomes = solve.recorder.snapshot();
        assert!(
            matches!(
                outcomes.last(),
                Some(Outcome::ForeignGrant(GrantKind::PoolStateUpdate))
            ),
            "solve: the foreign grant is denied loudly at dispatch (row #6): {outcomes:?}"
        );
        assert!(
            !outcomes
                .iter()
                .any(|o| matches!(o, Outcome::Seated { unit: 9_001, .. })),
            "the foreign unit is NEVER seated — no silent misroute, no seat-map accident"
        );
        // The pooled mirror: a foreign SOLVER unit, cordoned — held by the
        // host-role consult, denied at grant by the Single(PoolStateUpdate)
        // contract. IDENTICAL visible outcome: held, never dropped, never
        // seated.
        let owner = hermetic_owner();
        let mut pooled = DrivenHost::boot_with(HostKind::Pooled, owner);
        force_cordoned(owner);
        let foreign = Unit::new(
            9_002,
            // A bin claim: Solver leases are PINNED-key, so the drive reaches
            // the grant to pin the row-#6 denial.
            claim(WorkerRole::Solver, Some(SOLVE_BIN_KEY_BASE)),
            false,
            Box::new(|_ctx| {}),
        );
        pooled.apply_and_pump(HostMsg::Enqueue(foreign));
        assert!(
            !pooled.backlog.is_empty(),
            "pooled: the foreign unit is HELD under the cordon (the host-role consult)"
        );
        lift_cordon(owner);
        let unit = pooled.next_unit();
        pooled.apply_and_pump_catching_denial(HostMsg::Enqueue(unit));
        let outcomes = pooled.recorder.snapshot();
        assert!(
            matches!(
                outcomes.last(),
                Some(Outcome::ForeignGrant(GrantKind::NewPinClaim))
            ),
            "pooled: the foreign grant is denied loudly at dispatch (row #6): {outcomes:?}"
        );
        assert!(
            !outcomes
                .iter()
                .any(|o| matches!(o, Outcome::Seated { unit: 9_002, .. })),
            "the foreign unit is NEVER seated on the pooled host either"
        );
    }
    /// Q3.4 (the honest mirror): the receipt bit tracks the
    /// BOUNDED role-queue stamp — NOT the backlog depth. After the spill
    /// the mirror equals the cap (bit TRUE: the queue WAS at cap); after
    /// the next `SeatDone` stamp the mirror reads the DRAINED queue (bit
    /// FALSE) while the backlog is still NON-EMPTY — the advisory-lag
    /// semantics `SubmitReceipt` documents, pinned so the corrected comment
    /// cannot rot back into "the backlog mirror".
    #[test]
    fn receipt_bit_tracks_the_role_queue_stamp_not_backlog_depth() {
        let mut solve = DrivenHost::boot(HostKind::Solve);
        let cap = solve.host.queue_cap(WorkerRole::Solver);
        let key_a = Some(SOLVE_BIN_KEY_BASE);
        let key_b = Some(SOLVE_BIN_KEY_BASE + 1);
        // Two bin keys: the first two units pin two seats, so the role
        // queue DIPS BELOW cap while the backlog still holds units — the
        // honest-mirror window (a single-key chain would keep refilling
        // the queue to cap on every drain pass).
        let unit = solve.next_unit_keyed(key_a);
        solve.apply_and_pump(HostMsg::Enqueue(unit));
        let unit = solve.next_unit_keyed(key_b);
        solve.apply_and_pump(HostMsg::Enqueue(unit));
        // Fill the queue to the cap, then spill two.
        let mut flip = false;
        let n = cap + 4;
        for _ in 2..n {
            let unit = solve.next_unit_keyed(if flip { key_b } else { key_a });
            flip = !flip;
            solve.apply_and_pump(HostMsg::Enqueue(unit));
        }
        let mirror = Arc::clone(
            solve
                .mirror
                .as_ref()
                .expect("the solve host carries the receipt mirror"),
        );
        let spilled = mirror.load(Ordering::Relaxed);
        assert_eq!(
            spilled, cap,
            "the spill stamps the BOUNDED role-queue length at the stamp (= cap),              not the backlog size"
        );
        // Complete the two in-flight pins: the first SeatDone stamps the
        // FULL queue; the drain-first pump then grants from the queue
        // faster than the 2-deep backlog can refill it — the SECOND
        // SeatDone stamps a SUB-CAP queue while the backlog still holds
        // units: the bit goes FALSE with a non-empty backlog — it does
        // NOT track backlog depth.
        solve.complete_oldest_in_flight();
        solve.complete_oldest_in_flight();
        let after = mirror.load(Ordering::Relaxed);
        assert!(
            after < cap,
            "the stamp follows the role queue ({after} < cap), not the backlog"
        );
        assert!(
            !solve.backlog.is_empty(),
            "the backlog still holds units while the bit reads FALSE — the stamp              is the role-queue length, an advisory lagging flag"
        );
        // Full drain to quiescence: the final SeatDone stamp reads the
        // empty queue.
        solve.drain_until_seated(n);
        solve.run_to_quiescence();
        assert_eq!(
            mirror.load(Ordering::Relaxed),
            0,
            "at rest the role queue is empty and the stamp says so"
        );
    }
    /// T1: the admission predicate's total truth table — every reachable
    /// (occupancy × cap × posture) combination maps to exactly one
    /// [`Admission`] value. The predicate reads the tuple alone, so the
    /// tuple is constructible here with no live host.
    #[test]
    fn admission_predicate_truth_table() {
        let cases = [
            (0usize, 4usize, true, Admission::Admit),
            (3, 4, true, Admission::Admit),
            (4, 4, true, Admission::WaitCap),
            (5, 4, true, Admission::WaitCap),
            (0, 4, false, Admission::WaitPosture),
            (3, 4, false, Admission::WaitPosture),
            (4, 4, false, Admission::WaitBoth),
            (0, 0, true, Admission::WaitCap),
            (0, 0, false, Admission::WaitBoth),
        ];
        for (queue_len, queue_cap, posture_admits, want) in cases {
            let inputs = AdmissionInputs {
                queue_len,
                queue_cap,
                posture_admits,
            };
            assert_eq!(
                admission(inputs),
                want,
                "admission(len={queue_len}, cap={queue_cap}, admits={posture_admits})"
            );
            // Totality + purity: identical inputs, identical output.
            assert_eq!(admission(inputs), admission(inputs));
        }
    }
    /// T1: `admits()` is the `Admit` arm and nothing else — the single gate.
    #[test]
    fn admission_admits_only_on_the_admit_arm() {
        assert!(Admission::Admit.admits());
        for denied in [
            Admission::WaitCap,
            Admission::WaitPosture,
            Admission::WaitBoth,
        ] {
            assert!(!denied.admits(), "{denied:?} must not admit");
        }
    }
    /// T1: the progress vocabulary is `Backed` iff the backlog is
    /// non-empty; the drain loop keys on it.
    #[test]
    fn progress_state_is_backed_iff_the_backlog_is_non_empty() {
        let owner = hermetic_owner();
        let mut driven = DrivenHost::boot_with(HostKind::Pooled, owner);
        force_cordoned(owner);
        assert_eq!(
            driven.pump_handle().progress(),
            ProgressState::Idle,
            "an empty backlog is Idle"
        );
        let unit = driven.next_unit();
        driven.apply_and_pump(HostMsg::Enqueue(unit));
        assert_eq!(
            driven.pump_handle().progress(),
            ProgressState::Backed,
            "a held unit is Backed"
        );
        lift_cordon(owner);
        let unit = driven.next_unit();
        driven.apply_and_pump(HostMsg::Enqueue(unit));
        driven.run_to_quiescence();
        assert_eq!(
            driven.pump_handle().progress(),
            ProgressState::Idle,
            "a drained backlog is Idle"
        );
    }
    /// T1: the predicate is the ONLY gate on the backlog → role-queue move.
    /// `WaitPosture` holds with room available; `WaitCap` holds when the
    /// bounded queue is full; `Admit` seats.
    #[test]
    fn admission_is_the_only_gate() {
        // WaitPosture: cordoned, room available.
        let owner = hermetic_owner();
        let mut pooled = DrivenHost::boot_with(HostKind::Pooled, owner);
        force_cordoned(owner);
        let unit = pooled.next_unit();
        pooled.apply_and_pump(HostMsg::Enqueue(unit));
        assert_eq!(pooled.seated_units(), [] as [u64; 0]);
        assert_eq!(pooled.backlog.len(), 1, "WaitPosture holds in the backlog");
        // Admit: lift — the held unit plus the next drain.
        lift_cordon(owner);
        let unit = pooled.next_unit();
        pooled.apply_and_pump(HostMsg::Enqueue(unit));
        pooled.run_to_quiescence();
        let mut seated = pooled.seated_units();
        seated.sort_unstable();
        assert_eq!(seated, vec![1, 2], "Admit seats every unit exactly once");
        assert!(pooled.backlog.is_empty());
        // WaitCap: all role-queue seats running, then fill the bounded
        // queue to its cap; the next submission spills to the backlog.
        let owner = hermetic_owner();
        let mut capped = DrivenHost::boot_with(HostKind::Pooled, owner);
        let cap = capped.host.queue_cap(capped.role());
        // Fill until the bounded role queue saturates: with no SeatDone,
        // the free slots take units until none are free, then the queue
        // fills to its cap. (Iteration is bounded well above cap.)
        let mut submitted = 0usize;
        while capped.host.queue_len(capped.role()) < cap {
            let unit = capped.next_unit();
            capped.apply_and_pump(HostMsg::Enqueue(unit));
            submitted += 1;
            assert!(
                submitted <= 4 * cap + 2,
                "the bounded role queue never saturated (cap={cap})"
            );
        }
        assert_eq!(capped.host.queue_len(capped.role()), cap);
        assert!(
            capped.backlog.is_empty(),
            "no spill at exactly the cap — WaitCap begins one past it"
        );
        let unit = capped.next_unit();
        capped.apply_and_pump(HostMsg::Enqueue(unit));
        assert_eq!(
            capped.backlog.len(),
            1,
            "WaitCap spills the overflow to the backlog (never dropped)"
        );
    }
    /// The projection follows the host's own work: an admitted `Enqueue`
    /// grants straight to a seat, so the host reports `Active` (a unit is
    /// in flight, the backlog stays empty) until its `SeatDone` returns the
    /// seat and the host to `Idle`.
    #[test]
    fn projection_follows_admitted_work_from_idle_through_active() {
        let mut driven = DrivenHost::boot(HostKind::Pooled);
        assert_eq!(driven.pump_handle().progress(), ProgressState::Idle);
        let unit = driven.next_unit();
        driven.apply_and_pump(HostMsg::Enqueue(unit));
        assert_eq!(
            driven.pump_handle().progress(),
            ProgressState::Active,
            "the granted unit is in flight on a seat — the host is not idle"
        );
        driven.complete_oldest_in_flight();
        assert_eq!(
            driven.pump_handle().progress(),
            ProgressState::Idle,
            "the completion returns the seat and leaves nothing held"
        );
    }
    /// T1 transition coverage, closed (adversarial-review finding): the two
    /// remaining live pairs are Backed self-loops.
    /// (Backed, held Enqueue): a second hold accumulates in FIFO order and
    /// the state stays Backed. (Backed, SeatDone): a completion with the
    /// bounded queue saturated keeps the host Backed; the single pump pass
    /// evaluates the backlog drain BEFORE the grant frees capacity, so the
    /// backlog is untouched in that pass and the freed slot takes the
    /// queued head. The state must NOT fall back to Idle while units
    /// remain held, and no unit may be lost or double-granted. (A later
    /// pass — or T2's `BackstopTick` — drains the backlog into the freed
    /// capacity.)
    #[test]
    fn backed_enqueue_and_seatdone_are_self_transitions() {
        // (Backed, held Enqueue) -> Backed.
        let owner = hermetic_owner();
        let mut held = DrivenHost::boot_with(HostKind::Pooled, owner);
        force_cordoned(owner);
        let a = held.next_unit();
        held.apply_and_pump(HostMsg::Enqueue(a));
        assert_eq!(held.pump_handle().progress(), ProgressState::Backed);
        assert_eq!(held.backlog.len(), 1);
        let b = held.next_unit();
        held.apply_and_pump(HostMsg::Enqueue(b));
        assert_eq!(
            held.pump_handle().progress(),
            ProgressState::Backed,
            "a second held Enqueue is a Backed self-loop"
        );
        assert_eq!(held.backlog.len(), 2, "the second hold accumulates");
        let held_ids: Vec<u64> = held.backlog.iter().map(|u| u.id).collect();
        assert_eq!(held_ids, vec![1, 2], "FIFO order preserved across holds");
        // (Backed, SeatDone) -> Backed, with conservation. Saturate the
        // bounded role queue (WaitCap) so no SeatDone can empty it, then
        // spill two units to the backlog.
        let mut capped = DrivenHost::boot(HostKind::Pooled);
        let cap = capped.host.queue_cap(capped.role());
        let mut n = 0usize;
        while capped.host.queue_len(capped.role()) < cap {
            let unit = capped.next_unit();
            capped.apply_and_pump(HostMsg::Enqueue(unit));
            n += 1;
            assert!(n <= 4 * cap + 2, "the role queue never saturated");
        }
        assert_eq!(
            capped.pump_handle().progress(),
            ProgressState::Active,
            "a saturated role queue with an empty backlog is Active, not Idle"
        );
        for _ in 0..2 {
            let unit = capped.next_unit();
            capped.apply_and_pump(HostMsg::Enqueue(unit));
        }
        assert_eq!(capped.pump_handle().progress(), ProgressState::Backed);
        assert_eq!(capped.backlog.len(), 2);
        let seated_before = capped.seated_units().len();
        let queued_before = capped.host.queue_len(capped.role());
        capped.complete_oldest_in_flight();
        assert_eq!(
            capped.pump_handle().progress(),
            ProgressState::Backed,
            "a SeatDone under a saturated queue is a Backed self-loop, not Idle"
        );
        assert_eq!(
            capped.backlog.len(),
            2,
            "the backlog is untouched this pass: the drain ran before the grant freed capacity"
        );
        assert_eq!(
            capped.seated_units().len(),
            seated_before + 1,
            "the freed slot granted the queued head exactly once (never dropped)"
        );
        assert_eq!(
            capped.host.queue_len(capped.role()),
            queued_before - 1,
            "the freed queue slot took the queued head, not a backlog unit"
        );
    }
    /// T2 RED-FIRST: the mandatory liveness input. A pooled host with a held
    /// (Backed) backlog under a cordon, driven through the REAL
    /// `HostPump::run` on a thread, must drain within the backstop after the
    /// cordon lifts with ZERO further messages. A `run` blocked in
    /// `rx.recv()` forever is the deadlock this pins (the original
    /// 9,955-path one); the backstop tick re-runs the pump.
    #[test]
    fn backstop_drains_a_held_backlog_when_the_cordon_lifts_with_no_message() {
        let owner = hermetic_owner();
        force_cordoned(owner);
        let recorder = Recorder::new();
        let ticks = Arc::new(AtomicU64::new(0));
        let backstop = Duration::from_millis(50);
        std::thread::scope(|scope| {
            // The channel + backlog live INSIDE the scope body so the
            // sender drops when this body exits (or unwinds). Holding the
            // sender outside would keep the parked child alive and the
            // scope join would block forever, masking any assertion.
            let (tx, rx) = std::sync::mpsc::channel();
            let mut backlog = VecDeque::new();
            let mut host = FleetHost::boot(hermetic_fleet_boot(owner)).expect("hermetic boot");
            let sink = RecordingSink {
                recorder: Arc::clone(&recorder),
            };
            let discipline = RecordingDiscipline {
                recorder: Arc::clone(&recorder),
            };
            let ticks_in = Arc::clone(&ticks);
            scope.spawn(move || {
                HostPump {
                    host: &mut host,
                    backlog: &mut backlog,
                    role: WorkerRole::PoolStateUpdater,
                    grants: GrantContract::Single(GrantKind::PoolStateUpdate),
                    sink: &sink,
                    mirror: None,
                    discipline: &discipline,
                    backstop,
                    no_progress: &mut NoProgressGuard::new(intake_no_progress_ticks()),
                    fault: None,
                    resolution: &mut FaultResolution::new(false),
                    panics: &mut SeatPanicCensus::new(),
                    ticks: Some(&ticks_in),
                }
                .run(rx);
            });
            // Seed one unit under the cordon: it is HELD in the backlog.
            tx.send(HostMsg::Enqueue(Unit::new(
                1,
                claim(WorkerRole::PoolStateUpdater, None),
                false,
                Box::new(|_ctx| {}),
            )))
            .expect("submit");
            // Wait for the host's own backstop tick: it proves the message
            // was processed and the loop is parked on the Backed backlog
            // (still cordoned: nothing may seat).
            let parked_deadline = std::time::Instant::now() + Duration::from_secs(2);
            while ticks.load(Ordering::Relaxed) == 0 {
                assert!(
                    std::time::Instant::now() < parked_deadline,
                    "the host never armed the backstop after processing the held unit"
                );
                std::thread::sleep(Duration::from_millis(1));
            }
            assert!(
                !recorder
                    .snapshot()
                    .iter()
                    .any(|o| matches!(o, Outcome::Seated { .. })),
                "the cordon must HOLD the unit (no seat before the lift)"
            );
            // Lift the cordon WITHOUT any further message.
            lift_cordon(owner);
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            loop {
                if recorder
                    .snapshot()
                    .iter()
                    .any(|o| matches!(o, Outcome::Seated { unit: 1, .. }))
                {
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "the held unit never drained: the parked host did not wake via BackstopTick (RED-FIRST)"
                );
                std::thread::sleep(Duration::from_millis(2));
            }
        });
    }
    /// T2: the backstop tick rate is bounded by TIME, not by message volume.
    /// A cordoned backlog stays Backed while a flood of submissions arrives;
    /// the timeout pumps over a window must be ~window/backstop (independent
    /// of the flood size), nothing may seat before the lift, and the lift
    /// must drain every unit exactly once.
    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "the end-to-end liveness/tick harness is one driven scenario"
    )]
    fn backstop_tick_rate_is_bounded_by_time_not_messages() {
        let owner = hermetic_owner();
        force_cordoned(owner);
        let recorder = Recorder::new();
        let ticks = Arc::new(AtomicU64::new(0));
        let backstop = Duration::from_millis(40);
        std::thread::scope(|scope| {
            let (tx, rx) = std::sync::mpsc::channel();
            let mut backlog = VecDeque::new();
            let mut host = FleetHost::boot(hermetic_fleet_boot(owner)).expect("hermetic boot");
            let sink = RecordingSink {
                recorder: Arc::clone(&recorder),
            };
            let discipline = RecordingDiscipline {
                recorder: Arc::clone(&recorder),
            };
            let ticks_in = Arc::clone(&ticks);
            scope.spawn(move || {
                HostPump {
                    host: &mut host,
                    backlog: &mut backlog,
                    role: WorkerRole::PoolStateUpdater,
                    grants: GrantContract::Single(GrantKind::PoolStateUpdate),
                    sink: &sink,
                    mirror: None,
                    discipline: &discipline,
                    backstop,
                    no_progress: &mut NoProgressGuard::new(usize::MAX),
                    fault: None,
                    resolution: &mut FaultResolution::new(false),
                    panics: &mut SeatPanicCensus::new(),
                    ticks: Some(&ticks_in),
                }
                .run(rx);
            });
            // Flood while cordoned: every submission is a MESSAGE, not a
            // tick, and every unit must be held (none seated). The watchdog is
            // out of the way for this measurement (a held pass legitimately
            // accrues since the held-work restatement, so K would fire long
            // before the tick window closes).
            let n: u64 = 40;
            for id in 1..=n {
                tx.send(HostMsg::Enqueue(Unit::new(
                    id,
                    claim(WorkerRole::PoolStateUpdater, None),
                    false,
                    Box::new(|_ctx| {}),
                )))
                .expect("submit");
            }
            // Wait on the observable tick count itself: three backstop
            // ticks after the flood, with no fixed window or fudge allowance.
            let tick_deadline = std::time::Instant::now() + Duration::from_secs(2);
            while ticks.load(Ordering::Relaxed) < 3 {
                assert!(
                    std::time::Instant::now() < tick_deadline,
                    "the backstop must tick while a backlog is held"
                );
                std::thread::sleep(Duration::from_millis(1));
            }
            let observed = ticks.load(Ordering::Relaxed);
            assert!(
                observed < n,
                "ticks {observed} must stay far below the {n} messages — bounded by time, not message volume"
            );
            assert!(
                !recorder
                    .snapshot()
                    .iter()
                    .any(|o| matches!(o, Outcome::Seated { .. })),
                "all units are held under the cordon (never dropped, never seated)"
            );
            // Lift: the backlog drains — every unit exactly once. The
            // recording sink is not a real seat, so simulate its SeatDone
            // completions to free slot capacity (the ticks also retry).
            lift_cordon(owner);
            let want = usize::try_from(n).unwrap_or(usize::MAX);
            let mut completed: std::collections::HashSet<u64> = std::collections::HashSet::new();
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            loop {
                let grants: Vec<(u64, u64)> = recorder
                    .snapshot()
                    .iter()
                    .filter_map(|o| match o {
                        Outcome::Seated { unit, slot } => Some((*slot, *unit)),
                        Outcome::ForeignGrant(_) | Outcome::NoProgressAbort => None,
                    })
                    .collect();
                let mut seated: Vec<u64> = grants.iter().map(|(_, unit)| *unit).collect();
                seated.sort_unstable();
                seated.dedup();
                for (slot, unit) in &grants {
                    if completed.insert(*unit) {
                        tx.send(HostMsg::SeatDone { seat: *slot })
                            .expect("complete");
                    }
                }
                if seated.len() == want {
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "the held backlog never drained after the lift ({}/{} unique)",
                    seated.len(),
                    want
                );
                std::thread::sleep(Duration::from_millis(2));
            }
            assert_eq!(
                completed.len(),
                want,
                "every held unit was granted and completed exactly once"
            );
        });
    }
    /// T2 transition coverage: the backstop is armed ONLY in Backed. An Idle
    /// host (empty backlog, open channel) must never tick — the
    /// no-busy-spin-parked-empty contract; `(Idle, BackstopTick)` is a
    /// non-transition by construction.
    #[test]
    fn idle_host_does_not_arm_the_backstop() {
        let owner = hermetic_owner();
        let ticks = Arc::new(AtomicU64::new(0));
        let backstop = Duration::from_millis(30);
        std::thread::scope(|scope| {
            // The sender stays alive for the whole window so the host parks
            // in the blocking recv (Idle) rather than observing a close.
            let (_tx, rx) = std::sync::mpsc::channel();
            let mut backlog = VecDeque::new();
            let mut host = FleetHost::boot(hermetic_fleet_boot(owner)).expect("hermetic boot");
            let recorder = Recorder::new();
            let sink = RecordingSink {
                recorder: Arc::clone(&recorder),
            };
            let discipline = RecordingDiscipline {
                recorder: Arc::clone(&recorder),
            };
            let ticks_in = Arc::clone(&ticks);
            scope.spawn(move || {
                HostPump {
                    host: &mut host,
                    backlog: &mut backlog,
                    role: WorkerRole::PoolStateUpdater,
                    grants: GrantContract::Single(GrantKind::PoolStateUpdate),
                    sink: &sink,
                    mirror: None,
                    discipline: &discipline,
                    backstop,
                    no_progress: &mut NoProgressGuard::new(intake_no_progress_ticks()),
                    fault: None,
                    resolution: &mut FaultResolution::new(false),
                    panics: &mut SeatPanicCensus::new(),
                    ticks: Some(&ticks_in),
                }
                .run(rx);
            });
            std::thread::sleep(Duration::from_millis(240));
            assert_eq!(
                ticks.load(Ordering::Relaxed),
                0,
                "an Idle host must not arm the backstop (no busy-spin parked empty)"
            );
        });
    }
    /// T3: an untrusted `PostureEdge` hint wakes a parked backlog far sooner
    /// than a deliberately huge backstop — the hint can only cause an
    /// EARLIER wake, and the pump re-reads the live owner.
    #[test]
    fn posture_edge_wakes_a_parked_backlog_earlier_than_the_backstop() {
        let owner = hermetic_owner();
        force_cordoned(owner);
        let recorder = Recorder::new();
        let backstop = Duration::from_secs(5);
        std::thread::scope(|scope| {
            let (tx, rx) = std::sync::mpsc::channel();
            let mut backlog = VecDeque::new();
            let mut host = FleetHost::boot(hermetic_fleet_boot(owner)).expect("hermetic boot");
            let sink = RecordingSink {
                recorder: Arc::clone(&recorder),
            };
            let discipline = RecordingDiscipline {
                recorder: Arc::clone(&recorder),
            };
            scope.spawn(move || {
                HostPump {
                    host: &mut host,
                    backlog: &mut backlog,
                    role: WorkerRole::PoolStateUpdater,
                    grants: GrantContract::Single(GrantKind::PoolStateUpdate),
                    sink: &sink,
                    mirror: None,
                    discipline: &discipline,
                    backstop,
                    no_progress: &mut NoProgressGuard::new(intake_no_progress_ticks()),
                    fault: None,
                    resolution: &mut FaultResolution::new(false),
                    panics: &mut SeatPanicCensus::new(),
                    ticks: None,
                }
                .run(rx);
            });
            tx.send(HostMsg::Enqueue(Unit::new(
                1,
                claim(WorkerRole::PoolStateUpdater, None),
                false,
                Box::new(|_ctx| {}),
            )))
            .expect("submit");
            std::thread::sleep(Duration::from_millis(50));
            assert!(
                !recorder
                    .snapshot()
                    .iter()
                    .any(|o| matches!(o, Outcome::Seated { .. })),
                "held under the cordon"
            );
            lift_cordon(owner);
            // The only wake in this test: an untrusted hint.
            tx.send(HostMsg::PostureEdge).expect("hint");
            let deadline = std::time::Instant::now() + Duration::from_secs(1);
            loop {
                if recorder
                    .snapshot()
                    .iter()
                    .any(|o| matches!(o, Outcome::Seated { unit: 1, .. }))
                {
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "the PostureEdge hint did not wake the parked backlog (backstop was 5s)"
                );
                std::thread::sleep(Duration::from_millis(2));
            }
        });
    }
    /// T3: a `PostureEdge` on an Idle host changes nothing (no backlog, no
    /// seat, still Idle) — the hint is inert without held work.
    #[test]
    fn posture_edge_is_inert_without_a_backlog() {
        let mut driven = DrivenHost::boot(HostKind::Pooled);
        driven.apply_and_pump(HostMsg::PostureEdge);
        assert_eq!(driven.seated_units(), [] as [u64; 0]);
        assert!(driven.backlog.is_empty());
        assert_eq!(driven.pump_handle().progress(), ProgressState::Idle);
    }
    /// T3: hint spam never duplicates or drops held units. Several hints
    /// while held leave the backlog untouched; after the lift each unit is
    /// granted exactly once.
    #[test]
    fn posture_edge_never_duplicates_or_drops_held_units() {
        let owner = hermetic_owner();
        let mut driven = DrivenHost::boot_with(HostKind::Pooled, owner);
        force_cordoned(owner);
        for _ in 0..2 {
            let unit = driven.next_unit();
            driven.apply_and_pump(HostMsg::Enqueue(unit));
        }
        for _ in 0..5 {
            driven.apply_and_pump(HostMsg::PostureEdge);
        }
        assert_eq!(driven.backlog.len(), 2, "hints are inert while held");
        assert_eq!(driven.seated_units(), [] as [u64; 0]);
        lift_cordon(owner);
        for _ in 0..5 {
            driven.apply_and_pump(HostMsg::PostureEdge);
        }
        driven.run_to_quiescence();
        let mut seated = driven.seated_units();
        seated.sort_unstable();
        assert_eq!(seated, vec![1, 2], "each unit granted exactly once");
        assert!(driven.backlog.is_empty());
    }
    /// T3: the hint is untrusted and never a posture value — a `PostureEdge`
    /// on the solve host is a no-op (posture-invariant admission).
    #[test]
    fn posture_edge_does_not_change_the_solve_host() {
        let owner = hermetic_owner();
        let mut solve = DrivenHost::boot_with(HostKind::Solve, owner);
        force_cordoned(owner);
        let unit = solve.next_unit();
        solve.apply_and_pump(HostMsg::Enqueue(unit));
        // Solve admission is posture-invariant: the unit is seated even
        // with the cordon up, and a PostureEdge neither duplicates nor
        // revokes it (the arm reads no value at all).
        assert_eq!(solve.seated_units(), vec![1]);
        solve.apply_and_pump(HostMsg::PostureEdge);
        assert_eq!(solve.seated_units(), vec![1]);
        assert!(solve.backlog.is_empty());
    }
    /// T4 (pure): the guard tips on exactly the K-th consecutive admitted
    /// no-progress pass, and stays tipped afterwards.
    #[test]
    fn no_progress_guard_tips_only_after_k_consecutive_admitted_passes() {
        let admitted = PassHold::HeldWork(Admission::Admit);
        let mut guard = NoProgressGuard::new(3);
        assert_eq!(
            guard.step(admitted, false),
            NoProgressStep::Ticking { consecutive: 1 }
        );
        assert_eq!(
            guard.step(admitted, false),
            NoProgressStep::Ticking { consecutive: 2 }
        );
        assert_eq!(
            guard.step(admitted, false),
            NoProgressStep::Tipping {
                consecutive: 3,
                hold: Admission::Admit,
            }
        );
        assert!(matches!(
            guard.step(admitted, false),
            NoProgressStep::Tipping { .. }
        ));
    }
    /// T4 (pure): real progress resets, and a pass with NOTHING TO DO never
    /// accrues — no matter how many passes run.
    #[test]
    fn no_progress_guard_resets_on_progress_and_never_accrues_an_empty_backlog() {
        let admitted = PassHold::HeldWork(Admission::Admit);
        let mut guard = NoProgressGuard::new(3);
        guard.step(admitted, false);
        assert_eq!(guard.step(admitted, true), NoProgressStep::Progressed);
        assert_eq!(guard.consecutive(), 0, "progress resets");
        for _ in 0..10 {
            assert_eq!(
                guard.step(PassHold::NothingToDo, false),
                NoProgressStep::Progressed
            );
        }
        assert_eq!(
            guard.consecutive(),
            0,
            "nothing to do is not a stall and never accrues toward K"
        );
        // Progress on an empty pass resets too.
        guard.step(admitted, false);
        guard.step(PassHold::NothingToDo, true);
        assert_eq!(guard.consecutive(), 0);
    }
    /// The guard's REASON FOR EXISTING: work held under the cap (a full role
    /// queue) accrues and trips with the arm named — a bare `admitted` bool
    /// read this as "nothing to do" and reset the counter, so the watchdog
    /// could not see the stall it was built for.
    #[test]
    fn a_wait_cap_hold_trips_the_no_progress_guard_with_the_arm_named() {
        let mut guard = NoProgressGuard::new(2);
        let held = PassHold::HeldWork(Admission::WaitCap);
        assert_eq!(
            guard.step(held, false),
            NoProgressStep::Ticking { consecutive: 1 }
        );
        assert_eq!(
            guard.step(held, false),
            NoProgressStep::Tipping {
                consecutive: 2,
                hold: Admission::WaitCap,
            }
        );
        assert_eq!(Admission::WaitCap.label(), "wait-cap");
    }
    /// Every DELIBERATE hold class is a wait: the count is cleared and no
    /// number of passes can tip, so a wait owned by another lane (a cordon, a
    /// busy host) can never abort the process. The classes are driven
    /// exhaustively through the classifier so each one names itself.
    #[test]
    fn every_deliberate_hold_class_resets_the_no_progress_count() {
        let deliberate = [
            PassHold::classify(true, Admission::WaitCap, false, false),
            PassHold::classify(false, Admission::WaitCap, true, false),
            PassHold::classify(false, Admission::WaitPosture, false, true),
            PassHold::classify(false, Admission::WaitBoth, true, true),
        ];
        for hold in deliberate {
            let mut guard = NoProgressGuard::new(1);
            guard.step(PassHold::HeldWork(Admission::WaitCap), false);
            assert_eq!(guard.consecutive(), 1, "{hold:?}: a starved pass accrues");
            for _ in 0..guard.limit() * 3 {
                assert_eq!(
                    guard.step(hold, false),
                    NoProgressStep::Progressed,
                    "{hold:?} is a deliberate hold — a wait, never a fault"
                );
            }
            assert_eq!(guard.consecutive(), 0, "{hold:?} clears the count");
        }
        assert_eq!(
            PassHold::classify(false, Admission::WaitBoth, true, true),
            PassHold::HeldOnCordon(Admission::WaitBoth),
            "the engaged cordon outranks the cap and occupancy terms: the wait is deliberate"
        );
        assert_eq!(
            PassHold::classify(false, Admission::WaitPosture, false, true),
            PassHold::HeldOnCordon(Admission::WaitPosture)
        );
        assert_eq!(
            PassHold::classify(false, Admission::WaitCap, true, false),
            PassHold::HeldOnBusyHost(Admission::WaitCap)
        );
        assert_eq!(Admission::WaitPosture.label(), "wait-posture");
        assert_eq!(Admission::WaitBoth.label(), "wait-both");
    }
    /// The guard's whole reason for existing: STARVED work — held with no
    /// cordon and no occupied seat — accrues and trips at K, naming the
    /// admission arm. The classification and the guard are driven together so
    /// neither can drift into treating starvation as a wait.
    #[test]
    fn a_genuine_starvation_still_trips_naming_wait_cap() {
        let starved = PassHold::classify(false, Admission::WaitCap, false, false);
        assert_eq!(
            starved,
            PassHold::HeldWork(Admission::WaitCap),
            "a cap hold with nothing running and no cordon IS the starvation"
        );
        let mut guard = NoProgressGuard::new(3);
        assert_eq!(
            guard.step(starved, false),
            NoProgressStep::Ticking { consecutive: 1 }
        );
        assert_eq!(
            guard.step(starved, false),
            NoProgressStep::Ticking { consecutive: 2 }
        );
        assert_eq!(
            guard.step(starved, false),
            NoProgressStep::Tipping {
                consecutive: 3,
                hold: Admission::WaitCap,
            },
            "the K-th starved pass names the cap arm"
        );
    }
    /// The posture term names WHO blocked the move, never whether the hold is
    /// another lane's to lift: a work hold under `WaitPosture` with no cordon
    /// engaged is the starvation the guard exists for — nothing in the fleet
    /// will ever release it — so it accrues and trips naming the arm.
    #[test]
    fn a_wait_posture_hold_without_a_cordon_trips_naming_the_arm() {
        let starved = PassHold::classify(false, Admission::WaitPosture, false, false);
        assert_eq!(
            starved,
            PassHold::HeldWork(Admission::WaitPosture),
            "a posture verdict with no cordon engaged is held work, not a wait"
        );
        let mut guard = NoProgressGuard::new(3);
        assert_eq!(
            guard.step(starved, false),
            NoProgressStep::Ticking { consecutive: 1 }
        );
        assert_eq!(
            guard.step(starved, false),
            NoProgressStep::Ticking { consecutive: 2 }
        );
        assert_eq!(
            guard.step(starved, false),
            NoProgressStep::Tipping {
                consecutive: 3,
                hold: Admission::WaitPosture,
            },
            "the K-th starved pass names the wait-posture arm"
        );
        assert_eq!(Admission::WaitPosture.label(), "wait-posture");
    }
    /// The OTHER side of the same classification: a posture hold under a cordon
    /// that IS engaged is a wait another lane owns (worker-fleet.md §6(c)/§10),
    /// so it never accrues toward K however long it lasts — the cordon fact,
    /// not the verdict, is what makes the hold deliberate.
    #[test]
    fn a_cordon_hold_stays_a_wait() {
        for verdict in [
            Admission::WaitPosture,
            Admission::WaitBoth,
            Admission::WaitCap,
        ] {
            let cordon_hold = PassHold::classify(false, verdict, false, true);
            assert_eq!(
                cordon_hold,
                PassHold::HeldOnCordon(verdict),
                "{verdict:?}: an engaged cordon is a wait, never a fault"
            );
            let mut guard = NoProgressGuard::new(1);
            guard.step(PassHold::HeldWork(Admission::WaitCap), false);
            assert_eq!(guard.consecutive(), 1, "a starved pass accrues first");
            for pass in 0..=guard.limit() * 4 {
                assert_eq!(
                    guard.step(cordon_hold, false),
                    NoProgressStep::Progressed,
                    "{verdict:?}: pass {pass} under the cordon is a wait"
                );
            }
            assert_eq!(guard.consecutive(), 0, "{verdict:?}: the wait clears K");
        }
    }
    /// T4 (pure): K is clamped to >= 1 (a garbage config cannot trip on the
    /// first pass).
    #[test]
    fn no_progress_guard_clamps_k_to_at_least_one() {
        let mut guard = NoProgressGuard::new(0);
        assert_eq!(guard.limit(), 1);
        assert_eq!(
            guard.step(PassHold::HeldWork(Admission::Admit), false),
            NoProgressStep::Tipping {
                consecutive: 1,
                hold: Admission::Admit,
            }
        );
    }
    /// T4: the loud fail fires on the K-th admitted-but-progressless pass.
    /// The drive parks a Deferrable pooled unit in a Solver host's backlog:
    /// the Solver admission admits (Never-cordoned) while `try_enqueue`
    /// hands the foreign-role unit BACK (`PostureHeld`) — the broken
    /// dispatch/admission invariant the guard exists for.
    #[test]
    fn host_fails_loudly_after_k_admitted_but_progressless_passes() {
        let owner = hermetic_owner();
        force_cordoned(owner);
        let mut driven = DrivenHost::boot_with(HostKind::Solve, owner);
        driven.guard = NoProgressGuard::new(2);
        driven.backlog.push_back(Unit::new(
            1,
            claim(WorkerRole::PoolStateUpdater, None),
            false,
            Box::new(|_ctx| {}),
        ));
        driven.pump_handle().pump();
        assert_eq!(driven.guard.consecutive(), 1, "tick 1 of 2");
        assert!(
            !driven
                .recorder
                .snapshot()
                .iter()
                .any(|o| matches!(o, Outcome::NoProgressAbort)),
            "no abort before K"
        );
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            driven.pump_handle().pump();
        }));
        assert!(result.is_err(), "the K-th pass must fail loudly");
        assert!(
            driven
                .recorder
                .snapshot()
                .iter()
                .any(|o| matches!(o, Outcome::NoProgressAbort)),
            "the test seam records the no-progress abort"
        );
    }
    /// T4: an untrusted `PostureEdge` hint runs the SAME no-progress path —
    /// it can never reset K and mask a livelock.
    #[test]
    fn posture_edge_hints_do_not_reset_the_no_progress_counter() {
        let owner = hermetic_owner();
        force_cordoned(owner);
        let mut driven = DrivenHost::boot_with(HostKind::Solve, owner);
        driven.guard = NoProgressGuard::new(3);
        driven.backlog.push_back(Unit::new(
            1,
            claim(WorkerRole::PoolStateUpdater, None),
            false,
            Box::new(|_ctx| {}),
        ));
        driven.pump_handle().pump();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            driven.apply_and_pump(HostMsg::PostureEdge);
            assert_eq!(
                driven.guard.consecutive(),
                2,
                "a PostureEdge must not reset K"
            );
            driven.pump_handle().pump();
        }));
        assert!(result.is_err(), "the K-th pass still fails after hints");
    }
    /// A cordon hold is a WAIT, never a fault: the posture owner cordoned
    /// Deferrable intake, so NO pass can move the backlog, and the fleet
    /// contract answers that shape with a wait (worker-fleet.md §6(c)/§10).
    /// The guard therefore never accrues it — whatever admission arm the hold
    /// carries, and however many backstop passes the hold lasts.
    #[test]
    fn a_cordon_hold_never_trips_the_no_progress_watchdog() {
        let owner = hermetic_owner();
        let mut driven = DrivenHost::boot_with(HostKind::Pooled, owner);
        // A K the hold reaches in three passes if the class is misread.
        driven.guard = NoProgressGuard::new(3);
        force_cordoned(owner);
        let unit = driven.next_unit();
        driven.apply_and_pump_catching_denial(HostMsg::Enqueue(unit));
        assert_eq!(driven.backlog.len(), 1, "held by the cordon");
        assert!(
            driven.seated_units().is_empty(),
            "no seat may run Deferrable intake under the cordon"
        );
        // The backstop pass shape: the SAME held backlog, re-pumped past K.
        for pass in 0..(driven.guard.limit() * 4) {
            driven.apply_and_pump_catching_denial(HostMsg::PostureEdge);
            assert_eq!(
                driven.guard.consecutive(),
                0,
                "pass {pass}: a cordon hold is a wait and never accrues toward K"
            );
        }
        assert!(
            !driven
                .recorder
                .snapshot()
                .iter()
                .any(|o| matches!(o, Outcome::NoProgressAbort)),
            "the watchdog must never fire on a deliberate cordon hold: {:?}",
            driven.recorder.snapshot()
        );
        // The hold was a wait, not a park: the lift drains it.
        lift_cordon(owner);
        let unit = driven.next_unit();
        driven.apply_and_pump(HostMsg::Enqueue(unit));
        driven.run_to_quiescence();
        let mut seated = driven.seated_units();
        seated.sort_unstable();
        assert_eq!(
            seated,
            vec![1, 2],
            "both units ran after the lift — the held one was never dropped"
        );
        assert!(driven.backlog.is_empty(), "the backlog drained empty (§10)");
    }
    /// A seat FINISHING a shed unit (`Draining`, T7 → T8) is the host at work
    /// and not an idle seat: the unit completes, the slot then takes new work.
    /// A cordon onset or a fleet resize sheds exactly this way, so a pass whose
    /// only occupied seats are draining units is CAPACITY — the guard must
    /// never read it as the starvation of a seat that is not there.
    #[test]
    fn a_shed_seat_counts_as_occupied_until_its_unit_completes() {
        let owner = hermetic_owner();
        let mut driven = DrivenHost::boot_with(HostKind::Pooled, owner);
        let role = driven.role();
        // One unit per seat: every grant lands on a seat of the role.
        let leased = driven.host.queue_cap(role) / 2;
        for _ in 0..leased {
            let unit = driven.next_unit();
            driven.apply_and_pump(HostMsg::Enqueue(unit));
        }
        assert!(
            driven.pump_handle().seats_busy(),
            "the leased seats are occupied"
        );
        let draining: Vec<u64> = driven
            .host
            .slot_states()
            .into_iter()
            .filter(|(_, state)| {
                matches!(
                    state,
                    degenbot_workers::slot::SlotState::Leased { .. }
                        | degenbot_workers::slot::SlotState::Running { .. }
                ) && state.role() == Some(role)
            })
            .map(|(slot, _)| slot)
            .collect();
        assert_eq!(draining.len(), leased, "every seat of the role has a unit");
        for slot in &draining {
            driven.host.shed(*slot).expect("T7 shed of a running unit");
        }
        assert!(
            driven.host.slot_states().iter().all(|(_, state)| !matches!(
                state,
                degenbot_workers::slot::SlotState::Leased { .. }
                    | degenbot_workers::slot::SlotState::Running { .. }
            )),
            "the shed left no Leased/Running slot of the role"
        );
        assert!(
            driven.pump_handle().seats_busy(),
            "a draining seat still holds its unit — the host is occupied"
        );
        assert_eq!(
            driven.pump_handle().progress(),
            ProgressState::Active,
            "work in flight (draining included) is an Active host"
        );
        for slot in &draining {
            driven.apply_and_pump(HostMsg::SeatDone { seat: *slot });
        }
        assert!(
            driven.host.slot_states().iter().all(|(_, state)| !matches!(
                state,
                degenbot_workers::slot::SlotState::Draining { .. }
            )),
            "T8 retires every drained slot"
        );
        assert!(
            !driven.pump_handle().seats_busy(),
            "with the units complete and an empty queue the seats are idle"
        );
    }
    /// T4: a cap-full role queue on a host whose seats are STILL RUNNING is a
    /// capacity fact, not a stall — the backlog drains as those seats report
    /// `SeatDone`. The guard must never fire here. RED before the busy-host
    /// arm existed: every held pass accrued, so any burst longer than K
    /// aborted through the loud funnel (the six fleet bursts' shape).
    #[test]
    fn a_cap_full_backlog_on_a_busy_host_never_faults() {
        let owner = hermetic_owner();
        let mut driven = DrivenHost::boot_with(HostKind::Pooled, owner);
        driven.guard = NoProgressGuard::new(2);
        // Flood until the role queue spills: the backlog only gains work once
        // the cap is full, and the units that filled it start grants.
        let mut submitted = 0usize;
        while driven.backlog.is_empty() && submitted < 4096 {
            let unit = driven.next_unit();
            driven.apply_and_pump(HostMsg::Enqueue(unit));
            submitted += 1;
        }
        assert!(
            !driven.backlog.is_empty(),
            "the flood overflows the cap into the backlog"
        );
        assert!(
            driven.host.slot_states().iter().any(|(_, state)| matches!(
                state,
                degenbot_workers::slot::SlotState::Leased { .. }
                    | degenbot_workers::slot::SlotState::Running { .. }
            )),
            "the overflowed units hold seats, so the host is at capacity"
        );
        for _ in 0..(driven.guard.limit() * 3) {
            driven.pump_handle().pump();
            assert_eq!(
                driven.guard.consecutive(),
                0,
                "a held pass on a busy host is capacity, not a stall"
            );
        }
        driven.run_to_quiescence();
        assert!(driven.backlog.is_empty(), "the burst still drains");
        assert!(
            !driven
                .recorder
                .snapshot()
                .iter()
                .any(|o| matches!(o, Outcome::NoProgressAbort)),
            "the watchdog never fires on a busy host: {:?}",
            driven.recorder.snapshot()
        );
    }
    /// The `WaitCap` arm of the guard is a PURE contract, so it is driven at the
    /// type: a cap-full queue on a live host always keeps its seats busy, and
    /// that shape is capacity (see the busy-host test above). What must still
    /// hold is that work held with NOTHING running — the cap starving a backlog
    /// under a pinned or absent seat — accrues and trips, naming the arm.
    #[test]
    fn a_cap_hold_with_no_seat_running_trips_naming_wait_cap() {
        let mut guard = NoProgressGuard::new(3);
        let hold = PassHold::HeldWork(Admission::WaitCap);
        assert_eq!(
            guard.step(hold, false),
            NoProgressStep::Ticking { consecutive: 1 }
        );
        assert_eq!(
            guard.step(hold, false),
            NoProgressStep::Ticking { consecutive: 2 }
        );
        assert_eq!(
            guard.step(hold, false),
            NoProgressStep::Tipping {
                consecutive: 3,
                hold: Admission::WaitCap
            },
            "the K-th starved pass names the cap arm"
        );
    }
    /// The busy-host distinction is the guard's own contract too: a held pass
    /// whose seats are running never accrues, whatever the verdict was.
    #[test]
    fn a_held_pass_on_a_busy_host_resets_the_count() {
        let mut guard = NoProgressGuard::new(2);
        let starved = PassHold::HeldWork(Admission::WaitCap);
        let busy = PassHold::HeldOnBusyHost(Admission::WaitCap);
        assert_eq!(
            guard.step(starved, false),
            NoProgressStep::Ticking { consecutive: 1 }
        );
        assert_eq!(
            guard.step(busy, false),
            NoProgressStep::Progressed,
            "capacity is not a stall"
        );
        assert_eq!(
            guard.step(starved, false),
            NoProgressStep::Ticking { consecutive: 1 },
            "the busy pass cleared the count"
        );
    }
    /// T4 (unreachability): a HEALTHY host — the production geometry, where
    /// every admitted unit can reach a seat — never accrues a single
    /// no-progress tick, even under a tiny K. Only a broken
    /// dispatch/admission invariant can reach the trip.
    #[test]
    fn a_healthy_host_never_reaches_the_no_progress_trip() {
        let mut driven = DrivenHost::boot(HostKind::Pooled);
        // A flood legitimately holds work (busy seats = cap holds), which now
        // accrues; this test's subject is the DRAIN, so K stays out of reach.
        driven.guard = NoProgressGuard::new(usize::MAX);
        let cap = driven.host.queue_cap(driven.role());
        // A healthy host CAN hold work for a pass (a busy seat is a cap hold),
        // and held passes now accrue — what it never does is hold work that no
        // later pass drains: at quiescence the count is back to zero and the
        // watchdog has not fired.
        for _ in 0..(cap * 2) {
            let unit = driven.next_unit();
            driven.apply_and_pump(HostMsg::Enqueue(unit));
        }
        driven.run_to_quiescence();
        assert!(driven.backlog.is_empty(), "the healthy host drained");
        assert_eq!(
            driven.guard.consecutive(),
            0,
            "a drained host holds nothing, so the guard is back at zero"
        );
        assert!(
            !driven
                .recorder
                .snapshot()
                .iter()
                .any(|o| matches!(o, Outcome::NoProgressAbort)),
            "the watchdog never fired on a host that keeps draining: {:?}",
            driven.recorder.snapshot()
        );
    }
    /// T6: force the STICKY lane-death latch (not a throttle cordon).
    fn force_lane_death(owner: &'static PostureOwner) {
        owner.feed_cause(
            CordonCause::LaneDeath,
            crate::arb_engine::fleet_wake::no_hosts_to_wake,
        );
        assert_eq!(
            owner.current(),
            FleetPosture::Cordoned(CordonCause::LaneDeath)
        );
        assert!(owner.lane_death_held(), "the lane-death answer is sticky");
    }
    /// T6: forced lane death with a non-empty backlog -> Faulted resolves ALL
    /// held units with the typed terminal record; no infinite ticking.
    #[test]
    fn lane_death_faults_held_intake_and_resolves_all() {
        let owner = hermetic_owner();
        let mut driven = DrivenHost::boot_with(HostKind::Pooled, owner);
        // Park three units under a RECOVERABLE EventBurst cordon FIRST, then
        // upgrade to the sticky lane-death latch.
        force_cordoned(owner);
        for _ in 0..3 {
            let unit = driven.next_unit();
            driven.apply_and_pump(HostMsg::Enqueue(unit));
        }
        assert_eq!(
            driven.backlog.len(),
            3,
            "parked under the recoverable cordon"
        );
        assert_eq!(driven.fault(), None, "no fault while merely cordoned");
        force_lane_death(owner);
        driven.pump_handle().pump();
        assert!(driven.latched(), "the sticky latch faults the watched host");
        assert!(driven.backlog.is_empty(), "the held backlog is resolved");
        assert_eq!(
            driven.fault(),
            Some(IntakeFault {
                cause: "lane-death"
            }),
            "the watch carries the cause"
        );
        assert_eq!(
            driven.resolved(),
            3,
            "every held unit is accounted on this host's own resolution"
        );
        assert!(driven.seated_units().is_empty(), "held units never ran");
    }
    /// T6: Faulted is keyed on the TYPED latch, never elapsed time — and never
    /// on elapsed passes either: a cordon hold of ANY length faults nothing,
    /// and its held work drains once the cordon lifts.
    #[test]
    fn a_cordon_that_lifts_before_k_never_faults() {
        let owner = hermetic_owner();
        let mut driven = DrivenHost::boot_with(HostKind::Pooled, owner);
        force_cordoned(owner);
        for _ in 0..2 {
            let unit = driven.next_unit();
            driven.apply_and_pump(HostMsg::Enqueue(unit));
        }
        for _ in 0..(driven.guard.limit() * 3) {
            driven.pump_handle().pump();
            assert_eq!(
                driven.pump_handle().progress(),
                super::ProgressState::Backed,
                "a recoverable cordon stays Backed"
            );
            assert_eq!(driven.fault(), None, "a cordon hold never faults");
        }
        // The cordon lifts: the same held work drains and the watchdog never
        // fires.
        lift_cordon(owner);
        driven.pump_handle().pump();
        driven.run_to_quiescence();
        assert!(driven.backlog.is_empty(), "the lifted cordon drains");
        assert_eq!(driven.fault(), None, "a lifted cordon never faults");
        assert!(
            !driven
                .recorder
                .snapshot()
                .iter()
                .any(|o| matches!(o, Outcome::NoProgressAbort)),
            "no watchdog failure on a cordon that lifted in time"
        );
    }
    /// T6: entering Faulted for the SAME lane death is idempotent under
    /// double delivery — the first fault record wins and drains are no-ops.
    #[test]
    fn faulted_is_idempotent_under_double_lane_death() {
        let owner = hermetic_owner();
        let mut driven = DrivenHost::boot_with(HostKind::Pooled, owner);
        force_cordoned(owner);
        for _ in 0..2 {
            let unit = driven.next_unit();
            driven.apply_and_pump(HostMsg::Enqueue(unit));
        }
        force_lane_death(owner);
        driven.pump_handle().pump();
        let first = driven.fault().expect("the first fault is recorded");
        assert_eq!(driven.resolved(), 2, "the drain is counted on the host");
        // A second delivery of the SAME lane death is Held, and re-pumping a
        // Faulted host must not overwrite the first record.
        assert_eq!(
            owner.feed_cause(
                CordonCause::LaneDeath,
                crate::arb_engine::fleet_wake::no_hosts_to_wake
            ),
            degenbot_workers::posture::PostureChange::Held
        );
        driven.pump_handle().pump();
        assert_eq!(driven.fault(), Some(first), "first-wins");
        assert_eq!(driven.resolved(), 2, "the repeat resolves nothing");
        assert!(driven.backlog.is_empty());
    }
    /// T6: in-flight granted units are NOT cancelled — they complete naturally
    /// after Faulted (and are never double-resolved).
    #[test]
    fn in_flight_units_complete_naturally_after_faulted() {
        let owner = hermetic_owner();
        let mut driven = DrivenHost::boot_with(HostKind::Pooled, owner);
        let unit = driven.next_unit();
        driven.apply_and_pump(HostMsg::Enqueue(unit));
        assert_eq!(driven.seated_units(), vec![1], "granted while Nominal");
        force_lane_death(owner);
        driven.pump_handle().pump();
        assert_eq!(
            driven.fault(),
            Some(IntakeFault {
                cause: "lane-death"
            }),
            "the cause is published even with nothing held"
        );
        assert_eq!(driven.resolved(), 0, "the granted unit is not held work");
        driven.complete_oldest_in_flight();
        assert_eq!(driven.seated_units(), vec![1], "completed exactly once");
    }
    /// T6: a unit enqueued AFTER Faulted is resolved terminally, never run.
    #[test]
    fn enqueue_after_faulted_is_resolved_not_run() {
        let owner = hermetic_owner();
        let mut driven = DrivenHost::boot_with(HostKind::Pooled, owner);
        force_lane_death(owner);
        driven.pump_handle().pump();
        let first = driven
            .fault()
            .expect("the fault is recorded even with zero held");
        let late = driven.next_unit();
        driven.apply_and_pump(HostMsg::Enqueue(late));
        assert!(
            driven.backlog.is_empty(),
            "the late unit is resolved, not held"
        );
        assert!(
            driven.seated_units().is_empty(),
            "a latched host never runs new work"
        );
        assert_eq!(
            driven.resolved(),
            1,
            "the late unit is counted on this host, not cleared silently"
        );
        assert_eq!(
            driven.fault(),
            Some(first),
            "the published cause is first-wins"
        );
    }
    /// A unit that arrives AFTER the first fault drain is resolved AND
    /// counted on this host's own resolution. The watch carries the cause —
    /// never the per-host drain report — so a latched host must keep
    /// reporting what it resolves instead of clearing silently behind an
    /// already-published cause.
    #[test]
    fn late_units_after_the_first_fault_drain_are_resolved_and_counted() {
        let owner = hermetic_owner();
        let mut driven = DrivenHost::boot_with(HostKind::Pooled, owner);
        force_cordoned(owner);
        for _ in 0..2 {
            let unit = driven.next_unit();
            driven.apply_and_pump(HostMsg::Enqueue(unit));
        }
        force_lane_death(owner);
        driven.pump_handle().pump();
        assert_eq!(
            driven.resolved(),
            2,
            "the first drain resolves the held work"
        );
        assert!(driven.latched());
        for want in 3..=4 {
            let late = driven.next_unit();
            driven.apply_and_pump(HostMsg::Enqueue(late));
            assert_eq!(
                driven.resolved(),
                want,
                "the late unit is resolved and counted, never cleared silently"
            );
            assert!(driven.backlog.is_empty(), "a late unit is never held");
            assert_eq!(
                driven.host.queue_len(driven.role()),
                0,
                "a late unit is never queued for dispatch"
            );
            assert!(
                !driven
                    .recorder
                    .snapshot()
                    .iter()
                    .any(|o| matches!(o, Outcome::NoProgressAbort)),
                "a resolving pass is not a stalled pass: {:?}",
                driven.recorder.snapshot()
            );
        }
        assert!(
            driven.seated_units().is_empty(),
            "a latched host runs nothing"
        );
        assert_eq!(
            driven.fault(),
            Some(IntakeFault {
                cause: "lane-death"
            }),
            "the cause is published once, whatever the drain counts"
        );
    }
    /// Repeat drains with nothing held are no-ops: the latch is sticky, the
    /// cause is first-wins, the resolved total cannot grow, and a resolving
    /// pass never trips the no-progress guard.
    #[test]
    fn repeat_empty_fault_drains_are_harmless() {
        let owner = hermetic_owner();
        let mut driven = DrivenHost::boot_with(HostKind::Pooled, owner);
        force_cordoned(owner);
        let unit = driven.next_unit();
        driven.apply_and_pump(HostMsg::Enqueue(unit));
        force_lane_death(owner);
        driven.pump_handle().pump();
        assert_eq!(
            driven.resolved(),
            1,
            "the first drain resolves the held unit"
        );
        for _ in 0..(driven.guard.limit() * 2) {
            driven.pump_handle().pump();
            assert_eq!(driven.resolved(), 1, "an empty drain resolves nothing");
            assert!(driven.latched(), "the latch has no edge out");
            assert!(
                !driven
                    .recorder
                    .snapshot()
                    .iter()
                    .any(|o| matches!(o, Outcome::NoProgressAbort)),
                "a resolving pass is never a stall: {:?}",
                driven.recorder.snapshot()
            );
            assert!(driven.backlog.is_empty());
        }
        assert_eq!(
            driven.fault(),
            Some(IntakeFault {
                cause: "lane-death"
            }),
            "the cause is unchanged"
        );
    }
    /// A fault drain reports exactly the units it REMOVED from the role queue.
    ///
    /// The report used to be a pre-read of the queue length while the drain's
    /// own count was discarded: two numbers for one removal, and the one the
    /// operator saw was the discarded one's twin. Granted in-flight units are
    /// not held work — they complete naturally — so they must not be counted
    /// as resolved either.
    #[test]
    fn a_fault_drain_reports_the_role_queue_units_it_drained() {
        let owner = hermetic_owner();
        let mut driven = DrivenHost::boot_with(HostKind::Pooled, owner);
        let cap = driven.host.queue_cap(driven.role());
        let mut submitted = 0usize;
        // Saturate the role queue: its remaining units are queued, never
        // granted, so they are exactly the held work a fault drain resolves.
        while driven.host.queue_len(driven.role()) < cap {
            let unit = driven.next_unit();
            driven.apply_and_pump(HostMsg::Enqueue(unit));
            submitted += 1;
            assert!(submitted <= 4 * cap + 2, "the role queue never saturated");
        }
        let queued = driven.host.queue_len(driven.role());
        let in_flight = driven.seated_units().len();
        assert!(queued > 0, "the queue holds held work");
        assert!(in_flight > 0, "a granted unit is in flight, not held");

        force_lane_death(owner);
        driven.pump_handle().pump();

        assert_eq!(
            driven.host.queue_len(driven.role()),
            0,
            "the fault drain emptied the role queue"
        );
        assert_eq!(
            driven.resolved(),
            queued,
            "the report is the number the drain removed ({queued} queued), not a second reading"
        );
        assert_eq!(
            driven.seated_units().len(),
            in_flight,
            "in-flight units are untouched: they complete naturally"
        );
    }

    /// A PANICKED unit is not a completion.
    ///
    /// `SeatDone` applies the slot's completion row — T5 pooled run → idle, T3
    /// Solver run → warm re-pin — so reporting a panicked unit through it lets a
    /// unit that never finished read as finished (and mints the warm pin its
    /// aborted work must not inherit). The host retires the slot through the
    /// drain edges instead and counts the failure by name.
    #[test]
    fn a_panicked_seat_never_takes_the_completion_row() {
        let mut driven = DrivenHost::boot(HostKind::Solve);
        let unit = driven.next_unit();
        driven.apply_and_pump(HostMsg::Enqueue(unit));
        driven.absorb_new_grants();
        let slot = driven.in_flight.pop_front().expect("a granted slot");
        assert!(
            matches!(
                driven.host.slot_state(slot),
                Some(degenbot_workers::slot::SlotState::Running { .. })
            ),
            "the granted unit is running on its seat"
        );

        driven.apply_and_pump(HostMsg::SeatPanicked { seat: slot });

        assert!(
            !matches!(
                driven.host.slot_state(slot),
                Some(degenbot_workers::slot::SlotState::Pinned { .. })
            ),
            "a panicked unit never mints the warm pin a completed one does: {:?}",
            driven.host.slot_state(slot)
        );
        assert_eq!(
            driven.panicked(),
            1,
            "the seat failure is counted by name, never dropped"
        );
    }

    /// A host without a fault watch can never latch (the sim/solve shape:
    /// it shares a process posture owner and owns no intake receipt to
    /// resolve), so its held work stays held — a sticky latch elsewhere must
    /// not resolve work on this host.
    #[test]
    fn unwatched_host_never_latches_a_fault() {
        let owner = hermetic_owner();
        let mut driven = DrivenHost::boot_unwatched(HostKind::Pooled, owner);
        // The subject is the LATCH: a cordoned host holds work (which accrues
        // toward K by contract), so K is pushed out of reach here.
        driven.guard = NoProgressGuard::new(usize::MAX);
        force_cordoned(owner);
        for _ in 0..2 {
            let unit = driven.next_unit();
            driven.apply_and_pump(HostMsg::Enqueue(unit));
        }
        force_lane_death(owner);
        for _ in 0..16 {
            driven.pump_handle().pump();
            assert!(!driven.latched(), "no watch, no latch");
            assert_eq!(driven.resolved(), 0, "an unwatched host resolves nothing");
            assert_eq!(
                driven.pump_handle().progress(),
                ProgressState::Backed,
                "held work stays held on a host that cannot fault"
            );
        }
        assert_eq!(driven.fault(), None, "nothing was published to a watch");
        assert_eq!(
            driven.backlog.len(),
            2,
            "a latch that never happened resolves no held unit"
        );
    }
    /// The projection has no fault arm: a latched host reports what its own
    /// queues hold, and the latch is the separate durable resolution.
    #[test]
    fn the_projection_reports_held_work_not_the_fault() {
        let owner = hermetic_owner();
        let mut driven = DrivenHost::boot_with(HostKind::Pooled, owner);
        let unit = driven.next_unit();
        driven.apply_and_pump(HostMsg::Enqueue(unit));
        assert_eq!(driven.pump_handle().progress(), ProgressState::Active);
        force_lane_death(owner);
        driven.pump_handle().pump();
        assert!(driven.latched(), "the latch is held");
        assert_eq!(
            driven.pump_handle().progress(),
            ProgressState::Active,
            "the granted unit is still in flight — the latch is not a posture"
        );
        driven.complete_oldest_in_flight();
        assert_eq!(
            driven.pump_handle().progress(),
            ProgressState::Idle,
            "an empty latched host is Idle, not a fourth posture"
        );
    }
    // ── T7: mechanized safety, liveness, reachability ────────────
    //
    // Falsification contract (adversarial-review requirement): every property
    // below states HOW it fails, not merely that it passes.
    //   * S (safety ledger) — the FIRST symbol at which the conservation
    //     equation breaks is the falsifying trace; proptest shrinks the
    //     symbol sequence to that prefix and the assert prints it.
    //   * L (liveness) — the falsifying trace is a reachable state whose
    //     backlog the pure predicate ADMITS but ONE BackstopTick pump fails
    //     to shrink; the admission tuple is printed.
    //   * BackstopTick-alone — the falsifying trace is a reachable admitted
    //     backlog still non-empty after a bare pump (no hint messages).
    //   * Reachability — the falsifying trace is a reachable non-Faulted
    //     Backed state with NO enabled transition (the predicate does not
    //     admit and the backstop is not armed).
    /// The property alphabet: abstract host inputs a real drive can deliver.
    /// `Backstop` is the recv-timeout tick; `Cordon`/`Lift` are the
    /// recoverable posture edges; `Edge` is the no-op posture notification.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Sym {
        Enqueue,
        SeatDone,
        Backstop,
        Edge,
        Cordon,
        Lift,
    }
    fn sym_strategy() -> impl Strategy<Value = Sym> {
        prop_oneof![
            Just(Sym::Enqueue),
            Just(Sym::Enqueue),
            Just(Sym::SeatDone),
            Just(Sym::Backstop),
            Just(Sym::Edge),
            Just(Sym::Cordon),
            Just(Sym::Lift),
        ]
    }
    /// Apply one symbol to a driven host; returns the (enqueued, completed)
    /// deltas for the ledger. A `SeatDone` with nothing in flight is a legal
    /// no-op: a stray completion names a slot that does not exist and the
    /// real discipline would panic (T5), so the property skips it.
    fn apply_sym(driven: &mut DrivenHost, owner: &'static PostureOwner, sym: Sym) -> (u64, u64) {
        match sym {
            Sym::Enqueue => {
                let unit = driven.next_unit();
                driven.apply_and_pump(HostMsg::Enqueue(unit));
                (1, 0)
            }
            Sym::SeatDone => {
                driven.absorb_new_grants();
                if driven.in_flight.is_empty() {
                    (0, 0)
                } else {
                    driven.complete_oldest_in_flight();
                    (0, 1)
                }
            }
            Sym::Backstop => {
                driven.pump_handle().pump();
                (0, 0)
            }
            Sym::Edge => {
                driven.apply_and_pump(HostMsg::PostureEdge);
                (0, 0)
            }
            Sym::Cordon => {
                if owner.current() == FleetPosture::Nominal {
                    force_cordoned(owner);
                }
                driven.pump_handle().pump();
                (0, 0)
            }
            Sym::Lift => {
                if owner.current().is_cordoned() {
                    lift_cordon(owner);
                }
                driven.pump_handle().pump();
                (0, 0)
            }
        }
    }
    proptest! {
        /// T7 — S: `submitted == in-flight + completed + queued + backlog`
        /// after every transition, over arbitrary symbol sequences.
        #[test]
        fn safety_ledger_is_conserved_over_symbol_sequences(
            syms in prop::collection::vec(sym_strategy(), 0..40),
        ) {
            let owner = hermetic_owner();
            let mut driven = DrivenHost::boot_with(HostKind::Pooled, owner);
            // The property is the LEDGER, not the watchdog: arbitrary symbol
            // sequences hold work under a cordon (which legitimately accrues
            // since the held-work restatement), so K is pushed out of reach.
            driven.guard = NoProgressGuard::new(usize::MAX);
            let mut submitted: u64 = 0;
            let mut completed: u64 = 0;
            for (i, sym) in syms.iter().enumerate() {
                let (e, c) = apply_sym(&mut driven, owner, *sym);
                submitted += e;
                completed += c;
                driven.absorb_new_grants();
                let queued = driven.host.queue_len(driven.role()) as u64;
                let backlog = driven.backlog.len() as u64;
                let in_flight = driven.in_flight.len() as u64;
                let mut grants = driven.seated_units();
                grants.sort_unstable();
                grants.dedup();
                prop_assert_eq!(
                    submitted,
                    in_flight + completed + queued + backlog,
                    "S (ledger) broken at step {} of {:?}: submitted={} inflight={} completed={} queued={} backlog={}",
                    i, syms, submitted, in_flight, completed, queued, backlog
                );
                prop_assert_eq!(
                    grants.len() as u64,
                    in_flight + completed,
                    "S (grants) broken at step {} of {:?}",
                    i, syms
                );
            }
        }
        /// T7 — L: every reachable state whose backlog the pure predicate
        /// ADMITS shrinks under ONE BackstopTick pump, with no
        /// enqueue/completion hint. FALSIFICATION: the printed admission
        /// tuple + backlog depth at which the pump was a no-op.
        #[test]
        fn liveness_backstop_tick_drains_any_admitted_backlog(
            syms in prop::collection::vec(sym_strategy(), 0..20),
        ) {
            let owner = hermetic_owner();
            let mut driven = DrivenHost::boot_with(HostKind::Pooled, owner);
            // The property is LIVENESS (an admitted backlog shrinks under one
            // tick), not the watchdog: arbitrary symbol sequences hold work
            // under a cordon, and held passes now accrue by contract, so K is
            // pushed out of reach.
            driven.guard = NoProgressGuard::new(usize::MAX);
            for sym in &syms {
                let _ = apply_sym(&mut driven, owner, *sym);
            }
            driven.absorb_new_grants();
            if !driven.backlog.is_empty() {
                let inputs = driven.pump_handle().admission_inputs();
                let admitted = admission(inputs).admits();
                let before = driven.backlog.len();
                driven.pump_handle().pump();
                if admitted {
                    prop_assert!(
                        driven.backlog.len() < before,
                        "L broken: admitted backlog did not shrink under one BackstopTick \
                         (inputs={:?}, backlog_before={}, backlog_after={}, sequence={:?})",
                        inputs, before, driven.backlog.len(), syms
                    );
                }
            }
        }
    }
    /// T7 — "`BackstopTick` ALONE is sufficient to drain any reachable
    /// admissible backlog": enumerate backlog depths, park under a
    /// recoverable cordon, LIFT with no message, then run ONE bare pump.
    /// FALSIFICATION: a backlog still non-empty after the pump, or a unit
    /// seated twice.
    #[test]
    fn backstop_tick_alone_drains_an_admissible_backlog() {
        for backlog in 1..=3usize {
            let owner = hermetic_owner();
            let mut driven = DrivenHost::boot_with(HostKind::Pooled, owner);
            force_cordoned(owner);
            for _ in 0..backlog {
                let unit = driven.next_unit();
                driven.apply_and_pump(HostMsg::Enqueue(unit));
            }
            assert_eq!(driven.backlog.len(), backlog, "held under the cordon");
            lift_cordon(owner);
            // NO Enqueue and NO SeatDone — the backstop tick alone.
            driven.pump_handle().pump();
            assert!(
                driven.backlog.is_empty(),
                "backlog of {backlog} not drained by a single backstop pump"
            );
            driven.absorb_new_grants();
            let mut units = driven.seated_units();
            units.sort_unstable();
            units.dedup();
            assert_eq!(units.len(), backlog, "every held unit seated exactly once");
        }
    }
    /// T7 — exhaustive small-bound reachability: over (backlog 0..=2) ×
    /// (posture Nominal/Cordoned), a non-empty non-Faulted backlog ALWAYS
    /// has an enabled transition — the pure predicate admits a drain, or
    /// `progress() == Backed` arms the `BackstopTick`. FALSIFICATION: a parked
    /// state with both false (the 9,955 zero-transition trap).
    #[test]
    fn no_reachable_non_faulted_backlog_has_zero_enabled_transitions() {
        for backlog in 0..=2usize {
            for cordon in [false, true] {
                let owner = hermetic_owner();
                let mut driven = DrivenHost::boot_with(HostKind::Pooled, owner);
                if cordon {
                    force_cordoned(owner);
                }
                for _ in 0..backlog {
                    let unit = driven.next_unit();
                    driven.apply_and_pump(HostMsg::Enqueue(unit));
                }
                let held = !driven.backlog.is_empty();
                let progress = driven.pump_handle().progress();
                assert!(
                    !driven.latched(),
                    "no lane death was recorded (backlog={backlog}, cordon={cordon})"
                );
                if !held {
                    assert_ne!(
                        progress,
                        ProgressState::Backed,
                        "an empty backlog is never Backed (Active while a unit is in flight)"
                    );
                    continue;
                }
                let admits = admission(driven.pump_handle().admission_inputs()).admits();
                // A held backlog must have an enabled transition: either the
                // pure admission admits it, or Backed (which arms the
                // backstop) is the progress state. This asserts the
                // implication, not a restatement of an earlier equality.
                assert!(
                    admits || progress == ProgressState::Backed,
                    "zero enabled transitions: backlog={backlog} cordon={cordon} progress={progress:?}"
                );
                if !admits {
                    assert_eq!(
                        progress,
                        ProgressState::Backed,
                        "a held backlog that cannot admit must arm the backstop"
                    );
                }
            }
        }
    }
}
