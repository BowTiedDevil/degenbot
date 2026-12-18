//! The candidate-simulation fan-out + categorization.
//!
//! Owns the dispatch contract end to end: the per-block candidate fan-out over
//! the candidates the crate-internal `admission` pass admits, the categorization
//! into gas-profitable / gas-unprofitable / exception tallies, and the
//! suppression bookkeeping the next block's skip reads.
//!
//! This is the concurrency orchestration that owns the GIL release + the
//! tokio fan-out over the per-path [`simulate_path_on_evm`] leaf. Owning
//! the fan-out in Rust releases the GIL across the per-tx sim RPCs
//! (ADR-005 — "Python is the cockpit, Rust is the engine").
//!
//! # Ownership
//!
//! - **This leaf** — the fan-out + categorization: simulate the admitted
//!   candidates, then tally them pure-int into the three categories.
//! - **Consumed, not re-ported** — [`degenbot_submission::PathSuppression`]
//!   (`record_success`/`record_failure`/`is_suppressed`/
//!   `total_suppressed` + `PATH_SUPPRESS_THRESHOLD`).
//! - **`admission`** (crate-internal) — the pre-simulation policy: the stamping
//!   suppression read, divergence, fee-on-transfer, thin margin, staleness,
//!   the optional order-index reorder, and the cap. Its drop tally feeds this
//!   outcome's per-stage counters.
//! - **The driver's** — the `[sim] ... by reason: {breakdown}` summary log
//!   rendering (`format_failure_breakdown`). This leaf exposes the tally as a
//!   typed [`FailBuckets`] (re-exported from `simulator` at this crate's root)
//!   and the companion renders it.
//!
//! # The BAL delta storage opt-in
//!
//! A `DeltaDispatchConfig` on the session's warm cache turns on ONE alternative
//! storage representation for the fan-out: a BAL delta generation
//! (`DeltaHub`) instead of the per-anchor `StorageMemo`. The anchor site
//! resolves the choice once per fan-out
//! (`degenbot_simulation::sim::evm2::warm_code_cache::select_dispatch_storage`)
//! BEFORE any candidate runs.
//!
//! - OFF — the default, and the shipped posture — is the legacy lane
//!   unchanged: the work item's exact solve anchor, the ONE prefetch batch, and
//!   the same telemetry, with no BAL request anywhere.
//! - ON ASKS the session's one `BalHeadDriver` what the work item's exact solve
//!   anchor answers (no header read: the identity arrived with the work).
//!   The selection queries; it never delivers, prepares, applies, or claims a
//!   preparation. That work belongs to the session's canonical-head pipeline,
//!   which runs on the pump's accepted-header edge — off every fan-out's path.
//!   A fan-out at the exact head whose preparation is in flight JOINS that
//!   existing preparation and waits for its terminal result, then re-reads the
//!   exact anchor. A head that settled READY answers candidate reads through
//!   its `DeltaHub` and pays NO prefetch batch; an abandoned preparation, a
//!   superseded, settle-cold (unreadable, lineage-refused), or never-delivered
//!   head leaves the fan-out on the legacy lane with the reason reported on
//!   `degenbot.dispatch.storage{mode,reason}` and the `fan-out storage
//!   selection` diag line, and serves no parent value.
//!
//! The first head after enabling has no installed parent, so it settles cold
//! (lineage-refused) once; every consecutive head after it carries, and a
//! repeated fan-out at one exact anchor shares the one settled generation and
//! repeats no BAL work. Nothing else moves: the fan-out order, the candidate
//! execution, and the verdict are the flag's invariant, and the RPC fallback
//! stays the authority for every word the selected view does not hold.
//!
//! # Two entries, one simulation body
//!
//! [`dispatch_profitable_results`] is the RAW standalone leaf: it runs the whole
//! admission pipeline (`stamping suppression -> divergence -> fee-on-transfer ->
//! thin margin -> staleness -> optional order-index reorder -> cap`) and then
//! simulates. [`dispatch_admitted_profitable_results`] is the PRE-ADMITTED leaf
//! the registry fan-out's pre-admitted entry reaches: the caller already ran
//! [`crate::project_early_admission`] — the early half of the same policy, the
//! pre-selection staleness gate included — and transported
//! [`AdmittedCandidate`]s, so the leaf re-reads the policy AUTHORITATIVELY
//! (`stamping suppression -> divergence -> fee-on-transfer -> staleness ->
//! optional order-index reorder -> same-cap truncation`) before simulating.
//!
//! Both leaves hand their survivors to the SAME private simulation body
//! (`simulate_leaf`) — the fan-out, the categorization, the divergence/FoT
//! feedback, the suppression recording, and the sorting have one
//! implementation, and `leaf_outcome` maps a pass' drop tally to
//! [`DispatchOutcome`] once. Only the pass in front of the simulation differs.
//!
//! # Attribution: one `fanout` identifier per fan-out
//!
//! [`dispatch_profitable_results`] mints one identifier per dispatch
//! (`degenbot_simulation::sim::sim_metrics::next_fanout_id`) and echoes it on
//! every row that fan-out emits: the `fan-out storage selection` row, the
//! `storage prefetch` row, the `[sim] cands=` delta summary, and each candidate's
//! `fanout-trace` row. The four row families fire at different seams, so the
//! identifier is what lets a capture join them — and because it is minted HERE,
//! the inline hook re-quote arm's equally shaped trace rows carry no
//! identifier at all and stay unattributed.

use std::sync::{Arc, Mutex};

use degenbot_execution::CandidateId;
use degenbot_submission::PathSuppression;
use degenbot_substrate::state_lock::StateLock;
use degenbot_substrate::BotState;
use parking_lot::RwLock;

use crate::admission;
use crate::admission::AdmittedCandidate;
use crate::identity::{duplicate_candidate_id, DispatchRefusal};
use crate::{FeeOnTransferRegistry, PoolDivergence, SimulateContext};

mod categorize;
mod fanout;
mod feedback;
mod outcome;
mod v2_trace;

pub use outcome::{is_gas_profitable, read_set, verdicts, DispatchOutcome, MIN_PROFIT_NET};

use categorize::categorize_sim_results;
use fanout::{compose_capital_plan, simulate_fanout};
use feedback::{
    record_divergence_feedback, record_fot_successes, record_fot_suspicions,
    record_suppression_outcomes, sort_by_net_profit,
};

// The candidate vocabulary is owned by the neutral `candidate` module, so the
// admission pass and this leaf depend on one definition instead of on each
// other. These are its published `degenbot_arbitrage::dispatch::*` spellings
// (and, through them, the crate root's).
pub use crate::candidate::{DispatchCandidate, SolveStep};

// The pre-simulation leaf helpers live in the crate-internal `admission` module
// but keep their published `degenbot_arbitrage::dispatch::*` paths (and, through
// them, the crate root's): the module boundary is an implementation fact, not a
// consumer-visible one.
pub use crate::admission::{
    candidate_is_stale, filter_thin_margin_results, StaleRefusal, BPS_DENOM,
    MAX_SIMULATE_CONCURRENT,
};

/// Fan out [`simulate_path_on_evm`] over the candidates the admission policy
/// admitted, gather with exception tolerance, and categorize into
/// gas-profitable / gas-unprofitable / exception.
///
/// This is the RAW standalone entry: it applies the whole admission pipeline,
/// in the standalone order, to whatever it is handed. A caller that has already
/// applied its own admission projection transports its survivors to the
/// pre-admitted entry ([`crate::dispatch_admitted_across_deployments`]) instead,
/// whose leaf finalizes them and reaches this same simulation body.
///
/// Pipeline: [`admission::admit`] runs the whole pre-simulation policy in one
/// pass — the stamping suppression read (the retry-interval logic is owned by
/// [`PathSuppression`]), pool divergence, fee-on-transfer, the thin-margin
/// floor, and candidate staleness, then the optional order-index reorder and
/// the cap; its typed outcome carries the per-stage drop counters this outcome
/// mirrors. The survivors go to `simulate_leaf`, which owns every phase after
/// admission. A failed candidate is counted and skipped, never propagated: one
/// broken path must not sink a batch.
///
/// `bot_state` is `Option` so that empty / pre-filtered-to-empty input (which
/// short-circuits after admission) need not construct an engine; the `None`
/// arm is the unreachable anti-pattern guard for non-empty input without a
/// [`BotState`] (ADR-019 D1 makes the in-process evm2 path the sole executor).
///
/// `ctx` is the shared [`SimulateContext`] (provider, addresses, warmup,
/// block context — see [`simulate_path_on_evm`]). `path_suppression` is
/// mutated in place for the admission stage + the outcome recording.
///
/// # Categorization contract (`docs/architecture/parity-gate.md`)
///
/// The categorization buckets, the pre-filter drops and the suppression
/// transitions are the dispatch contract: a candidate that returns a result and
/// one that reverts are tallied apart, and a path's suppression state moves only
/// on those outcomes. The `[sim] N candidates: X ok (Y profitable, Z below
/// threshold), W failed, V exceptions` summary is the driver's to render; this
/// leaf returns the typed [`DispatchOutcome`].
///
/// # Failure model
///
/// Every per-path failure (revert / no-profit / rpc-failed / int128-overflow)
/// is tallied into `outcome.fail_buckets` + recorded as a per-candidate
/// [`SimFailure`] — no SIMULATION verdict propagates as an `Err`. The
/// `exception_count` field captures `simulate_path_on_evm` `Err` returns (the
/// rare defensive `?` on the execute() ABI encode), counted not propagated.
///
/// # Errors
///
/// [`DispatchRefusal::DuplicateCandidateId`] for an input set that carries one
/// [`CandidateId`] twice. The identity is a ROW identity (see
/// [`crate::identity`]), so the check runs FIRST — before the census instrument
/// and before any admission stage — and a refusal spends no suppression retry
/// stamp, no divergence/fee-on-transfer tally, and no simulation. Silently
/// keeping one of the two rows is never the answer: the caller would never
/// learn which of its candidates ran.
///
/// # Panics
///
/// Panics if the `path_suppression`, `pool_divergence`, or `fot_registry` mutex
/// is poisoned (a peer task panicked while holding it). Each is locked ONLY at
/// a synchronous bookend — the admission pass (`admission::admit`) and
/// the outcome recording / divergence / FoT feedback below — and no `.await` is
/// ever held under a guard, so a poison indicates a bug in a sibling task (the
/// arcs are shared with the submission seam's accessors; never locked across an
/// `.await`).
#[expect(clippy::too_many_arguments)] // faithful dispatch seam
pub fn dispatch_profitable_results(
    candidates: Vec<DispatchCandidate>,
    ctx: &SimulateContext<'_>,
    path_suppression: &Arc<Mutex<PathSuppression>>,
    current_block: u64,
    min_profit_margin_bps: u64,
    // The per-pool solver-divergence memo. Parallels
    // `path_suppression` — a standalone `Arc<Mutex<PoolDivergence>>` (NOT
    // composed into the `Dispatcher`) so the sim seam locks it directly at
    // the admission skip and the divergence feedback, never across the
    // fan-out `.await`s. The skip drops candidates routing through a pool
    // flagged `SolverCalc` within the decay window; the feedback records
    // divergence for `SolverCalc` failures' diverging hops so the NEXT
    // block's skip drops them.
    pool_divergence: &Arc<Mutex<PoolDivergence>>,
    // The per-token fee-on-transfer registry. Parallels
    // `pool_divergence` — a standalone `Arc<Mutex<FeeOnTransferRegistry>>`
    // (NOT composed into the `Dispatcher`) so the sim seam locks it directly
    // at the admission skip, the suspicion feedback, and the success
    // recording, never across the fan-out `.await`s. The skip drops
    // candidates whose any hop's input token is FoT-confirmed; the feedback
    // records suspicions for FoT-suspected failures; the success recording
    // feeds the 0-success disambiguator (a token that ever succeeds is not
    // FoT — the fee always shorts the input).
    fot_registry: &Arc<Mutex<FeeOnTransferRegistry>>,
    // The fan-out routes each candidate through the in-process evm2 sim
    // over the borrowed `&BotState` via a per-block shared `Evm2BlockSimHandle`
    // (Tier 1), the sole executor (ADR-019 D1). The `Arc<RwLock<BotState>>`
    // is the engine's shared state owner (ADR-003); a per-block read guard is
    // taken for the serial loop. The sync DB bridge's `block_on` uses
    // `tokio::task::block_in_place` under a multi-threaded runtime, so the
    // in-process sim's blocking RPC cold-miss path does not deadlock against
    // the pump's worker pool. `Option` (not required) so that empty /
    // pre-filtered-to-empty input — which never reaches this param at all
    // (the leaf's `is_empty()` short-circuit) — need not wire an engine;
    // the `None` arm below is the unreachable guard for non-empty input
    // without a `BotState`.
    bot_state: Option<Arc<StateLock<BotState>>>,
    // The cross-block persistent bytecode + account-existence cache
    // (`WarmCodeCacheInner`, the Option-A layer). Required by the
    // `Evm2BlockSimHandle` build (the `None` arm is unreachable — see `bot_state`).
    // The `Arc` clones cheaply into this async fn's future; the engine owner
    // (`PyArbitrageEngine` / standalone `Bot`) holds it for the engine's
    // life. If `Some(bot_state)` arrives with `None` warm_cache (a caller
    // wiring gap), a fresh `WarmCodeCacheInner::shared_default()` is
    // constructed per call — a safe degradation to Tier-1-only behavior (no
    // cross-block persistence, no panic). The FFI seam sets both from the
    // same `engine` arg, so the gap is unreachable in production.
    warm_cache: Option<
        Arc<RwLock<degenbot_simulation::sim::evm2::warm_code_cache::WarmCodeCacheInner>>,
    >,
) -> Result<DispatchOutcome, DispatchRefusal> {
    refuse_duplicate_candidate_ids(&candidates)?;

    let pre_filter_count = candidates.len();
    // Candidates entering the fan-out (pre-filter sizes summed; the
    // per-stage drop counts live on `DispatchOutcome` for the logs).
    degenbot_bot::instruments::record(degenbot_bot::instruments::CensusEvent::CandidatesEntered {
        n: u64::try_from(pre_filter_count).unwrap_or(u64::MAX),
        arm: "fanout",
    });

    // 1-4. Pre-simulation admission — the ONE home of the policy sequence:
    //      the stamping suppression read, pool divergence, fee-on-transfer, the
    //      thin-margin floor, and candidate staleness, then the optional
    //      order-index reorder and the `MAX_SIMULATE_CONCURRENT` cap. The pass
    //      holds each registry lock in a synchronous bookend scope (never
    //      across the fan-out `.await`, so the future stays `Send`), and its
    //      typed outcome carries the per-stage drop counters below.
    let admitted = admission::admit(
        candidates,
        &admission::AdmissionPolicy {
            suppression: path_suppression,
            divergence: pool_divergence,
            fee_on_transfer: fot_registry,
            bot_state: bot_state.as_deref(),
            current_block,
            min_profit_margin_bps,
        },
    )?;
    let outcome = leaf_outcome(admitted.skips, admitted.admitted.len());
    simulate_leaf(
        admitted.admitted,
        outcome,
        LeafInputs {
            ctx,
            path_suppression,
            current_block,
            pool_divergence,
            fot_registry,
            bot_state,
            warm_cache,
        },
    )
}

/// Finalize PRE-ADMITTED candidates against the live policy state, then
/// simulate them — the pre-admitted fan-out's leaf
/// ([`crate::dispatch_admitted_across_deployments`]).
///
/// The caller's assembly already ran [`crate::project_early_admission`] — the
/// non-stamping half of this policy (divergence, fee-on-transfer, thin margin,
/// its per-lane cap) and the pre-selection staleness gate — and transported
/// every survivor as an [`AdmittedCandidate`]. This leaf's finalization is the
/// AUTHORITATIVE half of the same policy, in the fixed pre-admitted order:
///
/// `stamping suppression -> divergence -> fee-on-transfer -> staleness ->
/// optional order-index reorder -> same-cap truncation -> simulation`
///
/// Nothing here trusts the caller's admission: a ledger, memo, or registry that
/// moved between admission and this call drops the candidate with the matching
/// per-stage counter, exactly as [`dispatch_profitable_results`] would, and a
/// retry-due candidate is stamped even when a later final stage drops it. The
/// thin-margin floor has no stage here (it belongs to the caller's early
/// admission), so `thin_dropped` is always `0` and no defensive second pass is
/// invented for it.
///
/// Simulation, categorization, the divergence/FoT feedback, the suppression
/// outcome recording, and the sorting are the SAME body
/// [`dispatch_profitable_results`] runs — one simulation implementation, two
/// entry orders.
///
/// # Errors
///
/// [`DispatchRefusal::DuplicateCandidateId`] for a transported set that carries
/// one [`CandidateId`] twice, checked before finalization touches a ledger (see
/// [`crate::identity`]). The registry entry
/// ([`crate::dispatch_admitted_across_deployments`]) checks the same rule before
/// the target-selection walk composes anything; the check here is the invariant
/// of the simulation body itself, so no future caller can reach it with a set
/// the lanes could not tell apart.
///
/// # Panics
///
/// Panics if a policy mutex is poisoned — the same loud failure the raw
/// standalone leaf has.
#[expect(clippy::too_many_arguments)] // the leaf's shared simulation inputs
pub(crate) fn dispatch_admitted_profitable_results(
    admitted: Vec<AdmittedCandidate>,
    ctx: &SimulateContext<'_>,
    path_suppression: &Arc<Mutex<PathSuppression>>,
    current_block: u64,
    // The per-pool solver-divergence memo: re-read here, so a pool flagged
    // after admission drops its candidates before simulation.
    pool_divergence: &Arc<Mutex<PoolDivergence>>,
    // The per-token fee-on-transfer registry, re-read for the same reason.
    fot_registry: &Arc<Mutex<FeeOnTransferRegistry>>,
    // The engine's shared state owner — the staleness gate's final read.
    bot_state: Option<Arc<StateLock<BotState>>>,
    // The cross-block bytecode cache the shared simulation body builds its
    // handle with (see [`dispatch_profitable_results`]).
    warm_cache: Option<
        Arc<RwLock<degenbot_simulation::sim::evm2::warm_code_cache::WarmCodeCacheInner>>,
    >,
) -> Result<DispatchOutcome, DispatchRefusal> {
    refuse_duplicate_candidate_ids(admitted.iter().map(AdmittedCandidate::candidate))?;

    let entering = admitted.len();
    // The same census edge the raw leaf emits — the candidates THIS leaf
    // considered, so a migrated caller's metric keeps its meaning.
    degenbot_bot::instruments::record(degenbot_bot::instruments::CensusEvent::CandidatesEntered {
        n: u64::try_from(entering).unwrap_or(u64::MAX),
        arm: "fanout",
    });

    // 1-4. Finalization — the authoritative half of the policy, in the
    //      pre-admitted order. Every lock is a synchronous bookend scope, so no
    //      guard crosses the simulation body below.
    let finalized = admission::finalize(
        admitted,
        &admission::FinalizationPolicy {
            suppression: path_suppression,
            divergence: pool_divergence,
            fee_on_transfer: fot_registry,
            bot_state: bot_state.as_deref(),
            current_block,
        },
    )?;
    let outcome = leaf_outcome(finalized.skips, finalized.admitted.len());
    simulate_leaf(
        finalized.admitted,
        outcome,
        LeafInputs {
            ctx,
            path_suppression,
            current_block,
            pool_divergence,
            fot_registry,
            bot_state,
            warm_cache,
        },
    )
}

/// The raw leaf over a candidate set a TEST fixture built, unwrapped: the test
/// suites assert on an outcome, and the duplicate-identity refusal has its own
/// tests, so a fixture that accidentally repeats an identity fails loudly here
/// instead of skewing an unrelated assertion. Test-only, so the public entry
/// keeps its `Result`.
#[cfg(test)]
#[expect(
    clippy::too_many_arguments,
    clippy::expect_used,
    reason = "the leaf's own signature, forwarded; a fixture that repeats an identity must fail loudly"
)]
fn dispatch_test_leaf(
    candidates: Vec<DispatchCandidate>,
    ctx: &SimulateContext<'_>,
    path_suppression: &Arc<Mutex<PathSuppression>>,
    current_block: u64,
    min_profit_margin_bps: u64,
    pool_divergence: &Arc<Mutex<PoolDivergence>>,
    fot_registry: &Arc<Mutex<FeeOnTransferRegistry>>,
    bot_state: Option<Arc<StateLock<BotState>>>,
    warm_cache: Option<
        Arc<RwLock<degenbot_simulation::sim::evm2::warm_code_cache::WarmCodeCacheInner>>,
    >,
) -> DispatchOutcome {
    dispatch_profitable_results(
        candidates,
        ctx,
        path_suppression,
        current_block,
        min_profit_margin_bps,
        pool_divergence,
        fot_registry,
        bot_state,
        warm_cache,
    )
    .expect("the fixture carries one row per candidate identity")
}

/// Refuse a candidate set that carries one [`CandidateId`] twice — the input
/// check both leaves run before any other stage, because every structure below
/// (the ledger, the divergence/FoT feedback's path join, the suppression outcome
/// recording, and the submit row) is identity-keyed and cannot tell two rows of
/// one identity apart (see [`crate::identity`]).
fn refuse_duplicate_candidate_ids<'a>(
    candidates: impl IntoIterator<Item = &'a DispatchCandidate>,
) -> Result<(), DispatchRefusal> {
    match duplicate_candidate_id(candidates.into_iter().map(|c| c.candidate_id)) {
        Some((candidate_id, occurrences)) => Err(DispatchRefusal::DuplicateCandidateId {
            candidate_id,
            occurrences,
        }),
        None => Ok(()),
    }
}

/// The empty dispatch outcome carrying one pass's per-stage drop counters and
/// the count of candidates that reached simulation — the same mapping for both
/// entries, so the two can never report a drop differently.
fn leaf_outcome(skips: admission::AdmissionSkips, candidate_count: usize) -> DispatchOutcome {
    DispatchOutcome {
        suppressed_count: skips.suppressed,
        thin_dropped: skips.thin_margin,
        divergent_dropped: skips.divergent,
        fot_dropped: skips.fee_on_transfer,
        stale_dropped: skips.stale,
        cap_dropped: skips.cap,
        candidate_count,
        ..DispatchOutcome::default()
    }
}

/// The policy state, engine handles, and block facts ONE leaf simulates with.
///
/// Both entries build one after their own pass (admission for the raw
/// standalone leaf, finalization for the pre-admitted one), so the simulation,
/// categorization, feedback, recording, and sorting below have exactly one
/// implementation.
struct LeafInputs<'a> {
    /// The block-wide facts and the deployment this lane simulates against.
    ctx: &'a SimulateContext<'a>,
    /// The retry-interval ledger — the outcome-recording bookend's target.
    path_suppression: &'a Arc<Mutex<PathSuppression>>,
    /// The block this fan-out runs at.
    current_block: u64,
    /// The per-pool solver-divergence memo — the feedback bookend's target.
    pool_divergence: &'a Arc<Mutex<PoolDivergence>>,
    /// The per-token fee-on-transfer registry — the feedback + success
    /// recording bookend's target.
    fot_registry: &'a Arc<Mutex<FeeOnTransferRegistry>>,
    /// The engine's shared state owner (see [`dispatch_profitable_results`]).
    bot_state: Option<Arc<StateLock<BotState>>>,
    /// The cross-block bytecode cache (see [`dispatch_profitable_results`]).
    warm_cache:
        Option<Arc<RwLock<degenbot_simulation::sim::evm2::warm_code_cache::WarmCodeCacheInner>>>,
}
/// Simulate `candidates` with `inputs`, then categorize, feed back, record, and
/// sort them into `outcome`.
///
/// Every phase below consumes the one before it, so their order is a signature,
/// not a convention.
fn simulate_leaf(
    candidates: Vec<DispatchCandidate>,
    mut outcome: DispatchOutcome,
    inputs: LeafInputs<'_>,
) -> Result<DispatchOutcome, DispatchRefusal> {
    let LeafInputs {
        ctx,
        path_suppression,
        current_block,
        pool_divergence,
        fot_registry,
        bot_state,
        warm_cache,
    } = inputs;

    // The per-candidate `PathInfo` join map: the post-fan-out feedback
    // (divergence + FoT attribution) and the success recording re-derive a
    // hop's key from it — the V4 `CapturedSwap.emitter` is the shared
    // PoolManager, useless for per-pool attribution. Only admitted candidates
    // can be simulated, so only they need an entry. Its key is the solver
    // path id, and one identity per row (enforced by both leaves' entry check)
    // means two rows can never overwrite each other's entry.
    let path_info_by_id: crate::PathInfoIndex = candidates
        .iter()
        .map(|c| (c.candidate_id.path_id(), c.path_info.clone()))
        .collect();

    // Empty-input short-circuit: with no candidates to simulate, the outcome
    // (all counters already set above) is complete. This avoids requiring a
    // `BotState` for the trivial empty case (suppressed-to-empty / genuinely
    // empty input) — the in-process evm2 path never builds a handle
    // for zero candidates.
    if candidates.is_empty() {
        return Ok(outcome);
    }

    let override_params = compose_capital_plan(&candidates, ctx)?;

    // One id per simulated row: the entry check refused a repeated identity, so
    // the outcome recording moves each candidate's ledger state at most once per
    // pass — a duplicated id could otherwise record both a success and a failure
    // against it, or count one failure twice toward suppression.
    let candidate_ids: Vec<CandidateId> = candidates.iter().map(|c| c.candidate_id).collect();
    let sim_results = simulate_fanout(
        candidates,
        ctx,
        &override_params,
        bot_state,
        warm_cache,
        current_block,
    )?;

    let succeeded_candidate_ids = categorize_sim_results(sim_results, &mut outcome);

    record_divergence_feedback(
        &outcome.failures,
        &path_info_by_id,
        pool_divergence,
        current_block,
    );

    record_fot_suspicions(
        &outcome.failures,
        &path_info_by_id,
        fot_registry,
        current_block,
    );

    record_suppression_outcomes(&candidate_ids, &succeeded_candidate_ids, path_suppression);

    record_fot_successes(
        &candidate_ids,
        &succeeded_candidate_ids,
        &path_info_by_id,
        fot_registry,
        current_block,
    );

    sort_by_net_profit(&mut outcome);

    // Emit the env-gated `[sim-divergence] summary` for this block's dispatch
    // fan-out — the tally of engine-vs-RPC tracked-slot comparisons run
    // inside the sim DB's `get_storage` callback during the sim fan-out
    // above. No-op when the probe is off; when on, logs
    // `slots_compared/divergent_slots/divergent_pairs/divergent_pools`
    // alongside the driver's `[sim]` per-block line. The divergence lines
    // themselves (`[sim-divergence] pool=..`) emit per-mismatch during the
    // fan-out; this is the per-block tally rollup.
    degenbot_simulation::divergence_probe::dump_divergence_summary();

    Ok(outcome)
}

#[expect(clippy::unwrap_used)]
#[cfg(test)]
mod tests;

/// The scripted chain the dispatch-lane suites share with the dispatch-scaling
/// probe: the product-owned support module, aliased for this crate's test build.
#[cfg(test)]
use crate::probe_support::dispatch_probe as probe;

#[cfg(test)]
#[expect(
    clippy::expect_used,
    clippy::panic,
    reason = "the scripted chain and its assertions fail loudly on a broken fixture"
)]
mod delta_dispatch_tests;
