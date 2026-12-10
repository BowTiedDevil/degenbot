//! Test-only free-function harness for the direct-engine drives.
//!
//! The test shims (`run_test_cycle`, `merge_detached_for_test`,
//! `finalize_for_test`, `process_updates`) and the boot-stamp probe
//! were inherent `ArbitrageEngine` methods. The one-impl-block structural gate
//! (`just check-engine-impl-blocks`) forbids any inherent engine member outside
//! `arb_engine/mod.rs`, and these carry no composition work — so they live here
//! as free functions over `&ArbitrageEngine` / `&mut ArbitrageEngine`.
//!
//! Every function is `#[cfg(test)]` (the module is declared behind that gate in
//! `mod.rs`), so none of this compiles into a production build.
use super::boot_stamp::BootStamp;
use super::solve_cycle::{CycleOutcome, CycleTicket};
use super::ArbitrageEngine;
use super::BlockMetadata;
use alloy::primitives::aliases::U112;
use alloy::primitives::Address;
use degenbot_pools::V3SwapUpdate;
use degenbot_substrate::concentrated_liquidity_route::ApplyOutcome;
use hashbrown::HashSet;

/// A block that PRICES gas, for fixtures whose subject is not the fee rule.
///
/// `BlockMetadata::default()` states no base fee, which the admission floor
/// reads as an unpriceable block — a fixture that only needs a clock must say
/// what gas costs, or it is refused for a reason it does not test.
pub(crate) fn metered() -> BlockMetadata {
    BlockMetadata {
        timestamp: 1,
        base_fee_per_gas: Some(1_000_000_000),
        gas_used: 0,
        gas_limit: 30_000_000,
    }
}

/// Read one `ResultBatch` off the session's ordered stream in a test.
///
/// The delivery edge writes `SessionEvent::Batch` and nothing else, so a test
/// that only attaches the delivery side sees batches; the `Block` arm (written
/// by the header edge) is named loudly rather than skipped, so a test can never
/// silently pass by dropping the clock.
#[expect(
    clippy::panic,
    clippy::panic_in_result_fn,
    reason = "a Block on a delivery-only channel is a broken fixture, and a test must fail loudly on it"
)]
pub(crate) fn expect_batch(
    recv: Result<super::session_events::SessionEvent, tokio::sync::mpsc::error::TryRecvError>,
) -> Result<super::ResultBatch, tokio::sync::mpsc::error::TryRecvError> {
    recv.map(|event| match event {
        super::session_events::SessionEvent::Batch(batch) => *batch,
        super::session_events::SessionEvent::Block(block) => {
            panic!("the delivery edge writes only the Batch arm, got Block({block:?})")
        }
    })
}

/// Test-only F-suite probe: the engine's construction-stamped boot —
/// lets the white-box tests verify twin constructions share a byte-identical
/// boot value WITHOUT reaching into the fleet statics.
pub(crate) fn fleet_boot_stamp(engine: &ArbitrageEngine) -> &BootStamp {
    &engine.fleet_boot_stamp
}

/// the direct-engine cycle drive the unit tests used
/// to reach via the retired `ArbitrageEngine::solve_dirty`. Runs the machine's
/// `run_epoch` + the processed-cursor stamp. The PRODUCTION pre-cycle expiry +
/// sidecar spawn live on `EngineStages::run_solve_cycle`, which the stage tests
/// drive directly.
pub(crate) fn run_test_cycle(
    engine: &mut ArbitrageEngine,
    block_number: u64,
    metadata: &BlockMetadata,
    affected: &[degenbot_pools::AffectedKey],
) -> CycleOutcome {
    let outcome = engine.cycle.run_epoch(
        cycle_ticket(affected),
        block_number,
        metadata,
        &engine.registry,
        &mut engine.delivery,
    );
    // monotone advance on the block cursor.
    engine.cycle.cursor.advance_processed(block_number);
    outcome
}

/// terminal disposition of one detached straggler (the
/// retired `ArbitrageEngine::merge_detached_item`). The production caller is the
/// detached-merge sidecar, which chains machine-direct.
pub(crate) fn merge_detached_for_test(
    engine: &mut ArbitrageEngine,
    item: crate::arb_engine::executor::LaneOutcome,
) {
    engine
        .cycle
        .merge_detached_item(item, &engine.registry, &mut engine.delivery);
}

/// the guarded boundary advance + terminal publish (the
/// retired `ArbitrageEngine::finalize_block`, minus the apply-telemetry diag
/// which now rides `EngineStages::on_finalize`).
pub(crate) fn finalize_for_test(
    engine: &mut ArbitrageEngine,
    block: u64,
    metadata: &BlockMetadata,
) {
    if engine.cycle.cursor.finalize(block) {
        super::delivery_policy::compute_diff_and_send(engine, metadata);
    }
}

/// Process pre-decoded updates for testing.
pub(crate) fn process_updates(
    engine: &mut ArbitrageEngine,
    v2_updates: &[(Address, U112, U112)],
    v3_updates: &[V3SwapUpdate],
    block_number: u64,
    metadata: &BlockMetadata,
) -> CycleOutcome {
    // Apply V2+V3 updates to BotState and collect affected pool ids (ADR-003)
    let mut v2_affected = HashSet::new();
    let mut v3_affected = HashSet::new();
    {
        let mut core = engine
            .core
            .write_at(degenbot_substrate::state_lock::LockSite::Solver);
        for &(addr, r0, r1) in v2_updates {
            if let Some(pool_id) = core.apply_sync_by_address(addr, r0, r1, block_number) {
                v2_affected.insert(pool_id);
            }
        }
        for update in v3_updates {
            // The door returns the router's verdict unflattened: only a direct
            // apply moved state (a staged event belongs to a later pump drain).
            if let Ok(ApplyOutcome::Applied(pool_id)) = core.apply_swap(
                update.pool_address,
                update.sqrt_price_x96,
                update.liquidity,
                update.tick,
                block_number,
                &update.tick_priors,
            ) {
                v3_affected.insert(pool_id);
            }
        }
    }
    // Re-solve only paths containing updated pools (test-only intake)
    let ticket = cycle_ticket(&super::tests::test_keys::affected_keys(
        &v2_affected,
        &v3_affected,
        &HashSet::new(),
    ));
    let outcome = engine.cycle.run_epoch(
        ticket,
        block_number,
        metadata,
        &engine.registry,
        &mut engine.delivery,
    );
    // monotone advance on the block cursor.
    engine.cycle.cursor.advance_processed(block_number);
    outcome
}

/// Test-only read accessor for the block cursor's solved boundary.
pub(crate) fn last_solved_block(engine: &ArbitrageEngine) -> u64 {
    engine.cycle.cursor.coordinates().last_solved_block
}

/// Test-only read accessor for the forward-log flag on the block cursor.
pub(crate) fn has_logs_this_block(engine: &ArbitrageEngine) -> bool {
    engine.cycle.cursor.coordinates().has_logs_this_block
}

/// Test-only read accessor for the cycle's hop-projection counter.
pub(crate) fn hop_projection_count(engine: &ArbitrageEngine) -> u64 {
    engine.cycle.hop_projection_count
}

/// The cycle ticket for a direct engine drive: the stage row that carries the
/// draw's ticket in production has no counterpart here, so a white-box drive
/// mints the value the draw would have minted (the non-admission stance never
/// sheds). This is the sanctioned door — a direct drive never reaches for the
/// cycle's private stash.
pub(crate) fn cycle_ticket(affected: &[degenbot_pools::AffectedKey]) -> CycleTicket {
    CycleTicket::for_test(affected.to_vec())
}

/// The pending-new carry (the eager-registration handoff to the next dirty
/// cycle): the read door for the carry the cycle keeps private.
pub(crate) fn pending_new_paths(engine: &ArbitrageEngine) -> &HashSet<u64> {
    engine.cycle.pending_new_paths()
}

/// Arm the pending-new carry without registering a path first: the fixture
/// door onto the cycle's own mutator, so the carry never crosses the seam as
/// a `&mut` (ADR-076 D3).
pub(crate) fn arm_pending_new_path(engine: &mut ArbitrageEngine, path_id: u64) {
    engine.cycle.note_pending_new_path(path_id);
}
