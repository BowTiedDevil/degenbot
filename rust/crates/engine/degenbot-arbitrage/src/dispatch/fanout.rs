//! The fan-out phase: the path-aware capital plan ONE batch composes, and the
//! per-block EVM fan-out that answers one simulated row per candidate.
//!
//! Read as two ordered phases. [`compose_capital_plan`] runs BEFORE any EVM
//! state exists and answers the override plan the engine applies; then
//! [`simulate_fanout`] builds ONE per-block `Evm2BlockSimHandle` and simulates
//! each candidate serially on it. The storage-selection, prefetch, and BAL
//! opt-in contract, and the solve-anchor explanation, live on the parent
//! module's docs.

use std::sync::Arc;

use degenbot_core::{diag, op_info};
use degenbot_execution::CandidateId;
use degenbot_simulation::sim::ReadAnchor;
use degenbot_simulation::{ProbeCapital, SimulationOverrideParams};
use degenbot_substrate::state_lock::StateLock;
use degenbot_substrate::BotState;
use parking_lot::RwLock;

use super::v2_trace::v2_calc_trace;
use crate::simulate_path_on_evm_prepared;
use crate::{
    DispatchCandidate, DispatchRefusal, FailBuckets, SimResult, SimulateContext, SimulatePath,
};

/// The exact chain-state read identity one fan-out simulates against.
///
/// The work item's [`crate::SimulationBlock::based_on`] IS the solve anchor
/// (ADR-105 D10): the block identity the solver's state view named, carried as a
/// value. Every simulation read — the RPC batch tag, the per-anchor memo, the
/// prefetch batch, the BAL generation — pins to it, never to the consumer's
/// execution clock, which can be one block ahead and would read pre-update state
/// the solver never saw.
///
/// An item that resolved no exact anchor (a cold-start/registration sweep, a
/// probe) reads at `solved_block` — the promoted block its rows name — through
/// the number-only ingress anchor. That anchor is the pre-fence form: it matches
/// only another number-only observation at the same height, never a hashed solve
/// anchor, so it can neither serve nor be served by an exact branch's memo.
pub(super) fn solve_read_anchor(
    block: &crate::SimulationBlock<'_>,
    solved_block: u64,
) -> ReadAnchor {
    block
        .based_on
        .map_or_else(|| ReadAnchor::unresolved(solved_block), ReadAnchor::from)
}

/// The capital phase: ONE path-aware override plan per fan-out, composed from
/// the candidates this batch can still hand to the EVM, and BEFORE any EVM
/// state exists.
///
/// One plan travels from here through the engine's override application, so the
/// assets installed (self-funded) or stripped (zero-balance) are the ones those
/// candidates name. A production fan-out composes nothing, and clones no path
/// for a plan that would write nothing.
///
/// # Errors
///
/// [`DispatchRefusal::CapitalPlan`] for an asset whose storage layout this build
/// cannot verify: the batch stops here, naming the asset, because simulating it
/// anyway would leave that balance in place and report the resulting revert as
/// if the path had run.
pub(super) fn compose_capital_plan(
    candidates: &[DispatchCandidate],
    ctx: &SimulateContext<'_>,
) -> Result<SimulationOverrideParams, DispatchRefusal> {
    match ctx.deployment.capital() {
        // Production installs and clears nothing, and its plan resolves no
        // asset, so it composes no path list: no candidate is cloned into a
        // `SimulatePath` for a plan that would write nothing.
        ProbeCapital::Production => ctx.deployment.override_params(&[]),
        // A probe posture covers the candidates that can still reach the EVM. A
        // prepared decline was answered by the selection walk and never reaches
        // the EVM, so its assets need no override — an unverifiable token on
        // such a path must not refuse a fan-out that does not run it. An
        // `Accepted` encoding runs as-is and an unencoded (`None`) candidate is
        // composed by the leaf, so both are included; nothing is re-encoded
        // here.
        //
        // A fan-out of NOTHING but prepared declines therefore hands over an
        // empty path list, and the deployment answers it with its own posture
        // bound to its executor and no write: the batch proceeds to the ordinary
        // per-candidate records and no EVM transaction runs for any of them.
        ProbeCapital::SelfFund | ProbeCapital::ZeroBalance => {
            let capital_paths: Vec<SimulatePath> = candidates
                .iter()
                .filter(|candidate| candidate.reaches_simulation())
                .map(DispatchCandidate::to_simulate_path)
                .collect();
            ctx.deployment.override_params(&capital_paths)
        }
    }
    .map_err(|error| DispatchRefusal::CapitalPlan { error })
}

/// One candidate's simulated row: its identity, the failure tallies its own sim
/// recorded, and the sim leaf's answer — `Err` for an unrecoverable RPC
/// failure, which the categorization counts as an exception.
pub(super) type SimulatedCandidate = (CandidateId, FailBuckets, Result<Option<SimResult>, String>);

/// Build ONE per-block `Evm2BlockSimHandle` and simulate each candidate
/// SERIALLY on the shared `&mut evm` (Tier 1), answering one row per
/// candidate in the order it was handed one.
///
/// The cap was applied by the admission pass. The in-process serial path uses a
/// plain `.map().collect()` over the borrowed `&mut evm`: unlike
/// `tokio::spawn`, neither borrows `'static`, so the closure borrows `ctx`
/// for its lifetime and the rows are collected within this call. The
/// `None` arm is the unreachable anti-pattern guard — a non-empty batch
/// without a `BotState` can only be a wiring bug (ADR-019 D1 makes the
/// in-process evm2 path the sole executor).
///
/// # Errors
///
/// [`DispatchRefusal::SimulationHandle`] when the per-block EVM handle cannot
/// be built (the async DB bridge refused: no ambient multi-threaded tokio
/// runtime). A handle-build refusal is never synthesised into one `rpc-failed`
/// row per candidate.
#[expect(clippy::too_many_lines)] // one ordered fan-out pass, read top to bottom
pub(super) fn simulate_fanout(
    candidates: Vec<DispatchCandidate>,
    ctx: &SimulateContext<'_>,
    override_params: &SimulationOverrideParams,
    bot_state: Option<Arc<StateLock<BotState>>>,
    warm_cache: Option<
        Arc<RwLock<degenbot_simulation::sim::evm2::warm_code_cache::WarmCodeCacheInner>>,
    >,
    current_block: u64,
) -> Result<Vec<SimulatedCandidate>, DispatchRefusal> {
    // Snapshot BEFORE the fan-out so the exit log carries this fan-out's
    // cold-fetch/build/sim deltas.
    let lab_before = degenbot_simulation::sim::sim_metrics::snapshot();
    let lab_fanout_started = std::time::Instant::now();
    let fanout_candidate_count = candidates.len();
    // ONE identifier per fan-out, minted here and echoed on every row this
    // fan-out emits: the storage selection, the prefetch batch, the `[sim]`
    // delta summary, and each candidate's `fanout-trace` row. That is what lets
    // a capture join four row families that fire at different seams — and what
    // keeps the inline hook re-quote arm's equally shaped trace rows
    // unattributed instead of borrowing this fan-out's id.
    let fanout_id = degenbot_simulation::sim::sim_metrics::next_fanout_id();
    let sim_results: Vec<SimulatedCandidate> = match bot_state {
        // In-process evm2 path (Tier 1): build ONE per-block EVM
        // (`Evm2BlockSimHandle`) and simulate each candidate SERIALLY on the
        // shared `&mut evm`. The shared `CacheDB` captures the ~50× latency
        // win (benchmark `examples/rpc_cache_fanout.rs` config B vs A): the
        // trigger path pays the cold RPCs, the fan-out hits the warmed cache
        // at ~1 µs p50. Serial (not `buffer_unordered`) because a shared
        // `&mut evm` can't be held across `'static`+`Send` futures — the
        // per-path RPC cold-miss dwarfs the per-path EVM execution, so
        // serial-warm beats parallel-cold. Per-path isolation is the engine's
        // `finalize()` (execute() SSTOREs live in the per-path `State`, never
        // committed to the shared `CacheDB`). `parking_lot`'s read guard is
        // held for the serial loop's duration.
        Some(arc) => {
            // Snapshot the sim anchor under a SHORT read and drop the guard
            // BEFORE any provider I/O: this read guard must never be held
            // across `Evm2BlockSimHandle::build` or the serial sim loop, or
            // every cold-miss fetch parks a `BotState` writer behind it for
            // the whole transport delay. The snapshot is O(pools) scalar
            // words; see `bot_core::SimAnchorState` for the audited surface.
            //
            // ADR-039: the snapshot is an ENUMERATED per-family projection
            // (`project_sim_anchor_scalars`), never an arbitrary-key probe —
            // the arbitrary-key probe paid a ~2.7s guard hold per block
            // through the V3 tick-descent + V4 O(V^2) keccak paths.
            // DO NOT re-point the projection at the arbitrary-key probe, and
            // do not extend this guard across anything below it.
            let anchor = {
                let guard = arc.read_at(degenbot_substrate::state_lock::LockSite::Sim);
                degenbot_substrate::SimAnchorState::snapshot(&guard)
            };
            // The engine `Evm2BlockSimHandle` build takes the block-env primitives
            // + the override params projected from this strategy's
            // `SimulateContext` (ADR-019 D7, decision R — the engine stays
            // generic over strategy config; it never names `SimulateContext`).
            // The shared-EVM sim anchor is the work item's SOLVE anchor
            // (ADR-105 D10): the exact block identity the solver's state view
            // named, carried as a value. Every chain-state read (the RPC tag,
            // the memo, the prefetch batch, the BAL generation) is pinned to
            // it — never to the consumer's execution clock, which can be one
            // block ahead and would fetch pre-update state the solver never
            // saw. An item that resolved no exact anchor (a cold-start or
            // registration sweep, a probe) reads at the promoted block its
            // rows name; the pump threads that one block as every candidate's
            // `solve_block`, so the `max` is the invariant assertion, not a
            // re-anchor.
            // Every candidate in one fan-out shares ONE solve anchor (ADR-105
            // D10): the pump threads the same block into the batch, so a
            // mixed-anchor input is refused rather than silently read at a
            // max-reduced height every row did not solve against. An empty
            // batch simulates nothing (no handle to build).
            let Some(first_candidate) = candidates.first() else {
                return Ok(Vec::new());
            };
            let solved_block = first_candidate.solve_block;
            if let Some(conflict) = candidates
                .iter()
                .find(|candidate| candidate.solve_block != solved_block)
            {
                return Err(DispatchRefusal::MixedSolveAnchors {
                    first: solved_block,
                    other: conflict.solve_block,
                });
            }
            let read_anchor = solve_read_anchor(&ctx.block, solved_block);
            let sim_block = read_anchor.number();
            // The engine fan-out (ADR-089): `Evm2BlockSimHandle` + the
            // seam drive every candidate.
            // The warm-code cache arc; degrade to a fresh per-call cache if
            // the caller wired `bot_state` without one (safe — no
            // cross-block persistence, no panic).
            let fanout = {
                // Bound before the match: a scrutinee temporary would
                // otherwise extend the anchor borrow past the arm.
                let evm2_warm_cache = warm_cache.unwrap_or_else(
                    degenbot_simulation::sim::evm2::warm_code_cache::WarmCodeCacheInner::shared_default,
                );
                // Cross-fan-out: the storage memo is scoped to the
                // read anchor (`read_anchor` — the block the fallback tags every
                // RPC read with), not to this fan-out. Every dispatch at this
                // anchor shares one memo, so a block's fan-outs pay the cold
                // chain once; the session-owned slot retires it (and every
                // value it cached) the moment the anchor moves, incl. a reorg
                // rewind. The degrade path above mints a per-call cache, hence
                // a fresh slot with the per-call scope.
                //
                // The anchor is the work item's SOLVE identity (ADR-105 D10),
                // never the consumer's execution clock: it is a BLOCK, not a
                // height, and its hash rides the key (`ReadAnchor`), so a
                // same-height reorg — the anchor number unchanged, the block
                // replaced — mints a fresh memo instead of serving the
                // abandoned branch's words. The identity is NOT re-read here:
                // the solver's state view already resolved it, and re-reading
                // the canonical block would let the fan-out read at an
                // identity that contradicts the rows it is simulating. An item
                // with no exact anchor falls back to the number-only anchor at
                // its promoted block — a cold, unfenced memo, never a wrong
                // one.
                // The storage representation this fan-out reads through:
                // the legacy per-anchor memo (the default) or a ready BAL
                // delta generation. ON only ASKS what this exact anchor
                // answers: the session's canonical-head pipeline delivered,
                // prepared and applied every accepted head off this path, so a
                // fan-out generates no BAL work. A fan-out at the exact head
                // whose preparation is in flight JOINS that preparation and
                // waits for its terminal result; every real terminal cold
                // outcome — an abandoned or unclaimed preparation included —
                // reports Legacy with its reason, so the fallback is the
                // existing memo + prefetch lane and no parent value is served
                // on it.
                // The selection is driven to completion here — the ONE
                // future this fan-out awaits before the storage view is
                // constructed. Only the exact current head with a live
                // preparation waits inside it, on that head's own terminal
                // completion; every other case resolves on the synchronous
                // view.
                let selection = degenbot_simulation::sim::prefetch::block_on_ambient(
                        degenbot_simulation::sim::evm2::warm_code_cache::select_dispatch_storage(
                            ctx.block.provider,
                            &evm2_warm_cache,
                            read_anchor,
                        ),
                    )
                    .unwrap_or_else(|| {
                        // No ambient runtime could drive the selection: the
                        // caller's anchor and the honest label.
                        degenbot_simulation::sim::evm2::warm_code_cache::DispatchStorageSelection::degraded(
                            evm2_warm_cache.read().delta_dispatch().is_none(),
                            read_anchor,
                        )
                    });
                diag!(
                    domain = sim,
                    current_block,
                    anchor = sim_block,
                    anchor_hash = ?read_anchor.hash(),
                    parent_hash = ?ctx.block.based_on.map(|anchor| anchor.parent_hash()),
                    storage = selection.outcome.mode(),
                    reason = ?selection.outcome.reason(),
                    wait_us = u64::try_from(selection.wait.as_micros()).unwrap_or(u64::MAX),
                    fanout = fanout_id,
                    "fan-out storage selection"
                );
                degenbot_bot::instruments::record(
                    degenbot_bot::instruments::CensusEvent::DispatchStorage {
                        mode: selection.outcome.mode(),
                        reason: selection.outcome.reason(),
                    },
                );
                let read_anchor = selection.anchor;
                // The per-anchor memo, the session's cross-block hot-slot
                // store, and the durable per-hook slot-set store are all owned
                // by the warm-cache owner; taken together under one short read
                // guard so none of them rides it across provider I/O.
                let (storage_memo, hot_slots, hook_slots) = {
                    let cache = evm2_warm_cache.read();
                    (
                        cache.storage_memo_for(read_anchor),
                        cache.hot_slots(),
                        cache.hook_slots(),
                    )
                };
                // Path-derived prefetch: the candidates name their pools before
                // the sim runs, so the slots the frame is guaranteed to read
                // (V2 token identities + reserves, V3 slot0/liquidity, V4 pool
                // state words, the executor's fixed slots) are computable HERE
                // and readable in ONE batch round trip at the fallback's own
                // anchor. Seeded into the anchor's memo BEFORE the first
                // candidate, the frame's serial cold chain finds the entries
                // memoized instead of paying one round trip per slot.
                //
                // The lane never fails the fan-out: no ambient runtime or a
                // failed batch leaves the memo as it was, and the frame runs the
                // un-prefetched path (see `sim::prefetch`'s degrade contract).
                // A warm memo — every derived entry already known — dispatches
                // nothing, so the anchor's second fan-out pays no batch.
                //
                // The batch is the DERIVATION PLUS the capture-learned
                // complement (`prewarm_plan`): the slots this session's earlier
                // captures touched under the batch's own named addresses
                // (arbitrary ERC20 `balanceOf` bases, per-pool drift words) ride
                // the SAME batch — never a second round trip — and their values
                // are read from the node at this anchor like every other member.
                // The learning side is the handle's own: `session()` hands each
                // candidate the store, so a completed capture's access list
                // teaches the next anchor's prewarm.
                //
                // The learned HOOK sets ride the same batch: a hooked V4 pool's
                // hook storage has no derivation (arbitrary bytecode owns it),
                // so the black-box quoter learns each hook's touched-slot set
                // once (`sim::evm2::hook_slots`) and the plan joins it at the
                // hook's own address. A session without the store — or a hook no
                // quote has learned yet — joins nothing, which is the cold start
                // this lane pays down.
                // A ready delta generation answers candidate storage through
                // its own generation, so this fan-out pays NO memo prefetch.
                let prefetch = if selection.is_delta() {
                    None
                } else {
                    Some(
                        degenbot_simulation::sim::prefetch::prefetch_paths_into_memo(
                            ctx.block.provider,
                            read_anchor,
                            candidates.iter().map(|c| &c.path_info),
                            &degenbot_simulation::sim::prefetch::FamilySlotLayout::PRODUCTION,
                            // The deployment declares its own settlement identities (the
                            // built-in executor's WETH + PoolManager); a foreign
                            // deployment declares none and derives only path words.
                            &degenbot_simulation::sim::prefetch::PrefetchFacts {
                                settlement: ctx.deployment.settlement(),
                            },
                            degenbot_simulation::sim::LearnedSets {
                                hot: &hot_slots,
                                hooks: hook_slots.as_deref(),
                            },
                            &storage_memo,
                        ),
                    )
                };
                if let Some(prefetch) = prefetch.as_ref() {
                    diag!(
                        domain = sim,
                        current_block,
                        anchor = sim_block,
                        anchor_hash = ?read_anchor.hash(),
                        derived = prefetch.derived,
                        learned = prefetch.learned,
                        hook = prefetch.hook,
                        requested = prefetch.requested,
                        seeded = prefetch.seeded,
                        skipped = ?prefetch.skipped,
                        fanout = fanout_id,
                        "storage prefetch"
                    );
                    // The diag above is debug-level and invisible at the default
                    // log level; the same report lands on the metrics surface so a
                    // cold lane, a warm lane and a degraded lane are distinguishable
                    // from a scrape.
                    degenbot_bot::instruments::record(
                        degenbot_bot::instruments::CensusEvent::StoragePrefetch {
                            derived: u64::try_from(prefetch.derived).unwrap_or(u64::MAX),
                            learned: u64::try_from(prefetch.learned).unwrap_or(u64::MAX),
                            requested: u64::try_from(prefetch.requested).unwrap_or(u64::MAX),
                            seeded: u64::try_from(prefetch.seeded).unwrap_or(u64::MAX),
                            skipped: prefetch
                                .skipped
                                .map(degenbot_simulation::sim::prefetch::PrefetchSkip::label),
                        },
                    );
                }
                // The view the handle reads candidates through: the ready
                // delta generation, or the per-anchor memo this lane seeded.
                let storage_view: Option<
                    Arc<dyn degenbot_simulation::sim::evm2::storage_view::StorageView + '_>,
                > = match selection.storage {
                    degenbot_simulation::sim::evm2::warm_code_cache::FanOutStorage::Delta(hub) => {
                        Some(hub)
                    }
                    degenbot_simulation::sim::evm2::warm_code_cache::FanOutStorage::Legacy => {
                        let view: Arc<
                            dyn degenbot_simulation::sim::evm2::storage_view::StorageView + '_,
                        > = storage_memo;
                        Some(view)
                    }
                };
                match degenbot_simulation::sim::evm2::handle::Evm2BlockSimHandle::build_with_view(
                    ctx.block.provider,
                    ctx.block.base_fee_next,
                    read_anchor,
                    ctx.block.block_timestamp,
                    override_params,
                    &anchor,
                    &evm2_warm_cache,
                    storage_view,
                    false,
                    None,
                    degenbot_simulation::sim::evm2::jit::shared_runner(),
                ) {
                    Some(mut handle) => candidates
                        .into_iter()
                        .map(|c| {
                            let candidate_id = c.candidate_id;
                            let sim_path = c.to_simulate_path();
                            v2_calc_trace(&mut handle, &sim_path);
                            let mut buckets = FailBuckets::new();
                            let mut session = handle.session();
                            // A target the selection walk already composed
                            // hands its accepted transaction down, so the
                            // adapter's callback never runs twice.
                            let prepared = c.prepared.as_ref();
                            let result = simulate_path_on_evm_prepared(
                                &mut session,
                                ctx,
                                &sim_path,
                                prepared,
                                &mut buckets,
                                Some(fanout_id),
                            )
                            .map_err(|e| format!("{e}"));
                            (candidate_id, buckets, result)
                        })
                        .collect(),
                    None => {
                        return Err(DispatchRefusal::SimulationHandle {
                            detail: "the per-block EVM handle could not be built (no ambient multi-threaded tokio runtime for the async DB bridge)"
                                .to_owned(),
                        });
                    }
                }
            };
            fanout
        }
        // ADR-019 D1 — the in-process evm2 path (the `Some` arm above) is
        // the sole executor. This arm is unreachable in production: the FFI
        // seam always sources a `BotState` from the engine, and empty /
        // pre-filtered-to-empty input short-circuits in the leaf before the
        // `match` is reached. The `Option` (rather than a required arg)
        // is preserved so that empty-input callers (the seam's offline
        // empty-candidate tests) need not construct an engine.
        None => {
            unreachable!(
                "dispatch_profitable_results: non-empty input requires a BotState (ADR-019 D1 makes the in-process evm2 path the sole executor)"
            )
        }
    };
    // This fan-out's delta — the per-dispatch cold-fetch and handle-build
    // profile that decides the handle-pool default.
    {
        let lab = degenbot_simulation::sim::sim_metrics::delta(
            degenbot_simulation::sim::sim_metrics::snapshot(),
            lab_before,
        );
        // A lab counter reset inside the fan-out leaves its interval
        // unmeasured: the row keeps the fan-out identity a capture joins on and
        // names the reset, instead of printing the zeroes the reset rewound.
        let line = lab.as_ref().map_or_else(
            || {
                degenbot_simulation::sim::sim_metrics::format_reset(
                    fanout_candidate_count,
                    fanout_id,
                )
            },
            |lab| {
                degenbot_simulation::sim::sim_metrics::format_delta(
                    lab,
                    fanout_candidate_count,
                    fanout_id,
                )
            },
        );
        op_info!(
            domain = sim,
            current_block,
            fanout_ms = u64::try_from(lab_fanout_started.elapsed().as_millis()).unwrap_or(u64::MAX),
            "{}",
            line
        );
    }
    Ok(sim_results)
}

#[cfg(test)]
#[expect(clippy::unwrap_used)] // the phase pins drive fixtures whose refusals they enumerate
mod tests {
    use super::*;

    use alloy::primitives::Bytes;
    use alloy::transports::mock::Asserter;

    use crate::dispatch::tests::{candidate, ctx, deployment, deployment_id, mock_provider};

    /// The capital phase composes the REACHING candidates' assets: a
    /// `Production` posture writes nothing, a probe posture answers a layout
    /// this build cannot verify with a typed refusal, and a prepared decline
    /// never enters the plan.
    #[test]
    fn the_capital_phase_composes_only_the_reaching_candidates_assets() {
        let provider = mock_provider(&Asserter::new());
        let production = deployment(Bytes::from_static(&[0xfe]));
        let from_production =
            compose_capital_plan(&[candidate(70, 1_000, 100)], &ctx(&provider, &production))
                .unwrap();
        assert_eq!(from_production.capital.mode(), ProbeCapital::Production);
        assert!(
            from_production.capital.is_empty(),
            "a production posture writes nothing"
        );

        let probe = deployment(Bytes::from_static(&[0xfe])).with_capital(ProbeCapital::ZeroBalance);
        let probe_ctx = ctx(&provider, &probe);
        let refusal = compose_capital_plan(&[candidate(70, 1_000, 100)], &probe_ctx).unwrap_err();
        assert!(
            matches!(refusal, crate::DispatchRefusal::CapitalPlan { .. }),
            "the lab token has no verified layout: {refusal:?}"
        );

        let declined = DispatchCandidate {
            prepared: Some(crate::PreparedEncoding::Declined(
                "no representation for the shape".to_string(),
            )),
            ..candidate(71, 1_000, 100)
        };
        let from_declines = compose_capital_plan(&[declined], &probe_ctx).unwrap();
        assert_eq!(from_declines.capital.mode(), ProbeCapital::ZeroBalance);
        assert!(
            from_declines.capital.is_empty(),
            "a prepared decline reaches no EVM, so its assets need no override"
        );
    }

    /// The fan-out phase answers exactly one row per candidate, in the
    /// candidate order it was handed.
    #[expect(clippy::expect_used)] // test-only: the fan-out outcome is the asserted fixture
    #[test]
    fn the_fan_out_phase_answers_one_row_per_candidate() {
        let provider = mock_provider(&Asserter::new());
        let deployment = deployment(Bytes::from_static(&[0xfe]));
        let override_params = deployment.override_params(&[]).unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let rows = runtime
            .block_on(async {
                simulate_fanout(
                    vec![
                        candidate(40, 1_000_000_000_000_000_000u128, 1_000),
                        candidate(41, 1_000_000_000_000_000_000u128, 1_000),
                    ],
                    &ctx(&provider, &deployment),
                    &override_params,
                    Some(Arc::new(StateLock::new(BotState::new()))),
                    Some(degenbot_simulation::WarmCodeCacheInner::shared_default()),
                    100,
                )
            })
            .expect("the fan-out builds one handle");
        let ids: Vec<CandidateId> = rows
            .iter()
            .map(|(candidate_id, _, _)| *candidate_id)
            .collect();
        assert_eq!(
            ids,
            vec![
                CandidateId::new(40, deployment_id()),
                CandidateId::new(41, deployment_id())
            ],
            "one row per candidate, in order"
        );
    }

    /// A handle that cannot be built is one typed refusal for the fan-out, never
    /// a batch of synthsised `rpc-failed` rows masquerading as per-path reverts.
    #[expect(clippy::expect_used)] // test-only: the handle-build refusal is the asserted outcome
    #[test]
    fn a_handle_build_refusal_is_typed_not_per_candidate_rpc_failed() {
        let provider = mock_provider(&Asserter::new());
        let deployment = deployment(Bytes::from_static(&[0xfe]));
        let override_params = deployment.override_params(&[]).unwrap();
        let refusal = simulate_fanout(
            vec![candidate(42, 1_000_000_000_000_000_000u128, 1_000)],
            &ctx(&provider, &deployment),
            &override_params,
            Some(Arc::new(StateLock::new(BotState::new()))),
            Some(degenbot_simulation::WarmCodeCacheInner::shared_default()),
            100,
        )
        .expect_err("a handle-build refusal fails the fan-out");
        assert!(matches!(refusal, DispatchRefusal::SimulationHandle { .. }));
        assert!(
            refusal.to_string().contains("simulation handle"),
            "{refusal}"
        );
    }
}
