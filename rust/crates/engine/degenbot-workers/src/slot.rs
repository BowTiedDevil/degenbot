//! Worker-slot states + the T1–T9 legal-transition table (worker-fleet.md §3.2–§3.3).
//!
//! A worker **slot** is a persistent host resource (a thread/booted task);
//! its `role` is the scheduling unit. The FSM is a pure, total function:
//! `transition(from, t, ctx) -> Result<SlotState, RejectedTransition>`. Any
//! move not covered by a T-row is a loud, typed rejection — never a silent
//! re-wrap (worker-fleet.md §3.3's illegal list).
//!
//! Design: docs/architecture/worker-fleet.md

use crate::role::{CordonClass, WorkerRole};

/// Pin key = the LPT bin id (job→bin affinity; worker-fleet.md §3.4).
pub type PinKey = u64;
/// Unit id per role queue.
pub type UnitId = u64;

/// Exactly one merge pin exists; its key is fixed (T4's pipe-drain handoff
/// is verified by the host, the table only sees the key).
pub const MERGE_PIN_KEY: PinKey = 0;

/// Why a pin claim is not a legal shape for its role.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PinClaimError {
    /// A pinnable role's claim carries no pin key.
    #[error("pinnable-role claim carries no pin key")]
    ClaimMissingKey,
    /// A Merge claim does not carry the single merge pin key.
    #[error("Merge pin claims must carry MERGE_PIN_KEY (exactly one merge pin)")]
    MergeKeyMismatch,
    /// A Solver claim carries the merge pin key, which is reserved for Merge.
    #[error("the merge pin key is reserved for the Merge role")]
    ReservedMergeKey,
    /// A pooled (non-pinnable) role's claim carries a pin key.
    #[error("a pooled-role claim must carry no pin key")]
    UnexpectedPinKey,
}

/// One role's pin claim: the role and its pin key, or absent for a pooled role.
///
/// This is the one place the role/key agreement is validated, so the slot
/// states and transition rows carry an already-valid claim instead of
/// re-checking "does this role carry a key" in T1, T3 and T4.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PinClaim {
    role: WorkerRole,
    key: Option<PinKey>,
}

impl PinClaim {
    /// Validate and build one claim for `role` with `key`.
    ///
    /// # Errors
    /// [`PinClaimError`] when the role/key shape is not legal.
    pub const fn new(role: WorkerRole, key: Option<PinKey>) -> Result<Self, PinClaimError> {
        match (role, key) {
            (WorkerRole::Merge, Some(key)) if key == MERGE_PIN_KEY => Ok(Self {
                role,
                key: Some(key),
            }),
            (WorkerRole::Merge, _) => Err(PinClaimError::MergeKeyMismatch),
            (WorkerRole::Solver, Some(key)) if key == MERGE_PIN_KEY => {
                Err(PinClaimError::ReservedMergeKey)
            }
            (WorkerRole::Solver, Some(key)) => Ok(Self {
                role,
                key: Some(key),
            }),
            (WorkerRole::Solver, None) => Err(PinClaimError::ClaimMissingKey),
            (role, None) => Ok(Self { role, key: None }),
            (_, Some(_)) => Err(PinClaimError::UnexpectedPinKey),
        }
    }

    /// The keyless claim for a statically pooled dispatcher role.
    #[must_use]
    pub(crate) const fn pooled(role: WorkerRole) -> Self {
        Self { role, key: None }
    }

    /// The unique Merge claim (fixed key and role by construction).
    #[must_use]
    pub const fn merge() -> Self {
        Self {
            role: WorkerRole::Merge,
            key: Some(MERGE_PIN_KEY),
        }
    }

    /// The role this claim leases.
    #[must_use]
    pub const fn role(self) -> WorkerRole {
        self.role
    }

    /// The claim's pin key, absent for a pooled role.
    #[must_use]
    pub const fn key(self) -> Option<PinKey> {
        self.key
    }

    /// The total keyed form when this claim carries a pin key.
    #[must_use]
    pub const fn pinned(self) -> Option<PinnedClaim> {
        match self.key {
            Some(key) => Some(PinnedClaim {
                role: self.role,
                key,
            }),
            None => None,
        }
    }
}

/// A present pin: role + key, total by construction. Only pinnable roles with
/// a validated key reach here, so `SlotState::Pinned` carries a total claim
/// and no transition row re-checks key presence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PinnedClaim {
    role: WorkerRole,
    key: PinKey,
}

impl PinnedClaim {
    /// Validate and build a keyed pin claim for `role`.
    ///
    /// # Errors
    /// [`PinClaimError`] when `role` is pooled or the key is illegal.
    pub const fn new(role: WorkerRole, key: PinKey) -> Result<Self, PinClaimError> {
        match PinClaim::new(role, Some(key)) {
            Ok(_) => Ok(Self { role, key }),
            Err(error) => Err(error),
        }
    }

    /// The role this pin belongs to.
    #[must_use]
    pub const fn role(self) -> WorkerRole {
        self.role
    }

    /// The pin's key.
    #[must_use]
    pub const fn key(self) -> PinKey {
        self.key
    }

    /// The same claim in the optional-key form.
    #[must_use]
    pub const fn claim(self) -> PinClaim {
        PinClaim {
            role: self.role,
            key: Some(self.key),
        }
    }
}

/// State of one worker slot (worker-fleet.md §3.2). `Cordoned` is a PROCESS-level
/// posture, deliberately NOT a slot state — it gates transitions (worker-fleet.md §6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SlotState {
    /// Parked; no lease; zero CPU.
    Idle,
    /// Dispatch granted a role's unit under its claim (the claim carries the
    /// pin key for pinnable roles and absence for pooled roles).
    Leased { claim: PinClaim },
    /// Executing the unit; the claim survives from the lease.
    Running { claim: PinClaim },
    /// Steady lease held ACROSS cycles (Solver per bin, Merge exactly one);
    /// warm arenas intact. The carried claim is total: role + present key.
    Pinned { claim: PinnedClaim },
    /// Finishing its in-flight unit under shed/cordon; takes nothing new.
    Draining { role: WorkerRole },
}

impl SlotState {
    /// The role this slot is currently leased for, if any.
    #[must_use]
    pub const fn role(self) -> Option<WorkerRole> {
        match self {
            Self::Idle => None,
            Self::Leased { claim } | Self::Running { claim } => Some(claim.role()),
            Self::Pinned { claim } => Some(claim.role()),
            Self::Draining { role } => Some(role),
        }
    }

    /// The pin claim this state carries (the total pinned claim projected
    /// into the optional-key form), or `None` for states with no lease.
    #[must_use]
    pub const fn claim(self) -> Option<PinClaim> {
        match self {
            Self::Leased { claim } | Self::Running { claim } => Some(claim),
            Self::Pinned { claim } => Some(claim.claim()),
            Self::Idle | Self::Draining { .. } => None,
        }
    }

    /// Whether this state holds an in-flight unit of work. `Pinned` is
    /// included, but the T7 shed transition accepts only `Running` and
    /// `Leased`; `Pinned` is rejected with `NoLegalRow`.
    #[must_use]
    pub const fn holds_in_flight(self) -> bool {
        matches!(
            self,
            Self::Leased { .. } | Self::Running { .. } | Self::Pinned { .. }
        )
    }
}

/// A transition attempt (worker-fleet.md §3.3 rows T1..T9).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transition {
    /// T1: dispatch granted a unit under a validated pin claim.
    Lease { claim: PinClaim },
    /// T2/T6: the worker dequeues the unit / claims the pin (T2) or takes
    /// the next cycle's unit under an existing pin (T6 — same key by
    /// construction: the pin IS the key, host-dispatched).
    Start { unit: UnitId },
    /// T3/T4: unit complete; a pinnable role converts to a warm pin.
    CompleteToPinned,
    /// T5: unit complete for pooled roles; back to the idle set.
    CompleteToIdle,
    /// T7: cordon onset on a deferrable role, or fleet resize mid-cycle —
    /// the in-flight unit always completes.
    BeginDraining,
    /// T8: in-flight unit done; nothing taken.
    DrainComplete,
    /// T9: explicit rebalance (quota change / config override) — epoch
    /// boundary only, never mid-cycle.
    ReleasePin,
}

/// Guards the table consults; the host and the posture FSM supply them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TransitionContext {
    /// True at an epoch boundary (quota re-detection / config override);
    /// T9 is illegal anywhere else.
    pub at_epoch_boundary: bool,
    /// True when the posture admits lease intake for the role (cordon
    /// blocks deferrable roles entirely; sim-pool roles are only
    /// intake-FLOORED, so they keep passing here).
    pub posture_admits_role: bool,
}

/// A rejected transition: loud by construction, typed for the conformance
/// stub to assert exactly WHICH row was violated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("rejected transition {from:?} --{transition:?}--> ({reason})")]
pub struct RejectedTransition {
    /// The state the move was attempted from.
    pub from: SlotState,
    /// The attempted transition.
    pub transition: Transition,
    /// Which part of the table rejected it.
    pub reason: RejectionReason,
}

/// Why a transition left the legal table (worker-fleet.md §3.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum RejectionReason {
    /// T1 grant edge denied by the posture (cordon holds deferrable lease
    /// intake; already-granted units always complete — T2/T6 are unguarded).
    #[error("posture blocks new lease intake for this role")]
    PostureBlocksIntake,
    /// T9 outside an epoch boundary: mid-cycle pin mutation.
    #[error("pin release requires an epoch boundary (T9)")]
    MidCyclePin,
    /// The from/transition pair is off the table's end (worker-fleet.md §3.3 illegal list:
    /// `Idle → Running`, mid-unit `Running → Idle` for pinned roles,
    /// re-keying a pin without T9, `Draining → Leased`, ...).
    #[error("no legal row (T1-T9) covers this from/transition pair")]
    NoLegalRow,
}

/// The T1–T9 table: `from ─transition→ to`, or a loud typed rejection.
///
/// # Errors
/// A [`RejectedTransition`] whenever `(from, t)` is off the legal table or
/// a guard denies the row.
#[must_use = "a rejected transition is a conformance event, not a suggestion"]
pub fn transition(
    from: SlotState,
    t: Transition,
    ctx: TransitionContext,
) -> Result<SlotState, RejectedTransition> {
    let reject = |reason: RejectionReason| {
        Err::<SlotState, RejectedTransition>(RejectedTransition {
            from,
            transition: t,
            reason,
        })
    };
    // Posture guard on the T1 INTAKE edge: worker-fleet.md §3.3 — leasing a cordon-
    // deferrable role under cordon is illegal (sim-pool roles only floor
    // their intake, so they pass). The START edges (T2/T6) are
    // deliberately unguarded: intake admitted before the cordon always
    // completes (the worker-fleet.md §3.3 invariant T7 encodes) — it just takes nothing
    // new while the fleet is cordoned.
    let posture_guards_role = |role: WorkerRole| {
        (role.cordon_class() == CordonClass::Deferrable && !ctx.posture_admits_role)
            .then_some(RejectionReason::PostureBlocksIntake)
    };

    match (from, t) {
        // T1: Idle → Leased(claim) — posture admits; the claim's role/key
        // shape was validated at construction. Capacity and dispatchability
        // are dispatcher bookkeeping, not checked here.
        (SlotState::Idle, Transition::Lease { claim }) => {
            if let Some(reason) = posture_guards_role(claim.role()) {
                return reject(reason);
            }
            Ok(SlotState::Leased { claim })
        }
        // T2: Leased(claim) → Running(claim); the claim carries through.
        // No posture re-check: the posture gates INTAKE (T1) and sheds
        // mid-cycle (T7). A grant admitted before a cordon ALWAYS starts
        // and completes — rejecting Start here would strand the Leased
        // slot (no exit but the shed) and trip the loud stranded-pipe
        // abort (prod flap-window regression, unit 1316).
        (SlotState::Leased { claim }, Transition::Start { .. }) => Ok(SlotState::Running { claim }),
        // T6 (same Start constructor): Pinned(claim) → Running(claim) — the
        // pin IS the key, the host only dispatches that key here. No
        // posture re-check (cordon never sheds a pin; the continuation
        // runs — worker-fleet.md §6: cited pins are cycle-critical work).
        (SlotState::Pinned { claim }, Transition::Start { .. }) => Ok(SlotState::Running {
            claim: claim.claim(),
        }),
        // T3/T4: unit complete; a keyed claim converts to its warm pin.
        // A validated claim is keyed exactly for the pinnable roles, so the
        // pinning split is structural; pooled claims reject as NoLegalRow.
        (SlotState::Running { claim }, Transition::CompleteToPinned) => match claim.pinned() {
            Some(claim) => Ok(SlotState::Pinned { claim }),
            None => reject(RejectionReason::NoLegalRow),
        },
        // T5 + T8 (one arm — identical bodies, distinct semantics):
        // T5: pooled roles complete back to the idle set; T8: a drained
        // in-flight unit finishes — nothing taken, slot returns to Idle.
        (
            SlotState::Running {
                claim:
                    PinClaim {
                        role:
                            WorkerRole::SimDriver | WorkerRole::Resolve | WorkerRole::PoolStateUpdater,
                        ..
                    },
            },
            Transition::CompleteToIdle,
        )
        | (SlotState::Draining { .. }, Transition::DrainComplete) => Ok(SlotState::Idle),
        // T7: cordon onset / resize mid-cycle — the unit always completes,
        // so draining takes nothing new.
        (SlotState::Running { claim } | SlotState::Leased { claim }, Transition::BeginDraining) => {
            Ok(SlotState::Draining { role: claim.role() })
        }
        // T9: explicit rebalance — epoch boundary only, never mid-cycle.
        (SlotState::Pinned { .. }, Transition::ReleasePin) => {
            if ctx.at_epoch_boundary {
                Ok(SlotState::Idle)
            } else {
                reject(RejectionReason::MidCyclePin)
            }
        }
        // Everything else is off the legal table.
        _ => reject(RejectionReason::NoLegalRow),
    }
}

#[cfg(test)]
#[expect(clippy::expect_used)]
mod tests {
    use super::*;
    use crate::role::ALL_ROLES;

    fn claim(role: WorkerRole, key: Option<PinKey>) -> PinClaim {
        PinClaim::new(role, key).expect("valid test claim")
    }

    fn pinned_claim(role: WorkerRole, key: PinKey) -> PinnedClaim {
        PinnedClaim::new(role, key).expect("valid test pinned claim")
    }

    const ADMITS: TransitionContext = TransitionContext {
        at_epoch_boundary: false,
        posture_admits_role: true,
    };

    const BLOCKS: TransitionContext = TransitionContext {
        at_epoch_boundary: false,
        posture_admits_role: false,
    };

    const fn admits(epochs: bool) -> TransitionContext {
        TransitionContext {
            at_epoch_boundary: epochs,
            posture_admits_role: true,
        }
    }

    #[test]
    fn t1_idle_leases_a_pooled_role() {
        for role in [
            WorkerRole::SimDriver,
            WorkerRole::Resolve,
            WorkerRole::PoolStateUpdater,
        ] {
            let to = transition(
                SlotState::Idle,
                Transition::Lease {
                    claim: claim(role, None),
                },
                ADMITS,
            )
            .expect("T1 pooled lease");
            assert_eq!(
                to,
                SlotState::Leased {
                    claim: claim(role, None)
                },
                "T1 must lease pooled roles"
            );
        }
    }

    #[test]
    fn t1_pin_claims_carry_keys() {
        let solver = transition(
            SlotState::Idle,
            Transition::Lease {
                claim: claim(WorkerRole::Solver, Some(2)),
            },
            ADMITS,
        )
        .expect("T1 solver pin claim");
        assert_eq!(
            solver,
            SlotState::Leased {
                claim: claim(WorkerRole::Solver, Some(2))
            }
        );
        let merge = transition(
            SlotState::Idle,
            Transition::Lease {
                claim: claim(WorkerRole::Merge, Some(MERGE_PIN_KEY)),
            },
            ADMITS,
        )
        .expect("T1 merge pin claim");
        assert_eq!(
            merge,
            SlotState::Leased {
                claim: claim(WorkerRole::Merge, Some(MERGE_PIN_KEY))
            }
        );
    }

    #[test]
    fn pin_claim_construction_rejects_keyless_and_mis_keyed_claims() {
        assert_eq!(
            PinClaim::new(WorkerRole::Solver, None).expect_err("pin claim must carry its key"),
            PinClaimError::ClaimMissingKey
        );
        assert_eq!(
            PinClaim::new(WorkerRole::Merge, Some(9))
                .expect_err("merge claims must carry MERGE_PIN_KEY"),
            PinClaimError::MergeKeyMismatch
        );
        assert_eq!(
            PinClaim::new(WorkerRole::Solver, Some(MERGE_PIN_KEY))
                .expect_err("the merge key is reserved for the Merge role"),
            PinClaimError::ReservedMergeKey
        );
        assert_eq!(
            PinClaim::new(WorkerRole::SimDriver, Some(2))
                .expect_err("a pooled claim carries no pin key"),
            PinClaimError::UnexpectedPinKey
        );
    }

    #[test]
    fn t1_is_blocked_by_a_cordoned_posture_for_deferrable_roles() {
        for role in [
            WorkerRole::PoolStateUpdater,
            WorkerRole::Registrar,
            WorkerRole::Verifier,
        ] {
            let rejected = transition(
                SlotState::Idle,
                Transition::Lease {
                    claim: claim(role, None),
                },
                BLOCKS,
            )
            .expect_err("cordon blocks deferrable intake");
            assert_eq!(rejected.reason, RejectionReason::PostureBlocksIntake);
        }
        // Never / SimPool classes still lease (sim is intake-floored, not
        // blocked; the floor is host bookkeeping, not an FSM row).
        for (role, key) in [
            (WorkerRole::SimDriver, None),
            (WorkerRole::Resolve, None),
            (WorkerRole::Solver, Some(1)),
            (WorkerRole::Merge, Some(MERGE_PIN_KEY)),
            (WorkerRole::Submitter, None),
        ] {
            transition(
                SlotState::Idle,
                Transition::Lease {
                    claim: claim(role, key),
                },
                BLOCKS,
            )
            .map(|_| ())
            .expect("role leases through cordon");
        }
    }

    #[test]
    fn t2_leased_starts_running_preserving_the_claim_key() {
        let running = transition(
            SlotState::Leased {
                claim: claim(WorkerRole::SimDriver, None),
            },
            Transition::Start { unit: 7 },
            ADMITS,
        )
        .expect("T2");
        assert_eq!(
            running,
            SlotState::Running {
                claim: claim(WorkerRole::SimDriver, None)
            }
        );

        let pinned_walk = transition(
            SlotState::Leased {
                claim: claim(WorkerRole::Solver, Some(3)),
            },
            Transition::Start { unit: 11 },
            ADMITS,
        )
        .expect("T2 pin-claim start");
        assert_eq!(
            pinned_walk,
            SlotState::Running {
                claim: claim(WorkerRole::Solver, Some(3))
            },
            "T2 must preserve the claimed pin key into Running"
        );
    }

    #[test]
    fn t2_starts_a_granted_unit_even_under_cordon() {
        // The posture gates INTAKE (T1), never the start of an already-
        // granted unit: a cordon publishing between the T1 lease and the
        // T2 start must not strand the grant (its only other exit is the
        // T7 shed). Flap-window regression (prod: `grant start (T2)`
        // PostureBlocksIntake → stranded intake receipt pipe → abort).
        let running = transition(
            SlotState::Leased {
                claim: claim(WorkerRole::Registrar, None),
            },
            Transition::Start { unit: 1 },
            BLOCKS,
        )
        .expect("a granted unit always starts — cordon sheds, never strands");
        assert_eq!(
            running,
            SlotState::Running {
                claim: claim(WorkerRole::Registrar, None)
            }
        );
    }

    #[test]
    fn t3_solver_walk_pins_to_its_bin_key() {
        let pinned = transition(
            SlotState::Running {
                claim: claim(WorkerRole::Solver, Some(5)),
            },
            Transition::CompleteToPinned,
            ADMITS,
        )
        .expect("T3");
        assert_eq!(
            pinned,
            SlotState::Pinned {
                claim: pinned_claim(WorkerRole::Solver, 5)
            }
        );
    }

    #[test]
    fn a_keyless_solver_claim_is_unrepresentable() {
        // A Solver claim can only be built with a real bin key (the merge key
        // reserved for Merge), so T3's completion needs no key re-check.
        assert_eq!(
            PinClaim::new(WorkerRole::Solver, None).expect_err("T3 claim needs its key"),
            PinClaimError::ClaimMissingKey
        );
        assert_eq!(
            PinClaim::new(WorkerRole::Solver, Some(MERGE_PIN_KEY))
                .expect_err("a Solver claim never shares the merge key"),
            PinClaimError::ReservedMergeKey
        );
    }

    #[test]
    fn t4_merge_pins_to_the_single_merge_key() {
        let pinned = transition(
            SlotState::Running {
                claim: claim(WorkerRole::Merge, Some(MERGE_PIN_KEY)),
            },
            Transition::CompleteToPinned,
            ADMITS,
        )
        .expect("T4");
        assert_eq!(
            pinned,
            SlotState::Pinned {
                claim: pinned_claim(WorkerRole::Merge, MERGE_PIN_KEY)
            }
        );
    }

    #[test]
    fn t4_rejects_re_pinning_another_role() {
        // Only the pinnable roles convert Running → Pinned; a complete on
        // any other role must go to Idle (T5), never to a pin.
        for role in [
            WorkerRole::SimDriver,
            WorkerRole::Resolve,
            WorkerRole::Registrar,
        ] {
            let rejected = transition(
                SlotState::Running {
                    claim: claim(role, None),
                },
                Transition::CompleteToPinned,
                ADMITS,
            )
            .expect_err("only pinnable roles reach Pinned");
            assert_eq!(rejected.reason, RejectionReason::NoLegalRow, "{role:?}");
        }
    }

    #[test]
    fn t5_pooled_roles_return_to_idle() {
        for role in [
            WorkerRole::SimDriver,
            WorkerRole::Resolve,
            WorkerRole::PoolStateUpdater,
        ] {
            let idle = transition(
                SlotState::Running {
                    claim: claim(role, None),
                },
                Transition::CompleteToIdle,
                ADMITS,
            )
            .expect("T5");
            assert_eq!(
                idle,
                SlotState::Idle,
                "{role:?} must return to the pooled set"
            );
        }
    }

    #[test]
    fn t5_rejects_running_to_idle_for_pinned_roles() {
        // worker-fleet.md §3.3 illegal: `Running → Idle` mid-unit for the pinned roles —
        // Solver must complete to Pinned (T3), Merge to its pin (T4).
        for (role, key) in [
            (WorkerRole::Solver, Some(1)),
            (WorkerRole::Merge, Some(MERGE_PIN_KEY)),
        ] {
            let rejected = transition(
                SlotState::Running {
                    claim: claim(role, key),
                },
                Transition::CompleteToIdle,
                ADMITS,
            )
            .expect_err("pinned roles never drop straight to Idle");
            assert_eq!(rejected.reason, RejectionReason::NoLegalRow);
        }
    }

    #[test]
    fn t6_pinned_slots_take_the_next_cycle_unit_same_key() {
        let running = transition(
            SlotState::Pinned {
                claim: pinned_claim(WorkerRole::Solver, 5),
            },
            Transition::Start { unit: 42 },
            ADMITS,
        )
        .expect("T6");
        assert_eq!(
            running,
            SlotState::Running {
                claim: claim(WorkerRole::Solver, Some(5))
            },
            "T6 keeps the pin key: the pin IS the key"
        );
    }

    #[test]
    #[expect(clippy::panic)] // the failure message carries role and rejection
    fn t6_admits_every_v1_pinnable_role_under_cordon() {
        // No v1 role is both pinnable and deferrable, so T6 has no posture
        // guard; a future role that becomes both trips this assert and needs
        // the T6 cordon row that this test names.
        for role in ALL_ROLES.into_iter().filter(|role| role.is_pinnable()) {
            assert_ne!(
                role.cordon_class(),
                CordonClass::Deferrable,
                "{role:?} is both pinnable and deferrable; T6 needs a cordon guard"
            );
            let key = if role == WorkerRole::Merge {
                MERGE_PIN_KEY
            } else {
                1
            };
            let running = transition(
                SlotState::Pinned {
                    claim: pinned_claim(role, key),
                },
                Transition::Start { unit: 2 },
                BLOCKS,
            )
            .unwrap_or_else(|rejected| {
                panic!("{role:?} pin continuation rejected under cordon: {rejected:?}")
            });
            assert_eq!(
                running,
                SlotState::Running {
                    claim: claim(role, Some(key)),
                },
                "{role:?} pin continuation keeps its key under cordon"
            );
        }
    }

    #[test]
    fn t7_running_units_drain_under_cordon() {
        for (role, key) in [
            (WorkerRole::SimDriver, None),
            (WorkerRole::Solver, Some(1)),
            (WorkerRole::Merge, Some(MERGE_PIN_KEY)),
            (WorkerRole::PoolStateUpdater, None),
        ] {
            let draining = transition(
                SlotState::Running {
                    claim: claim(role, key),
                },
                Transition::BeginDraining,
                ADMITS,
            )
            .expect("T7");
            assert_eq!(draining, SlotState::Draining { role }, "{role:?}");
        }
    }

    #[test]
    fn t8_draining_completes_to_idle() {
        let idle = transition(
            SlotState::Draining {
                role: WorkerRole::SimDriver,
            },
            Transition::DrainComplete,
            ADMITS,
        )
        .expect("T8");
        assert_eq!(idle, SlotState::Idle);
    }

    #[test]
    fn t8_draining_rejects_new_work() {
        // worker-fleet.md §3.3 illegal: Draining takes nothing new — no Start, no Lease.
        for t in [
            Transition::Start { unit: 1 },
            Transition::Lease {
                claim: claim(WorkerRole::SimDriver, None),
            },
        ] {
            let rejected = transition(
                SlotState::Draining {
                    role: WorkerRole::SimDriver,
                },
                t,
                ADMITS,
            )
            .expect_err("Draining takes nothing new");
            assert_eq!(rejected.reason, RejectionReason::NoLegalRow);
        }
    }

    #[test]
    fn t9_pin_release_is_epoch_boundary_only() {
        let ok = transition(
            SlotState::Pinned {
                claim: pinned_claim(WorkerRole::Solver, 5),
            },
            Transition::ReleasePin,
            admits(true),
        )
        .expect("T9 at epoch boundary");
        assert_eq!(ok, SlotState::Idle);

        let rejected = transition(
            SlotState::Pinned {
                claim: pinned_claim(WorkerRole::Solver, 5),
            },
            Transition::ReleasePin,
            admits(false),
        )
        .expect_err("T9 mid-cycle is illegal");
        assert_eq!(rejected.reason, RejectionReason::MidCyclePin);
    }

    #[test]
    fn t9_never_re_keys_in_place() {
        // worker-fleet.md §3.3 illegal: Pinned(Solver, k) → Pinned(Solver, k') — re-keying
        // is T9 then T1. There is no CompleteToPinned from Pinned, and any
        // other move from Pinned must go through Start (T6) or ReleasePin.
        let rejected = transition(
            SlotState::Pinned {
                claim: pinned_claim(WorkerRole::Solver, 1),
            },
            Transition::CompleteToPinned,
            ADMITS,
        )
        .expect_err("re-keying in place is illegal");
        assert_eq!(rejected.reason, RejectionReason::NoLegalRow);
    }

    #[test]
    fn illegal_idle_to_running_is_rejected() {
        // worker-fleet.md §3.3: lease required — there is no direct Idle → Running.
        for t in [
            Transition::Start { unit: 1 },
            Transition::CompleteToPinned,
            Transition::CompleteToIdle,
            Transition::BeginDraining,
            Transition::DrainComplete,
            Transition::ReleasePin,
        ] {
            let rejected =
                transition(SlotState::Idle, t, admits(true)).expect_err("Idle only moves via T1");
            assert_eq!(rejected.reason, RejectionReason::NoLegalRow, "{t:?}");
        }
    }

    #[test]
    fn illegal_non_t1_moves_from_idle_and_pinned_and_draining() {
        for from in [
            SlotState::Idle,
            SlotState::Draining {
                role: WorkerRole::Resolve,
            },
        ] {
            for t in [
                Transition::CompleteToPinned,
                Transition::CompleteToIdle,
                Transition::ReleasePin,
            ] {
                let rejected = transition(from, t, admits(true))
                    .expect_err("coverage: no row allows {t:?} from {from:?}");
                assert_eq!(rejected.reason, RejectionReason::NoLegalRow);
            }
        }
        for t in [
            Transition::CompleteToIdle,
            Transition::BeginDraining,
            Transition::DrainComplete,
        ] {
            let rejected = transition(
                SlotState::Pinned {
                    claim: pinned_claim(WorkerRole::Merge, MERGE_PIN_KEY),
                },
                t,
                admits(true),
            )
            .expect_err("pinned merges only Start (T6) or ReleasePin (T9)");
            assert_eq!(rejected.reason, RejectionReason::NoLegalRow, "{t:?}");
        }
    }

    #[test]
    fn role_and_in_flight_projections_agree() {
        assert_eq!(SlotState::Idle.role(), None);
        for role in ALL_ROLES {
            let (key, pinned_state) = match role {
                WorkerRole::Solver => (Some(1), Some(pinned_claim(role, 1))),
                WorkerRole::Merge => (Some(MERGE_PIN_KEY), Some(pinned_claim(role, MERGE_PIN_KEY))),
                _ => (None, None),
            };
            let mut states = vec![
                SlotState::Leased {
                    claim: claim(role, key),
                },
                SlotState::Running {
                    claim: claim(role, key),
                },
                SlotState::Draining { role },
            ];
            if let Some(claim) = pinned_state {
                states.push(SlotState::Pinned { claim });
            }
            for state in states {
                assert_eq!(state.role(), Some(role));
            }
        }
        assert!(SlotState::Running {
            claim: claim(WorkerRole::Solver, Some(1)),
        }
        .holds_in_flight());
        assert!(!SlotState::Idle.holds_in_flight());
        assert!(!SlotState::Draining {
            role: WorkerRole::Solver,
        }
        .holds_in_flight());
    }
}
