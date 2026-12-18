//! # `degenbot-batch-executor` — the core batch executor
//!
//! ONE engine module owning the per-batch dispatch choreography both
//! first-class consumers drive (glossary: the core dispatch pipeline and the
//! Batch outcome record):
//!
//! 1. **Assembly** ([`assembly`]) — raw solver rows + inline-sim payload rows
//!    are shaped into pre-sim [`DispatchCandidate`]s / [`SubmitCandidate`]s.
//!    ONE identity names at most one live row throughout
//!    (`degenbot_arbitrage::identity`): the sim fan-out refuses a repeated
//!    `CandidateId` before it simulates, and this stage refuses a batch whose
//!    RAW rows would simulate one identity twice or whose PAYLOAD rows would
//!    attach two LIVE submit rows to one identity
//!    ([`AssemblyError::DuplicateCandidateId`]), before any resolve or registry
//!    read — per-row records keep their own provenance, and nothing is silently
//!    deduplicated.
//!    The raw-row checks (empty hops, payload-served, resolve, shape) run here,
//!    and the EARLY half of the pre-sim policy (non-stamping suppression, pool
//!    divergence, fee-on-transfer, thin margin, the input-order per-lane cap,
//!    and the PRE-SELECTION staleness gate) is projected here by its one owner
//!    (`degenbot_arbitrage::project_early_admission`). Every drop it reports
//!    earns a typed [`AssemblyVerdict`], including the cap's (`SkipOverCap`)
//!    and the staleness gate's (`SkipStale`); the survivors leave as the
//!    pre-admitted transport (`degenbot_arbitrage::AdmittedCandidate`), whose
//!    only public construction is that projection.
//! 2. **Simulate** — the survivors ride the core fan-out's PRE-ADMITTED entry
//!    (`degenbot_arbitrage::dispatch_admitted_across_deployments`), whose leaf
//!    finalizes them: it re-reads the same policy state authoritatively
//!    (stamping suppression, divergence, fee-on-transfer, staleness) before the
//!    shared simulation body, so the projection above is evidence about its own
//!    block and never a promise of later admission. Survivors are categorized
//!    into typed [`SimulateVerdict`]s.
//! 3. **Submit** — the joined candidates ride the production submit
//!    orchestration (`degenbot_submission::dispatch_and_submit`) and produce
//!    typed [`SubmitVerdict`]s.
//!
//! The ordered lane (bounded sim fan-out, FIFO submit order = nonce order,
//! loud-abort re-raise in the caller's frame) is
//! [`degenbot_submission::SimSubmitPipeline`] — CONSUMED, not re-implemented.
//!
//! [`session`] is the ONE consume loop above the pipeline: the session's ordered
//! event stream (`Block` → the session block clock, `Batch` → the batch work
//! above) drives the executor, feeds the stall watchdog from actual stream
//! activity, re-raises a leaf failure in the caller's frame before the next
//! enqueue, and closes the session on every exit. Both first-class consumers
//! drive it; their remaining responsibility is pulling the records for
//! display.
//! The module is value-configured ([`executor::ExecutorConfig`]): a driver
//! injects the cap as a plain count, the policy values, and the relay
//! posture — never choreography code. Its product is the stream of
//! [`record::BatchOutcome`] records; a driver's remaining responsibility is
//! display.
//!
//! Stages 1-2 live in ONE owner ([`stage`]): the assembly, the production
//! encoder, and the EVM2 simulation, shaped as `SimStage` over the
//! sim-side handles ([`SimRuntime`]). Two consumers drive that one value — the
//! ordered lane above, and [`probe::ProbeExecutor`], a dedicated
//! NON-SUBMITTING executor whose every call returns its OWN outcome through a
//! correlated channel instead of consuming a shared ordered drain. The probe
//! type has no submit lane, signer, relay, or nonce lease at all: non-submission
//! is a missing field rather than a dry-run flag.
//!
//! Standalone-core constraint (ADR-005): pyo3-free. The pure-Rust consumer
//! (`cargo add degenbot`) and the `PyO3` shell (a thin construction +
//! `next_outcome` + typed-enums seam, ADR-013/ADR-032) drive the same module.

pub mod assembly;
pub mod executor;
pub mod policy;
pub mod probe;
pub mod record;
pub mod row;
pub mod session;
mod stage;

pub use assembly::{
    build_raw_candidate, classify_raw_row, derive_path_pools, join_sim_result,
    merge_payload_results, AssemblyError, JoinSimResultError, MergedPayloadOutcome, PathResolver,
    PayloadArm, RawRowClass,
};
pub use executor::{BatchDrain, BatchExecutor, BatchOutcomeSet, BatchWork, ExecutorConfig};
pub use probe::{ProbeConfig, ProbeError, ProbeExecutor, ProbeOutcome};
pub use stage::SimRuntime;

/// The startup capability refusal [`BatchExecutor::new`] reports when the
/// `simulation.delta_dispatch` opt-in is ON and the endpoint cannot prove BAL
/// capability — an unreadable head or canonical lineage, or an access list that
/// cannot be acquired and decoded
/// ([`degenbot_simulation::sim::evm2::bal_capability`]).
pub use degenbot_bot::telemetry::BlockLineage;
pub use degenbot_simulation::sim::evm2::bal_capability::BalCapabilityError;
pub use policy::{ExecutorPolicy, ExecutorRuntime, ProbeCapital, SubmissionPolicy};
pub use record::{
    AssemblyVerdict, BatchOutcome, FailureDetail, FailureKind, PathInfoView, SimReceipt,
    SimulateVerdict, SubmitVerdict,
};
pub use row::{PayloadFailure, PayloadRow, RawResult};
pub use session::{
    batch_work, payload_row, raw_row, simulated_path, AttachFailure, AttachRefusal, BlockClock,
    ConsumerEnd, ConsumerError, ConsumerErrorKind, ConsumerPolicy, ConsumerReport, EventFeed,
    FeeHistoryPolicy, SessionClock, SessionConsumer, SessionFailure, SessionProgress,
    SessionReport,
};
