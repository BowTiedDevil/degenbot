//! The seat host's pure admission verdicts (ADR-079 D1): the total
//! admission predicate, the intake knobs, the no-progress guard, and the
//! grant-kind contract — functions that return results and read nothing
//! beyond their inputs, directly testable with no live host.

use degenbot_workers::dispatcher::GrantKind;
use std::time::Duration;
/// The complete, constructible input tuple of the admission predicate
/// (adversarial-review requirement 5): [`admission`] reads NOTHING else —
/// no shared map, no channel depth, no host borrow. Property tests
/// construct these tuples directly with no live host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AdmissionInputs {
    /// The bounded role queue's current occupancy (`FleetHost::queue_len`).
    pub(crate) queue_len: usize,
    /// The role's queue cap (`FleetHost::queue_cap`).
    pub(crate) queue_cap: usize,
    /// The live posture consult (`FleetHost::posture_admits_role`).
    pub(crate) posture_admits: bool,
}
/// The admission predicate's total output. Saturated and posture-held are
/// NOT progress states, and they can co-occur — but they are not the same
/// kind of wait: the cap term with no occupied seat is the starvation the
/// no-progress guard exists to name, and the posture term is only a DELIBERATE
/// hold another lane owns while that cordon is actually engaged (see
/// [`PassHold::classify`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Admission {
    /// The backlog head may move to the role queue.
    Admit,
    /// Blocked by the cap alone.
    WaitCap,
    /// Blocked by the posture TERM alone — the consult refused this role's
    /// intake. Whether that refusal is a cordon actually engaged for the role
    /// is a separate fact ([`PassHold::classify`]), never this verdict's
    /// inference.
    WaitPosture,
    /// Blocked by both (the terms co-occur).
    WaitBoth,
}
impl Admission {
    /// Whether the unit may leave the backlog for the role queue.
    pub(crate) fn admits(self) -> bool {
        matches!(self, Admission::Admit)
    }
    /// The closed label the no-progress fail names the arm by.
    #[must_use]
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Admit => "admit",
            Self::WaitCap => "wait-cap",
            Self::WaitPosture => "wait-posture",
            Self::WaitBoth => "wait-both",
        }
    }
}
/// What one pump pass HELD, as the no-progress guard reads it — the typed
/// replacement for a bare `admitted` bool, which could not distinguish the two
/// facts it has to: a pass with nothing to do (no stall) and a pass whose work
/// is held (the stall the guard exists to name).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PassHold {
    /// The backlog was empty: there was nothing to move, so no pass can stall.
    NothingToDo,
    /// STARVED work: held, with the admission predicate's verdict for it, and
    /// with nothing else to explain it — no cordon in effect and no occupied
    /// seat. This is the only class that accrues toward K.
    HeldWork(Admission),
    /// Work was held while a seat of the host's role is STILL OCCUPIED: the cap
    /// is full because the host is at capacity, and the backlog drains as those
    /// seats report `SeatDone` (a `Draining` seat holds its unit until T8).
    /// A busy host is not a parked backlog, so this pass never accrues toward K
    /// (a burst past the cap is capacity, not a stall).
    HeldOnBusyHost(Admission),
    /// Work was held by the POSTURE CORDON: a cordon is engaged for this
    /// host's role, so no pass can move the intake until the owner lifts it —
    /// a wait another lane owns, and the fleet contract answers it as a hold
    /// that never faults (worker-fleet.md §6(c)/§10). It never accrues toward
    /// K, whatever the cap term says alongside it.
    HeldOnCordon(Admission),
}

impl PassHold {
    /// Classify one pump pass. `cordon_held` is the cordon FACT read from the
    /// posture owner, never an inference from `verdict`: the verdict names
    /// which admission term blocked the move, and a `WaitPosture`/`WaitBoth`
    /// term is a wait another lane owns only while a cordon is actually
    /// engaged. A work hold under a posture verdict with NO cordon is the
    /// starvation this guard exists to name — nothing in the fleet will ever
    /// lift it — so it stays `HeldWork` and accrues toward K.
    ///
    /// The deliberate-hold classes are decided FIRST, so a co-occurring
    /// starvation term can never turn a wait into a fault: the guard's subject
    /// is only the residue — work held with no cordon and no occupied seat.
    #[must_use]
    pub(crate) fn classify(
        backlog_empty: bool,
        verdict: Admission,
        seat_busy: bool,
        cordon_held: bool,
    ) -> Self {
        if backlog_empty {
            Self::NothingToDo
        } else if cordon_held {
            Self::HeldOnCordon(verdict)
        } else if seat_busy {
            Self::HeldOnBusyHost(verdict)
        } else {
            Self::HeldWork(verdict)
        }
    }
}
/// THE pure admission `predicate::` a
/// total function of [`AdmissionInputs`] ALONE. It is the ONLY gate on the
/// backlog → role-queue move; `try_enqueue`'s `PostureHeld` hand-back
/// stays the TOCTOU backstop for a cordon onset between the consult and the
/// enqueue (hold, never drop, never abort).
pub(crate) fn admission(inputs: AdmissionInputs) -> Admission {
    let at_cap = inputs.queue_len >= inputs.queue_cap;
    match (at_cap, !inputs.posture_admits) {
        (false, false) => Admission::Admit,
        (true, false) => Admission::WaitCap,
        (false, true) => Admission::WaitPosture,
        (true, true) => Admission::WaitBoth,
    }
}
/// The host intake backstop interval (T2): the recv-timeout armed iff a
/// backlog exists. Read from the installed typed config (schema defaults
/// when none installed); clamped to >= 1 ms so a garbage value can never
/// collapse into a busy-spin.
pub(crate) fn intake_backstop() -> Duration {
    Duration::from_millis(
        degenbot_substrate::stance::config()
            .fleet
            .intake_backstop_ms
            .max(1),
    )
}
/// The no-progress trip threshold K (T4): read from the installed typed
/// config, clamped to >= 1 so a garbage value cannot trip on the first
/// pass.
pub(crate) fn intake_no_progress_ticks() -> usize {
    degenbot_substrate::stance::config()
        .fleet
        .intake_no_progress_ticks
        .max(1)
}
/// The T4 no-progress guard: K CONSECUTIVE STARVED pump passes trip the loud
/// fail, naming the admission arm the work sat under.
///
/// The input is the typed [`PassHold`], never a bare bool: "nothing to do"
/// (an empty backlog), "deliberately held" and "starved" are three different
/// facts, and collapsing them into `admitted == false` made the guard BLIND
/// to the stall it exists for. A STARVED pass is the only one that accrues:
/// work held for a reason no pass can resolve (a full cap with no occupied
/// seat, or a posture verdict with no cordon engaged). Every deliberate hold —
/// an empty backlog, a busy host, a cordon actually in effect — is a wait
/// owned by another lane and resets the count, because faulting it would abort
/// a healthy host. A pass "progressed" iff the backlog shrank or a grant was
/// delivered. An untrusted `PostureEdge` hint runs no
/// different code path, so it can never mask a livelock.
#[derive(Debug)]
pub(crate) struct NoProgressGuard {
    consecutive: usize,
    limit: usize,
}
/// One guard step's outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NoProgressStep {
    /// Progress was made, or the pass was legitimately un-admitted.
    Progressed,
    /// No progress this pass; `consecutive` of `limit` accrued.
    Ticking { consecutive: usize },
    /// K consecutive no-progress passes — the caller fails loudly, naming the
    /// admission arm the held work sat under.
    Tipping {
        /// The pass count that tripped K.
        consecutive: usize,
        /// The admission verdict the held work sat under.
        hold: Admission,
    },
}
impl NoProgressGuard {
    pub(crate) fn new(limit: usize) -> Self {
        Self {
            consecutive: 0,
            limit: limit.max(1),
        }
    }
    pub(crate) fn limit(&self) -> usize {
        self.limit
    }
    #[cfg(test)]
    pub(crate) fn consecutive(&self) -> usize {
        self.consecutive
    }
    /// Fold one pump pass into the guard.
    pub(crate) fn step(&mut self, hold: PassHold, progressed: bool) -> NoProgressStep {
        // Matched EXHAUSTIVELY (no wildcard) on purpose: a new hold class must
        // state here whether it is a deliberate wait or the starvation the
        // guard exists to name, so no class can join by default.
        let admission = match hold {
            PassHold::HeldWork(admission) => admission,
            PassHold::NothingToDo | PassHold::HeldOnBusyHost(_) | PassHold::HeldOnCordon(_) => {
                self.consecutive = 0;
                return NoProgressStep::Progressed;
            }
        };
        // STARVED work is the guard's subject whatever the verdict was: an
        // `Admit` the drain owed a move, or a `WaitCap` hold that no pass can
        // move while it lasts. Both are "work the pump could not advance";
        // only real progress clears the count.
        if progressed {
            self.consecutive = 0;
            return NoProgressStep::Progressed;
        }
        self.consecutive += 1;
        if self.consecutive >= self.limit {
            NoProgressStep::Tipping {
                consecutive: self.consecutive,
                hold: admission,
            }
        } else {
            NoProgressStep::Ticking {
                consecutive: self.consecutive,
            }
        }
    }
}
/// Which dispatch grant kinds a host's `HostPump` is contracted to serve
/// (the row-#6 contract check, loud on all three hosts): a
/// grant outside this set is a broken host contract, never a seat.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GrantContract {
    /// A pooled host serves exactly ONE grant kind — the descriptor's
    /// (`GrantKind::Sim` / `GrantKind::PoolStateUpdate`).
    Single(GrantKind),
    /// The solve host serves the Solver pair: a new pin claim (T1 keyed
    /// lease) or the SAME pin's continuation (T6) — both route to the
    /// grant slot's keyed seat.
    SolverPins,
}
impl GrantContract {
    /// The pure contract predicate (the test-declared tripwire's seam —
    /// the abort itself is a process abort, untestable in-process).
    #[must_use]
    pub(crate) fn admits(self, kind: GrantKind) -> bool {
        match self {
            Self::Single(expected) => kind == expected,
            Self::SolverPins => {
                matches!(kind, GrantKind::NewPinClaim | GrantKind::PinContinuation)
            }
        }
    }
}
