//! The role-switching worker fleet core.
//!
//! One generalized, bounded worker fleet whose workers **switch roles** —
//! hosting every execution resource the bot needs.
//!
//! - [`role`] — the sized `WorkerRole` enum (`ALL_ROLES`), its cordon classes
//!   and pin classes (`docs/architecture/worker-fleet.md` §3.1).
//! - [`slot`] — worker-slot states and the T1–T9 legal-transition table;
//!   every off-table move is a loud, typed rejection (worker-fleet.md §3.2–3.3).
//! - [`budget`] — `FleetBudget`, the single budget authority bounding the
//!   SUM of every consumer's declared peak share against the cgroup quota
//!   (worker-fleet.md §5), with floor-allocation of the fractional quota.
//! - [`quota`] — the fleet-local fractional (pre-ceil) cgroup-quota
//!   detector: `floor`-allocation's input `Q` (see `budget`).
//! - [`posture`] — the `Nominal ⇄ Cordoned` posture FSM consuming
//!   `cpu_budget::cgroup_throttle_delta` deltas; typed, tunable thresholds
//!   (worker-fleet.md §6).
//! - [`dispatcher`] — per-role bounded queues, sim-before-solve lease
//!   precedence, and the slot host that grants leases only along the
//!   T-table (worker-fleet.md §3–§4).
//! - [`lane`] — the `LaneCtx` / `EscalationPort` seat-context seam every
//!   seat host consumes.
//! - [`plan`] — `FleetPlan`, the boot-time binding and tier authority over
//!   `FleetBudget`.
//! - [`gauges`] — per-role busy/idle gauge surface for the activation
//!   dashboard (the `instruments.rs` mirror seam), plus worker-census
//!   self-registration of fleet slots (worker-fleet.md §7).
//!
//! Engine-agnostic by construction: it depends on `degenbot-core`
//! (`cpu_budget` + `worker_census`) and `degenbot-config` ONLY, with no pyo3
//! dependency — simulation never round-trips Python and the FFI is crossed
//! only for runtime/startup concerns (worker-fleet.md §8).
//!
//! Design: docs/architecture/worker-fleet.md

pub mod budget;
pub mod dispatcher;
pub mod gauges;
pub mod lane;
pub mod plan;
pub mod posture;
pub mod quota;
pub mod role;
pub mod slot;
