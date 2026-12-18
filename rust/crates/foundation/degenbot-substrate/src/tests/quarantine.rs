use super::*;
use crate::concentrated_liquidity_route::{ApplyOutcome, BufferKind};
use degenbot_pools::PoolLiquidityUpdate;

/// ADR-040: the quarantine seam is idempotent, counts depth,
/// and bumps the pool's `state_nonce` (dirties the pool) on BOTH transitions
/// so cached projections and in-flight solver snapshots invalidate.
#[test]
fn quarantine_pool_seam_is_idempotent_and_dirties_nonce() {
    let mut core = BotState::new();
    let pool_id = core
        .register_v2_pool(&make_params(U112::from(1000), U112::from(2000)))
        .expect("test setup: V2 registration");

    assert!(
        !core.quarantine_pool(999_999),
        "an unknown pool_id cannot quarantine"
    );
    assert!(!core.is_pool_quarantined(999_999));

    let nonce_before = core.pool_state_nonce(pool_id);
    assert!(core.quarantine_pool(pool_id));
    assert!(core.is_pool_quarantined(pool_id));
    assert_eq!(core.quarantined_pool_count(), 1);

    assert!(!core.quarantine_pool(pool_id), "re-quarantine is a no-op");
    assert_eq!(core.quarantined_pool_count(), 1);
    assert_ne!(
        core.pool_state_nonce(pool_id),
        nonce_before,
        "quarantine dirties the nonce"
    );

    assert!(core.release_pool(pool_id));
    assert!(!core.is_pool_quarantined(pool_id));
    assert_eq!(core.quarantined_pool_count(), 0);
    assert_ne!(
        core.pool_state_nonce(pool_id),
        nonce_before,
        "release also dirties the nonce (stale Invalid cache entries cannot stick)"
    );
    assert!(!core.release_pool(pool_id), "double release is a no-op");
}

// ── pool-registration lifecycle FSM (Quarantined→Live) ────────
//
// The rolling-start race the `drain_pump_completed` buffer gate
// does NOT cover: a registered pool's LIVE direct-apply path advances
// `update_block` past `last_complete_block` during the drain+pin+verify
// window, so the pin captures `(tick_data_without_burn, block_N)` while a
// same-block Burn stays retained in the pump buffer → mismatch by exactly
// the Burn's delta (block 25647112 reproduction). The Quarantined lifecycle
// defers ALL live events (swap + liquidity) to the buffer until
// drain+pin+verify completes; `mark_registration_live` flushes the retained tail.
//
// These tests cover the CORE lifecycle + deferral invariants.
/// Register a V4 pool on `core` with a single tick at 60 (gross/net 100)
/// and `update_block`, returning its `pool_id`. Test helper. `pool_id`
/// distinguishes concurrent registrations (default `[0xee;32]`).
fn register_v4_on_core(core: &mut BotState, update_block: u64) -> u64 {
    register_v4_on_core_with_pid(core, [0xeeu8; 32], update_block)
}

/// `register_v4_on_core` with an explicit V4 `pool_id` (concurrent-
/// registration tests need distinct keys).
fn register_v4_on_core_with_pid(
    core: &mut BotState,
    pool_id_bytes: [u8; 32],
    update_block: u64,
) -> u64 {
    use crate::PoolTickCoverage;
    use crate::TickInfo;
    use alloy::primitives::U128;
    let mut tick_data = HashMap::new();
    tick_data.insert(
        60,
        TickInfo {
            liquidity_gross: U128::from(100),
            liquidity_net: 100i128,
            block: 0,
        },
    );
    tick_data.insert(
        120,
        TickInfo {
            liquidity_gross: U128::from(100),
            liquidity_net: -100i128,
            block: 0,
        },
    );
    core.register_v4_pool(&v4_pool_params(
        Address::from([0x44u8; 20]),
        pool_id_bytes,
        500,
        10,
        update_block,
        PoolTickCoverage::Tracked,
        tick_data,
    ))
    .expect("test setup: V4 registration")
}

/// A freshly-registered concentrated liquidity pool's lifecycle is COVERAGE-AWARE:
/// `Tracked` (complete liquidity map, pins + step-2 verifies) defaults to
/// `Quarantined` so no live event direct-applies before the two-step
/// verify; `Sparse` (no complete map → no pin / step-2 verify) stays
/// `Live`/direct-apply. True for both V3 and V4.
#[test]
fn fresh_pool_lifecycle_is_coverage_aware() {
    use crate::PoolTickCoverage;
    use crate::{RegisterV3PoolParams, RegisterV4PoolParams, TickInfo, V4PoolKey};
    use alloy::primitives::U128;
    let mut core = BotState::new();

    // Tracked V4 → Quarantined (register_v4_on_core uses Tracked).
    let tracked_v4 = register_v4_on_core(&mut core, 0);
    assert_eq!(
        core.pool_slice::<degenbot_pools::V4PoolState>(tracked_v4)
            .unwrap()
            .registration_lifecycle,
        RegistrationLifecycle::Quarantined
    );

    // Sparse V3 → Live (register_v3_on_core uses Sparse).
    let sparse_v3 = register_v3_on_core(&mut core, Address::from([0x88u8; 20]), 0);
    assert_eq!(
        core.pool_slice::<degenbot_pools::V3PoolState>(sparse_v3)
            .unwrap()
            .registration_lifecycle,
        RegistrationLifecycle::Live
    );

    // Sparse V4 → Live: use a fresh pool_id for the Sparse shape.
    let mut tick_data = HashMap::new();
    tick_data.insert(
        60,
        TickInfo {
            liquidity_gross: U128::from(100),
            liquidity_net: 100i128,
            block: 0,
        },
    );
    let pm = Address::from([0x44u8; 20]);
    let pid = [0xabu8; 32];
    let sparse_v4 = core
        .register_v4_pool(&RegisterV4PoolParams {
            pool_manager: pm,
            pool_id: pid,
            pool_key: V4PoolKey {
                currency0: Address::ZERO,
                currency1: Address::from([1u8; 20]),
                fee: 500,
                tick_spacing: 10,
                hooks: Address::ZERO,
            },
            state_view: Address::ZERO,
            protocol_fee: 0,
            sqrt_price_x96: U256::from(1u128) << 96,
            liquidity: 1_000_000,
            tick: 0,
            tick_data,
            update_block: 0,
            tick_data_block: None,
            coverage: PoolTickCoverage::Sparse,
            fetcher: None,
            known_bitmap_words: Vec::new(),
        })
        .expect("sparse V4 registration");
    assert_eq!(
        core.pool_slice::<degenbot_pools::V4PoolState>(sparse_v4)
            .unwrap()
            .registration_lifecycle,
        RegistrationLifecycle::Live
    );

    // Tracked V3 → Quarantined: reuse the V3 Sparse helper's shape but
    // override coverage to Tracked.
    let mut tick_data = HashMap::new();
    tick_data.insert(
        60,
        TickInfo {
            liquidity_gross: U128::from(100),
            liquidity_net: 100i128,
            block: 0,
        },
    );
    let tracked_v3 = core
        .register_v3_pool(&RegisterV3PoolParams {
            address: Address::from([0x99u8; 20]),
            token0: Address::ZERO,
            token1: Address::from([1u8; 20]),
            fee: 3000,
            tick_spacing: 60,
            factory: Address::ZERO,
            sqrt_price_x96: U256::from(1u128) << 96,
            liquidity: 1_000_000,
            tick: 0,
            tick_data,
            update_block: 0,
            tick_data_block: None,
            coverage: PoolTickCoverage::Tracked,
            fetcher: None,
            ..Default::default()
        })
        .expect("tracked V3 registration");
    assert_eq!(
        core.pool_slice::<degenbot_pools::V3PoolState>(tracked_v3)
            .unwrap()
            .registration_lifecycle,
        RegistrationLifecycle::Quarantined
    );
}

/// `set_v3/v4_pool_quarantined` is a no-op for non-`Tracked` pools: a
/// `Sparse` pool has no pin / step-2 verify to protect, so it must stay
/// `Live`/direct-apply (carve-out). The driver calls `set_*_quarantined`
/// for every registered pool, so this guard is what keeps Sparse out of the
/// `quarantine→buffer→set_live` round trip.
#[test]
fn sparse_pool_ignores_set_quarantined() {
    let mut core = BotState::new();
    let pool_addr = Address::from([0x77u8; 20]);
    // register_v3_on_core uses Sparse coverage.
    register_v3_on_core(&mut core, pool_addr, 0);
    PoolLookup::from_address(pool_addr).begin_registration_quarantine(&mut core);
    assert_eq!(
        core.pool_slice::<degenbot_pools::V3PoolState>(
            core.pool_id_by_address(&pool_addr).unwrap()
        )
        .unwrap()
        .registration_lifecycle,
        RegistrationLifecycle::Live,
        "Sparse pool must ignore set_quarantined and stay Live"
    );
}

/// `release_all_v3_v4_quarantined` flushes + marks `Live` every pool still
/// `Quarantined` — the orphan sweep that stops a Tracked pool registered
/// but never reaching `set_live` (path skipped before registration) from
/// deferring events to its buffer indefinitely. Already-`Live` (Sparse) and
/// non-concentrated-liquidity pools are untouched.
#[test]
fn release_all_quarantined_flushes_and_marks_live() {
    use alloy::primitives::U128;
    let mut core = BotState::new();
    // One Sparse pool (stays Live) and two Tracked pools (register Quarantined).
    let tracked_v3 = register_v3_on_core(&mut core, Address::from([0x55u8; 20]), 0);
    // register_v3_on_core is Sparse — build a Tracked V3 explicitly.
    let mut tick_data = HashMap::new();
    tick_data.insert(
        60,
        TickInfo {
            liquidity_gross: U128::from(100),
            liquidity_net: 100i128,
            block: 0,
        },
    );
    let tracked_v3b = core
        .register_v3_pool(&crate::RegisterV3PoolParams {
            address: Address::from([0x66u8; 20]),
            token0: Address::ZERO,
            token1: Address::from([1u8; 20]),
            fee: 3000,
            tick_spacing: 60,
            factory: Address::ZERO,
            sqrt_price_x96: U256::from(1u128) << 96,
            liquidity: 1_000_000,
            tick: 0,
            tick_data,
            update_block: 0,
            tick_data_block: None,
            coverage: PoolTickCoverage::Tracked,
            fetcher: None,
            ..Default::default()
        })
        .expect("tracked V3");
    let tracked_v4 = register_v4_on_core(&mut core, 0);
    let _ = tracked_v3; // Sparse → Live from the start, not in the sweep.
    assert_eq!(
        core.pool_slice::<degenbot_pools::V3PoolState>(tracked_v3b)
            .unwrap()
            .registration_lifecycle,
        RegistrationLifecycle::Quarantined
    );
    assert_eq!(
        core.pool_slice::<degenbot_pools::V4PoolState>(tracked_v4)
            .unwrap()
            .registration_lifecycle,
        RegistrationLifecycle::Quarantined
    );

    core.release_all_quarantined();

    assert_eq!(
        core.pool_slice::<degenbot_pools::V3PoolState>(tracked_v3b)
            .unwrap()
            .registration_lifecycle,
        RegistrationLifecycle::Live
    );
    assert_eq!(
        core.pool_slice::<degenbot_pools::V4PoolState>(tracked_v4)
            .unwrap()
            .registration_lifecycle,
        RegistrationLifecycle::Live
    );
    // The Sparse V3 (register_v3_on_core) was already Live; release
    // (which would be idempotent) is safe here too.
    assert_eq!(
        core.pool_slice::<degenbot_pools::V3PoolState>(tracked_v3)
            .unwrap()
            .registration_lifecycle,
        RegistrationLifecycle::Live
    );
}

/// A pool whose post-drain pin was INCOMPLETE is parked in
/// `VerificationDeferred`: it is not an orphan (its verification is still owed),
/// so the orphan sweep leaves it buffering while releasing a true `Quarantined`
/// orphan, and the retry's `begin_registration_quarantine` takes it back to
/// `Quarantined` for the next drain.
#[test]
fn verification_deferred_buffers_and_survives_the_orphan_sweep() {
    let mut core = BotState::new();
    let deferred_addr = Address::from([0x79u8; 20]);
    let orphan_addr = Address::from([0x7au8; 20]);
    register_v3_tracked_at(&mut core, deferred_addr, 100);
    let orphan_id = register_v3_tracked_at(&mut core, orphan_addr, 0);
    let key = PoolLookup::from_address(deferred_addr);
    let deferred_id = key.resolve(&core).expect("registered deferred pool");

    let lifecycle = |core: &BotState, pool_id: u64| {
        core.pool_slice::<degenbot_pools::V3PoolState>(pool_id)
            .expect("registered V3 pool")
            .registration_lifecycle
    };

    // The incomplete shape: a Mint@100 the tombstone cutoff (99) holds back, so
    // the pin refuses and the pool starts owing a verification.
    assert_eq!(
        core.apply_liquidity_update(key, PoolLiquidityUpdate::new(-60, 60, 500_i128, 100)),
        Ok(ApplyOutcome::Buffered(BufferKind::Pump)),
        "a quarantined pool's Mint is staged, not dropped"
    );
    core.concentrated_liquidity_mut()
        .advance_pump_complete_cutoff(99);
    key.pump(&mut core);
    key.pin_post_drain(&mut core);
    assert_eq!(
        lifecycle(&core, deferred_id),
        RegistrationLifecycle::VerificationDeferred,
        "an incomplete pin parks the pool as owing a verification"
    );

    // Routing treats the parked pool exactly like `Quarantined`: its live events
    // keep deferring to the pump buffer.
    assert_eq!(
        core.apply_liquidity_update(key, PoolLiquidityUpdate::new(-60, 60, 100_i128, 108)),
        Ok(ApplyOutcome::Buffered(BufferKind::Pump)),
        "a deferred pool's live Mint keeps buffering"
    );

    // The orphan sweep releases the TRUE orphan and skips the deferred pool.
    core.release_all_quarantined();
    assert_eq!(
        lifecycle(&core, orphan_id),
        RegistrationLifecycle::Live,
        "a Quarantined orphan is still swept"
    );
    assert_eq!(
        lifecycle(&core, deferred_id),
        RegistrationLifecycle::VerificationDeferred,
        "a deferred pool is not an orphan: the sweep must leave it for its verification"
    );

    // The retry's starting state.
    key.begin_registration_quarantine(&mut core);
    assert_eq!(
        lifecycle(&core, deferred_id),
        RegistrationLifecycle::Quarantined,
        "begin_registration_quarantine moves a deferred pool back to Quarantined"
    );
}

/// A `Quarantined` V4 pool's live `Swap` lands in the pump buffer (NOT
/// applied directly): `tick_data` and scalars are unchanged, but the
/// buffered event count increases and the buffer carries a `Swap` variant.
#[test]
fn quarantined_v4_pool_defers_live_swap_to_pump_buffer() {
    use alloy::primitives::U128;
    let _ = U128::from(0);
    let pool_manager = Address::from([0x44u8; 20]);
    let pool_id_bytes: [u8; 32] = [0xeeu8; 32];
    let mut core = BotState::new();
    let pool_id = register_v4_on_core(&mut core, 10);
    // Quarantine the pool.
    PoolLookup::V4 {
        pool_manager,
        pool_id: pool_id_bytes,
    }
    .begin_registration_quarantine(&mut core);
    assert_eq!(
        core.pool_slice::<degenbot_pools::V4PoolState>(pool_id)
            .unwrap()
            .registration_lifecycle,
        RegistrationLifecycle::Quarantined
    );
    // Snapshot the pre-swap state.
    let pre = core
        .pool_slice::<degenbot_pools::V4PoolState>(pool_id)
        .unwrap()
        .clone();
    let pre_count = core
        .concentrated_liquidity
        .v4_buffer
        .event_count(&(pool_manager, pool_id_bytes));
    // Deliver a live Swap at block 11.
    assert_eq!(
        core.apply_swap_update(
            &V4SwapUpdate {
                pool_manager,
                pool_id: pool_id_bytes,
                sqrt_price_x96: U256::from(2u128) << 96,
                liquidity: 2_000_000,
                tick: 1,
                tick_priors: Box::default(),
            },
            11,
        ),
        Ok(ApplyOutcome::Buffered(BufferKind::Pump)),
        "a quarantined pool's live Swap is staged, not dropped"
    );
    // The swap was deferred: scalars + update_block unchanged.
    let s = core
        .pool_slice::<degenbot_pools::V4PoolState>(pool_id)
        .unwrap();
    assert_eq!(
        s.update_block, pre.update_block,
        "update_block must NOT advance — swap deferred"
    );
    assert_eq!(
        s.sqrt_price_x96, pre.sqrt_price_x96,
        "sqrt_price_x96 unchanged — swap deferred"
    );
    assert_eq!(
        s.liquidity, pre.liquidity,
        "liquidity unchanged — swap deferred"
    );
    assert_eq!(s.tick, pre.tick, "tick unchanged — swap deferred");
    // The pump buffer gained one event.
    assert_eq!(
        core.concentrated_liquidity
            .v4_buffer
            .event_count(&(pool_manager, pool_id_bytes)),
        pre_count + 1,
        "live swap buffered, not applied"
    );
}

/// A `Quarantined` V4 pool's live `ModifyLiquidity` (Burn) lands in the
/// pump buffer: `tick_data` is unchanged (the Burn is NOT applied).
#[test]
fn quarantined_v4_pool_defers_live_modify_liquidity_to_pump_buffer() {
    use alloy::primitives::U128;
    let _ = U128::from(0);
    let pool_manager = Address::from([0x44u8; 20]);
    let pool_id_bytes: [u8; 32] = [0xeeu8; 32];
    let mut core = BotState::new();
    let pool_id = register_v4_on_core(&mut core, 10);
    PoolLookup::V4 {
        pool_manager,
        pool_id: pool_id_bytes,
    }
    .begin_registration_quarantine(&mut core);
    let pre_t60 = core
        .pool_slice::<degenbot_pools::V4PoolState>(pool_id)
        .unwrap()
        .tick_data
        .get(&60)
        .unwrap()
        .clone();
    let pre_update_block = core
        .pool_slice::<degenbot_pools::V4PoolState>(pool_id)
        .unwrap()
        .update_block;
    let pre_count = core
        .concentrated_liquidity
        .v4_buffer
        .event_count(&(pool_manager, pool_id_bytes));
    // Deliver a live Burn (negative ModifyLiquidity) at block 11.
    assert_eq!(
        core.apply_liquidity_update(
            PoolLookup::V4 {
                pool_manager,
                pool_id: pool_id_bytes,
            },
            PoolLiquidityUpdate::from_v4_wire(60, 120, I256::try_from(-500i128).unwrap(), 11)
                .unwrap(),
        ),
        Ok(ApplyOutcome::Buffered(BufferKind::Pump)),
        "a quarantined pool's live Burn is staged, not dropped"
    );
    let s = core
        .pool_slice::<degenbot_pools::V4PoolState>(pool_id)
        .unwrap();
    assert_eq!(
        *s.tick_data.get(&60).unwrap(),
        pre_t60,
        "tick_data unchanged — Burn deferred"
    );
    assert_eq!(
        s.update_block, pre_update_block,
        "update_block must NOT advance — Burn deferred"
    );
    assert_eq!(
        core.concentrated_liquidity
            .v4_buffer
            .event_count(&(pool_manager, pool_id_bytes)),
        pre_count + 1,
        "live Burn buffered, not applied"
    );
}

/// The invariant: while `Quarantined`, the pin's source
/// `update_block` CANNOT outrun `last_complete_block`. A live Swap at
/// block N+1 (in-progress, `last_complete_block == N`) is deferred, so
/// `update_block` stays at N — the gated drain then yields only complete-
/// block events, and the pin captures a self-consistent pair.
///
/// Applying the live Swap directly advances `update_block` to N+1 while a
/// same-block buffered Burn stays retained; `pin_v4_post_drain_snapshot`
/// would capture `(tick_data_without_burn, N+1)` → mismatch.
#[test]
fn quarantined_pool_update_block_cannot_outrun_last_complete_block() {
    use alloy::primitives::U128;
    let pool_manager = Address::from([0x44u8; 20]);
    let pool_id_bytes: [u8; 32] = [0xeeu8; 32];
    let mut core = BotState::new();
    // Snapshot seed at S=10; register the pool.
    let _pool_id = register_v4_on_core(&mut core, 10);
    // Quarantine BEFORE any live event lands (the registration seam's job).
    PoolLookup::V4 {
        pool_manager,
        pool_id: pool_id_bytes,
    }
    .begin_registration_quarantine(&mut core);
    // The pump has fully delivered block 10 (tombstone at 11).
    core.concentrated_liquidity_mut()
        .advance_pump_complete_cutoff(10);
    // A live Swap lands at block 11 (in-progress; `last_complete_block` is
    // still 10 — no tombstone for 11 yet).
    assert_eq!(
        core.apply_swap_update(
            &V4SwapUpdate {
                pool_manager,
                pool_id: pool_id_bytes,
                sqrt_price_x96: U256::from(2u128) << 96,
                liquidity: 2_000_000,
                tick: 1,
                tick_priors: Box::default(),
            },
            11,
        ),
        Ok(ApplyOutcome::Buffered(BufferKind::Pump)),
        "the door reports the quarantined pool's Swap as staged"
    );
    // Drain the complete-block tail (block 10 has no events; block 11 is
    // retained by the gate).
    PoolLookup::V4 {
        pool_manager,
        pool_id: pool_id_bytes,
    }
    .pump(&mut core);
    // Pin the post-drain pair.
    PoolLookup::V4 {
        pool_manager,
        pool_id: pool_id_bytes,
    }
    .pin_post_drain(&mut core);
    let (tick_data, pinned_block) = PoolLookup::V4 {
        pool_manager,
        pool_id: pool_id_bytes,
    }
    .take_post_drain(&mut core)
    .expect("a Tracked pool pins a post-drain pair");
    // The pin's `update_block` is 10 (the registration block) — the live
    // Swap at 11 was deferred and the gate retained it. `update_block` did
    // NOT advance to 11 (the in-progress block). This is the invariant
    // the buffer gate alone could NOT guarantee (the live path was
    // ungated).
    assert_eq!(
        pinned_block, 10,
        "pin's update_block cannot outrun last_complete_block"
    );
    // The pinned tick_data matches the registration seed (no live event was
    // applied). tick 60 unchanged.
    let t60 = tick_data.get(&60).expect("tick 60 present");
    assert_eq!(t60.liquidity_gross, U128::from(100));
}

/// `set_v4_pool_live` flushes the retained in-progress-block pump tail
/// (via the unguarded `drain_pump`) in insertion order, then marks `Live`.
/// After the transition, subsequent live events apply directly (the
/// steady-state contract). The flushed events land in arrival order (swap
/// after a buffered Burn if it arrived after).
#[test]
fn set_v4_pool_live_flushes_retained_tail_and_marks_live() {
    use alloy::primitives::U128;
    let pool_manager = Address::from([0x44u8; 20]);
    let pool_id_bytes: [u8; 32] = [0xeeu8; 32];
    let mut core = BotState::new();
    let pool_id = register_v4_on_core(&mut core, 10);
    PoolLookup::V4 {
        pool_manager,
        pool_id: pool_id_bytes,
    }
    .begin_registration_quarantine(&mut core);
    core.concentrated_liquidity_mut()
        .advance_pump_complete_cutoff(10);
    // Buffer a Burn (block 11, in-progress) + a Swap (block 11) — both
    // retained by the gate during quarantine.
    assert_eq!(
        core.apply_liquidity_update(
            PoolLookup::V4 {
                pool_manager,
                pool_id: pool_id_bytes,
            },
            PoolLiquidityUpdate::from_v4_wire(60, 120, I256::try_from(-50i128).unwrap(), 11)
                .unwrap(),
        ),
        Ok(ApplyOutcome::Buffered(BufferKind::Pump)),
        "the door reports the quarantined pool's Burn as staged"
    );
    assert_eq!(
        core.apply_swap_update(
            &V4SwapUpdate {
                pool_manager,
                pool_id: pool_id_bytes,
                sqrt_price_x96: U256::from(2u128) << 96,
                liquidity: 2_000_000,
                tick: 1,
                tick_priors: Box::default(),
            },
            11,
        ),
        Ok(ApplyOutcome::Buffered(BufferKind::Pump)),
        "the door reports the quarantined pool's Swap as staged"
    );
    assert_eq!(
        core.concentrated_liquidity
            .v4_buffer
            .event_count(&(pool_manager, pool_id_bytes)),
        2,
        "both events retained"
    );
    // Transition to Live: flush the retained tail.
    PoolLookup::V4 {
        pool_manager,
        pool_id: pool_id_bytes,
    }
    .mark_registration_live(&mut core);
    let s = core
        .pool_slice::<degenbot_pools::V4PoolState>(pool_id)
        .unwrap();
    assert_eq!(s.registration_lifecycle, RegistrationLifecycle::Live);
    assert_eq!(s.update_block, 11, "flush applied both events at block 11");
    // tick 60: 100 (seed) - 50 (Burn) = 50.
    assert_eq!(
        s.tick_data.get(&60).unwrap().liquidity_gross,
        U128::from(50)
    );
    // scalars reflect the flushed swap.
    assert_eq!(s.sqrt_price_x96, U256::from(2u128) << 96);
    // The buffer is drained.
    assert_eq!(
        core.concentrated_liquidity
            .v4_buffer
            .event_count(&(pool_manager, pool_id_bytes)),
        0
    );
    // A subsequent live event applies directly (no buffering).
    assert_eq!(
        core.apply_liquidity_update(
            PoolLookup::V4 {
                pool_manager,
                pool_id: pool_id_bytes,
            },
            PoolLiquidityUpdate::from_v4_wire(60, 120, I256::try_from(10i128).unwrap(), 12)
                .unwrap(),
        ),
        Ok(ApplyOutcome::Applied(pool_id)),
        "a Live pool's update applies directly and names the pool"
    );
    assert_eq!(
        core.concentrated_liquidity
            .v4_buffer
            .event_count(&(pool_manager, pool_id_bytes)),
        0,
        "Live pool applies directly — no buffering"
    );
    let s = core
        .pool_slice::<degenbot_pools::V4PoolState>(pool_id)
        .unwrap();
    assert_eq!(
        s.tick_data.get(&60).unwrap().liquidity_gross,
        U128::from(60)
    );
}

/// A `Live` (un-quarantined) registered pool applies events directly — the
/// quarantine change does NOT regress the steady-state live-apply path.
#[test]
fn live_pool_applies_modify_liquidity_directly() {
    use alloy::primitives::U128;
    let pool_manager = Address::from([0x44u8; 20]);
    let pool_id_bytes: [u8; 32] = [0xeeu8; 32];
    let mut core = BotState::new();
    let pool_id = register_v4_on_core(&mut core, 10);
    // A Tracked pool registers `Quarantined` — transition it
    // to `Live` (the driver's `set_v4_pool_live` is the sole path to the
    // steady-state direct-apply contract).
    PoolLookup::V4 {
        pool_manager,
        pool_id: pool_id_bytes,
    }
    .mark_registration_live(&mut core);
    // Now Live — applies directly, never buffers.
    assert_eq!(
        core.apply_liquidity_update(
            PoolLookup::V4 {
                pool_manager,
                pool_id: pool_id_bytes,
            },
            PoolLiquidityUpdate::from_v4_wire(60, 120, I256::try_from(-50i128).unwrap(), 11)
                .unwrap(),
        ),
        Ok(ApplyOutcome::Applied(pool_id)),
        "a Live pool's update applies directly and names the pool"
    );
    assert_eq!(
        core.concentrated_liquidity
            .v4_buffer
            .event_count(&(pool_manager, pool_id_bytes)),
        0,
        "Live pool never buffers"
    );
    let s = core
        .pool_slice::<degenbot_pools::V4PoolState>(pool_id)
        .unwrap();
    // Two-stamp rule: tick-map-only ModifyLiquidity → liquidity clock
    // advances; the price clock stays at the seed block 10.
    assert_eq!(s.tick_data_block, 11, "applied directly (liquidity clock)");
    assert_eq!(
        s.update_block, 10,
        "price clock untouched (out-of-range mint)"
    );
    assert_eq!(
        s.tick_data.get(&60).unwrap().liquidity_gross,
        U128::from(50)
    );
}

// ── quarantine robust suite ──────────────────────────────────────
//
// The lifecycle invariant under concurrency, dual-buffer drains, the
// backfill-boundary regression, and the reorg-during-quarantine edge.
/// Dual-buffer drain correctness: a quarantined pool with events in BOTH
/// the backfill buffer (snapshot gap) and the pump buffer (live) drains
/// both in order during `apply_buffer_*`; the pin reflects backfill +
/// complete-block pump events; `mark_registration_live` flushes only the retained
/// in-progress pump tail (backfill is always fully drained).
#[test]
fn quarantined_pool_dual_buffer_drain_correctness() {
    use alloy::primitives::U128;
    let pool_manager = Address::from([0x44u8; 20]);
    let pool_id_bytes: [u8; 32] = [0xeeu8; 32];
    let mut core = BotState::new();
    // Backfill-range event (block 8, in the snapshot gap S+1..W-1) for
    // an UNregistered pool → backfill buffer.
    core.buffer_backfill_liquidity_update(
        PoolLookup::V4 {
            pool_manager,
            pool_id: pool_id_bytes,
        },
        PoolLiquidityUpdate::from_v4_wire(60, 120, I256::try_from(30i128).unwrap(), 8).unwrap(),
    );
    // Register the pool (snapshot seed at block 10, tick 60 gross 100).
    let pool_id = register_v4_on_core(&mut core, 10);
    PoolLookup::V4 {
        pool_manager,
        pool_id: pool_id_bytes,
    }
    .begin_registration_quarantine(&mut core);
    // The pump has tombstoned block 10 (live events at 10 are complete).
    core.concentrated_liquidity_mut()
        .advance_pump_complete_cutoff(10);
    // A complete-block pump event (block 10) + an in-progress-block pump
    // event (block 11) — both deferred to the pump buffer.
    assert_eq!(
        core.apply_liquidity_update(
            PoolLookup::V4 {
                pool_manager,
                pool_id: pool_id_bytes,
            },
            PoolLiquidityUpdate::from_v4_wire(60, 120, I256::try_from(20i128).unwrap(), 10)
                .unwrap(),
        ),
        Ok(ApplyOutcome::Buffered(BufferKind::Pump)),
        "the complete-block Mint is staged for the drain"
    );
    assert_eq!(
        core.apply_liquidity_update(
            PoolLookup::V4 {
                pool_manager,
                pool_id: pool_id_bytes,
            },
            PoolLiquidityUpdate::from_v4_wire(60, 120, I256::try_from(-15i128).unwrap(), 11)
                .unwrap(),
        ),
        Ok(ApplyOutcome::Buffered(BufferKind::Pump)),
        "the in-progress Burn is staged for the retained tail"
    );
    // Drain both buffers (the registration `apply_buffer_v4` sequence).
    PoolLookup::V4 {
        pool_manager,
        pool_id: pool_id_bytes,
    }
    .backfill(&mut core);
    PoolLookup::V4 {
        pool_manager,
        pool_id: pool_id_bytes,
    }
    .pump(&mut core);
    // Pin the post-drain pair.
    PoolLookup::V4 {
        pool_manager,
        pool_id: pool_id_bytes,
    }
    .pin_post_drain(&mut core);
    let (tick_data, pinned_block) = PoolLookup::V4 {
        pool_manager,
        pool_id: pool_id_bytes,
    }
    .take_post_drain(&mut core)
    .expect("Tracked pool pins");
    // The pin reflects backfill (8) + complete-block pump (10): tick 60
    // gross = 100 (seed) + 30 (backfill) + 20 (pump@10) = 150. The pin's
    // `update_block` is 10 (the highest complete-block event). The
    // in-progress block-11 Burn (-15) was RETAINED by the gate.
    assert_eq!(
        pinned_block, 10,
        "pin reflects backfill + complete pump only"
    );
    assert_eq!(
        tick_data.get(&60).unwrap().liquidity_gross,
        U128::from(150),
        "pin = seed + backfill + complete-pump (block-11 Burn retained)"
    );
    // set_live flushes the retained tail (block-11 Burn).
    PoolLookup::V4 {
        pool_manager,
        pool_id: pool_id_bytes,
    }
    .mark_registration_live(&mut core);
    let s = core
        .pool_slice::<degenbot_pools::V4PoolState>(pool_id)
        .unwrap();
    // Two-stamp rule: the retained-tail Burn (block 11) is tick-map-only,
    // so it advances the LIQUIDITY clock; the price clock stays at 10.
    assert_eq!(
        s.tick_data_block, 11,
        "flush advanced the retained tail (liquidity clock)"
    );
    assert_eq!(
        s.update_block, 10,
        "price clock untouched by the out-of-range Burn"
    );
    assert_eq!(
        s.tick_data.get(&60).unwrap().liquidity_gross,
        U128::from(135),
        "flush applied the block-11 Burn (150 - 15)"
    );
}

/// Backfill-boundary regression: the FSM does NOT accidentally gate the
/// backfill buffer (it is ungated `drain_backfill`). A quarantined pool
/// whose ONLY events are in the backfill gap still drains them fully at
/// `apply_backfill_buffer_*` — the two-step verify passes because the pin
/// reflects the complete backfill.
#[test]
fn quarantined_pool_backfill_always_fully_drained() {
    use alloy::primitives::U128;
    let pool_manager = Address::from([0x44u8; 20]);
    let pool_id_bytes: [u8; 32] = [0xeeu8; 32];
    let mut core = BotState::new();
    // A backfill event at block 9 (gap S+1..W-1). No pump buffer events.
    core.buffer_backfill_liquidity_update(
        PoolLookup::V4 {
            pool_manager,
            pool_id: pool_id_bytes,
        },
        PoolLiquidityUpdate::from_v4_wire(60, 120, I256::try_from(40i128).unwrap(), 9).unwrap(),
    );
    let pool_id = register_v4_on_core(&mut core, 10);
    PoolLookup::V4 {
        pool_manager,
        pool_id: pool_id_bytes,
    }
    .begin_registration_quarantine(&mut core);
    // NO cutoff set (no tombstone yet) — the gated pump drain would yield
    // nothing, but the backfill drain is UNGATED and must still apply.
    PoolLookup::V4 {
        pool_manager,
        pool_id: pool_id_bytes,
    }
    .backfill(&mut core);
    PoolLookup::V4 {
        pool_manager,
        pool_id: pool_id_bytes,
    }
    .pump(&mut core);
    PoolLookup::V4 {
        pool_manager,
        pool_id: pool_id_bytes,
    }
    .pin_post_drain(&mut core);
    let (tick_data, pinned_block) = PoolLookup::V4 {
        pool_manager,
        pool_id: pool_id_bytes,
    }
    .take_post_drain(&mut core)
    .expect("Tracked pool pins");
    // The backfill event applied (ungated) → the tick (seed 100 + 40) is
    // present. `update_block` is MONOTONIC (no rewind): the pool registered
    // at block 10 and the backfill event is at the older block 9, so the
    // seed block 10 is retained — applying an older event must not rewind
    // the metadata to look stale (the backfill drain rewinding a
    // head-fresh pool's `update_block` to the backfill boundary produced
    // the solver-state false positives).
    assert_eq!(
        pinned_block, 10,
        "update_block must not rewind to an older backfill block"
    );
    assert_eq!(
        tick_data.get(&60).unwrap().liquidity_gross,
        U128::from(140),
        "backfill fully drained (100 seed + 40)"
    );
    let _ = pool_id;
}

/// Concurrent-registration invariant: many pools registered concurrently
/// with a live pump delivering interleaved ModifyLiquidity/Swap across
/// blocks — every pool's pin's `update_block` ≤ `last_complete_block`
/// while Quarantined (the family-level closure of the single-pool fix).
#[test]
#[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn concurrent_registration_lifecycle_invariant() {
    use crate::state_lock::{LockSite, StateLock};
    use alloy::primitives::U128;
    let pool_manager = Address::from([0x44u8; 20]);
    let core = std::sync::Arc::new(StateLock::new(BotState::new()));
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(3));
    // Register three V4 pools concurrently (distinct pool_ids), quarantining
    // each under the shared state lock.
    let pool_ids: Vec<([u8; 32], u64)> = std::thread::scope(|scope| {
        let mut handles = Vec::new();
        for i in 0..3u8 {
            let core = std::sync::Arc::clone(&core);
            let barrier = std::sync::Arc::clone(&barrier);
            handles.push(scope.spawn(move || {
                barrier.wait();
                let pid_bytes = [0xeeu8 + i; 32];
                let mut guard = core.write_at(LockSite::Core);
                let pool_id = register_v4_on_core_with_pid(&mut guard, pid_bytes, 10);
                PoolLookup::V4 {
                    pool_manager,
                    pool_id: pid_bytes,
                }
                .begin_registration_quarantine(&mut guard);
                (pid_bytes, pool_id)
            }));
        }
        handles
            .into_iter()
            .map(|handle| handle.join().expect("registration joins"))
            .collect()
    });
    // The pump has fully delivered block 10 (tombstone).
    core.write_at(LockSite::Core)
        .concentrated_liquidity_mut()
        .advance_pump_complete_cutoff(10);
    // Interleaved live events from concurrent threads: a ModifyLiquidity on
    // pool 0, a Swap on pool 1, a ModifyLiquidity on pool 2 — all at the
    // in-progress block 11. All deferred to their respective pump buffers.
    let events = std::sync::Arc::new(std::sync::Barrier::new(3));
    std::thread::scope(|scope| {
        for (i, (pid_bytes, _)) in pool_ids.iter().enumerate() {
            let core = std::sync::Arc::clone(&core);
            let events = std::sync::Arc::clone(&events);
            let pid_bytes = *pid_bytes;
            scope.spawn(move || {
                events.wait();
                let mut guard = core.write_at(LockSite::Core);
                let outcome = match i {
                    0 => guard.apply_liquidity_update(
                        PoolLookup::V4 {
                            pool_manager,
                            pool_id: pid_bytes,
                        },
                        PoolLiquidityUpdate::from_v4_wire(
                            60,
                            120,
                            I256::try_from(-10i128).unwrap(),
                            11,
                        )
                        .unwrap(),
                    ),
                    1 => guard.apply_swap_update(
                        &V4SwapUpdate {
                            pool_manager,
                            pool_id: pid_bytes,
                            sqrt_price_x96: U256::from(2u128) << 96,
                            liquidity: 2_000_000,
                            tick: 1,
                            tick_priors: Box::default(),
                        },
                        11,
                    ),
                    _ => guard.apply_liquidity_update(
                        PoolLookup::V4 {
                            pool_manager,
                            pool_id: pid_bytes,
                        },
                        PoolLiquidityUpdate::from_v4_wire(
                            60,
                            120,
                            I256::try_from(5i128).unwrap(),
                            11,
                        )
                        .unwrap(),
                    ),
                };
                assert_eq!(
                    outcome,
                    Ok(ApplyOutcome::Buffered(BufferKind::Pump)),
                    "pool {i}'s event is staged, not dropped"
                );
            });
        }
    });
    // Drain + pin each pool. For every pool, the pin's `update_block`
    // MUST be ≤ `last_complete_block` (10) — the in-progress block 11
    // events were retained by the gate, NOT applied.
    {
        let mut guard = core.write_at(LockSite::Core);
        for (pid_bytes, _) in &pool_ids {
            PoolLookup::V4 {
                pool_manager,
                pool_id: *pid_bytes,
            }
            .pump(&mut guard);
            PoolLookup::V4 {
                pool_manager,
                pool_id: *pid_bytes,
            }
            .pin_post_drain(&mut guard);
            let (_, pinned_block) = PoolLookup::V4 {
                pool_manager,
                pool_id: *pid_bytes,
            }
            .take_post_drain(&mut guard)
            .expect("each Tracked pool pins");
            assert!(
                pinned_block <= 10,
                "pool {pid_bytes:?}: pin update_block {pinned_block} must be ≤ last_complete_block 10"
            );
        }
    }
    // Pool 0's tick 60 unchanged (block-11 Burn retained). Pool 2's
    // tick 60 unchanged (block-11 Mint retained). Pool 1's scalars
    // unchanged (block-11 Swap retained).
    let guard = core.read_at(LockSite::Core);
    let s0 = guard
        .pool_slice::<degenbot_pools::V4PoolState>(pool_ids[0].1)
        .unwrap();
    assert_eq!(
        s0.tick_data.get(&60).unwrap().liquidity_gross,
        U128::from(100)
    );
    let s2 = guard
        .pool_slice::<degenbot_pools::V4PoolState>(pool_ids[2].1)
        .unwrap();
    assert_eq!(
        s2.tick_data.get(&60).unwrap().liquidity_gross,
        U128::from(100)
    );
    let s1 = guard
        .pool_slice::<degenbot_pools::V4PoolState>(pool_ids[1].1)
        .unwrap();
    assert_eq!(s1.sqrt_price_x96, U256::from(1u128) << 96, "swap deferred");
}

/// Lifecycle invariant property: for any interleaving of (live pump
/// events, drain, pin) over a Quarantined pool, the pin's `update_block`
/// ≤ `last_complete_block` AND the pinned `tick_data` excludes any
/// in-progress-block liquidity event. Enumerated interleaving (Swap arrives
/// before the Mint, both same-block in-progress — both retained).
#[test]
fn lifecycle_invariant_swap_before_mint_same_inprogress_block() {
    use alloy::primitives::U128;
    let pool_manager = Address::from([0x44u8; 20]);
    let pool_id_bytes: [u8; 32] = [0xeeu8; 32];
    let mut core = BotState::new();
    let pool_id = register_v4_on_core(&mut core, 10);
    PoolLookup::V4 {
        pool_manager,
        pool_id: pool_id_bytes,
    }
    .begin_registration_quarantine(&mut core);
    core.concentrated_liquidity_mut()
        .advance_pump_complete_cutoff(10);
    // Swap arrives FIRST (logIdx 120), then Mint (logIdx 1433) — both at
    // the in-progress block 11. Cross-type arrival order is preserved in
    // the buffer (Swap before Mint in the Vec).
    assert_eq!(
        core.apply_swap_update(
            &V4SwapUpdate {
                pool_manager,
                pool_id: pool_id_bytes,
                sqrt_price_x96: U256::from(3u128) << 96,
                liquidity: 3_000_000,
                tick: 2,
                tick_priors: Box::default(),
            },
            11,
        ),
        Ok(ApplyOutcome::Buffered(BufferKind::Pump)),
        "the in-progress Swap is staged in arrival order"
    );
    assert_eq!(
        core.apply_liquidity_update(
            PoolLookup::V4 {
                pool_manager,
                pool_id: pool_id_bytes,
            },
            PoolLiquidityUpdate::from_v4_wire(60, 120, I256::try_from(25i128).unwrap(), 11)
                .unwrap(),
        ),
        Ok(ApplyOutcome::Buffered(BufferKind::Pump)),
        "the in-progress Mint is staged behind the Swap"
    );
    PoolLookup::V4 {
        pool_manager,
        pool_id: pool_id_bytes,
    }
    .pump(&mut core);
    PoolLookup::V4 {
        pool_manager,
        pool_id: pool_id_bytes,
    }
    .pin_post_drain(&mut core);
    let (tick_data, pinned_block) = PoolLookup::V4 {
        pool_manager,
        pool_id: pool_id_bytes,
    }
    .take_post_drain(&mut core)
    .expect("Tracked pool pins");
    assert_eq!(pinned_block, 10, "in-progress block 11 events retained");
    assert_eq!(
        tick_data.get(&60).unwrap().liquidity_gross,
        U128::from(100),
        "Mint at 11 NOT applied — retained"
    );
    // Flush at Live applies BOTH in arrival order (Swap, then Mint).
    PoolLookup::V4 {
        pool_manager,
        pool_id: pool_id_bytes,
    }
    .mark_registration_live(&mut core);
    let s = core
        .pool_slice::<degenbot_pools::V4PoolState>(pool_id)
        .unwrap();
    assert_eq!(
        s.sqrt_price_x96,
        U256::from(3u128) << 96,
        "flushed Swap applied"
    );
    assert_eq!(s.tick, 2, "flushed Swap applied its tick");
    assert_eq!(s.liquidity, 3_000_000, "flushed Swap applied liquidity");
    assert_eq!(
        s.tick_data.get(&60).unwrap().liquidity_gross,
        U128::from(125),
        "flushed Mint applied after the Swap (seed 100 + 25)"
    );
}

/// Reorg-during-quarantine edge (documented): a reorg that changes
/// on-chain@`pinned_block` surfaces as a step-2 `VerificationMismatchError`
/// (fail-fast) — the pinned pair reflects pre-reorg state, on-chain
/// reflects post-reorg. This test documents that the pin (the verified
/// pair) is a SEPARATE clone, so a reorg's `restore_before_block` on the
/// live pool state does NOT corrupt the already-consumed pin; the
/// reorg's effect on the retained tail is a known gap (the flush-at-Live
/// would re-apply reorged-block events) that is mitigation-gated to the
/// reorg coordinator (out of scope: the quarantine seam does not rewrite the reorg
/// path). Here we assert the pin-independence property.
#[test]
fn reorg_during_quarantine_pin_is_independent_of_live_rollback() {
    use alloy::primitives::U128;
    let pool_manager = Address::from([0x44u8; 20]);
    let pool_id_bytes: [u8; 32] = [0xeeu8; 32];
    let mut core = BotState::new();
    let pool_id = register_v4_on_core(&mut core, 10);
    PoolLookup::V4 {
        pool_manager,
        pool_id: pool_id_bytes,
    }
    .begin_registration_quarantine(&mut core);
    core.concentrated_liquidity_mut()
        .advance_pump_complete_cutoff(10);
    // A complete-block Mint at 10 (applied at drain), then pin.
    assert_eq!(
        core.apply_liquidity_update(
            PoolLookup::V4 {
                pool_manager,
                pool_id: pool_id_bytes,
            },
            PoolLiquidityUpdate::from_v4_wire(60, 120, I256::try_from(50i128).unwrap(), 10)
                .unwrap(),
        ),
        Ok(ApplyOutcome::Buffered(BufferKind::Pump)),
        "the complete-block Mint is staged for the drain"
    );
    PoolLookup::V4 {
        pool_manager,
        pool_id: pool_id_bytes,
    }
    .pump(&mut core);
    PoolLookup::V4 {
        pool_manager,
        pool_id: pool_id_bytes,
    }
    .pin_post_drain(&mut core);
    let (tick_data, pinned_block) = PoolLookup::V4 {
        pool_manager,
        pool_id: pool_id_bytes,
    }
    .take_post_drain(&mut core)
    .expect("Tracked pool pins");
    assert_eq!(pinned_block, 10);
    assert_eq!(tick_data.get(&60).unwrap().liquidity_gross, U128::from(150));
    // Now a reorg rolls back block 10 on the LIVE pool state. The
    // already-consumed pin (a clone) is UNAFFECTED — verify @ pinned_block
    // 10 would compare this frozen pair against post-reorg on-chain@10
    // (which lacks the Mint) → mismatch → fail-fast (the reorg surfaces).
    core.restore_pool_before_block(pool_id, 10);
    let s = core
        .pool_slice::<degenbot_pools::V4PoolState>(pool_id)
        .unwrap();
    assert_eq!(
        s.tick_data.get(&60).unwrap().liquidity_gross,
        U128::from(100),
        "live state rolled back the Mint"
    );
    // The pin (consumed above) is independent — it still holds (150, 10),
    // a frozen snapshot the verify compares against post-reorg on-chain.
    // (No re-assertion of the pin value: it was moved out by take_*.)
}

// ── the apply doors report the routing verdict whole ─────────────────
//
// `apply_liquidity_update` / `apply_swap` / `apply_swap_update` return the
// router's `ApplyOutcome` per family, so the staging that keeps a not-yet-live
// pool's tick mutation alive (`Buffered(Pump)`) stays distinguishable from a
// sanctioned `NoOp` drop. These tests pin the verdict at the door.

#[test]
fn v3_liquidity_update_door_reports_the_pump_buffer_for_a_quarantined_pool() {
    use crate::concentrated_liquidity_route::{ApplyOutcome, BufferKind};
    use crate::PoolTickCoverage;
    use crate::{RegisterV3PoolParams, TickInfo};
    use alloy::primitives::U128;

    let mut core = BotState::new();
    let pool_addr = Address::from([0x91u8; 20]);
    let mut tick_data = HashMap::new();
    tick_data.insert(
        60,
        TickInfo {
            liquidity_gross: U128::from(100),
            liquidity_net: 100i128,
            block: 0,
        },
    );
    let pool_id = core
        .register_v3_pool(&RegisterV3PoolParams {
            address: pool_addr,
            token0: Address::ZERO,
            token1: Address::from([1u8; 20]),
            fee: 3_000,
            tick_spacing: 60,
            factory: Address::ZERO,
            sqrt_price_x96: U256::from(1u128) << 96,
            liquidity: 1_000_000,
            tick: 0,
            tick_data,
            update_block: 10,
            tick_data_block: None,
            coverage: PoolTickCoverage::Tracked,
            fetcher: None,
            ..Default::default()
        })
        .expect("test setup: tracked V3 registration");
    // A Tracked pool registers `Quarantined`; re-assert the seam so the door
    // is exercised against the not-yet-live pool explicitly.
    PoolLookup::from_address(pool_addr).begin_registration_quarantine(&mut core);
    assert_eq!(
        core.pool_slice::<degenbot_pools::V3PoolState>(pool_id)
            .unwrap()
            .registration_lifecycle,
        RegistrationLifecycle::Quarantined,
        "precondition: the pool is registered but not live"
    );

    let outcome = core.apply_liquidity_update(
        PoolLookup::from_address(pool_addr),
        PoolLiquidityUpdate::new(60, 120, 500_i128, 11),
    );
    assert_eq!(
        outcome,
        Ok(ApplyOutcome::Buffered(BufferKind::Pump)),
        "a quarantined pool's tick mutation is STAGED — the door must not \
         report it as a drop"
    );
    assert_eq!(core.buffered_event_count(&pool_addr), 1);
}

#[test]
fn v4_liquidity_update_door_reports_the_pump_buffer_for_a_quarantined_pool() {
    use crate::concentrated_liquidity_route::{ApplyOutcome, BufferKind};

    let pool_manager = Address::from([0x44u8; 20]);
    let pool_id_bytes: [u8; 32] = [0xeeu8; 32];
    let mut core = BotState::new();
    let pool_id = register_v4_on_core(&mut core, 10);
    PoolLookup::V4 {
        pool_manager,
        pool_id: pool_id_bytes,
    }
    .begin_registration_quarantine(&mut core);
    assert_eq!(
        core.pool_slice::<degenbot_pools::V4PoolState>(pool_id)
            .unwrap()
            .registration_lifecycle,
        RegistrationLifecycle::Quarantined,
        "precondition: the pool is registered but not live"
    );

    let outcome = core.apply_liquidity_update(
        PoolLookup::V4 {
            pool_manager,
            pool_id: pool_id_bytes,
        },
        PoolLiquidityUpdate::from_v4_wire(60, 120, I256::try_from(-500i128).unwrap(), 11).unwrap(),
    );
    assert_eq!(
        outcome,
        Ok(ApplyOutcome::Buffered(BufferKind::Pump)),
        "a quarantined pool's tick mutation is STAGED — the door must not \
         report it as a drop"
    );
    assert_eq!(
        core.concentrated_liquidity
            .v4_buffer
            .event_count(&(pool_manager, pool_id_bytes)),
        1
    );
}

#[test]
fn v3_liquidity_update_door_reports_the_pump_buffer_for_an_unregistered_pool() {
    use crate::concentrated_liquidity_route::{ApplyOutcome, BufferKind};

    let mut core = BotState::new();
    let pool_addr = Address::from([0x93u8; 20]);
    // Live × Unregistered × TickMutation is the staged-mutation row: tick
    // data cannot be retro-supplied, so the door stages instead of dropping.
    let outcome = core.apply_liquidity_update(
        PoolLookup::from_address(pool_addr),
        PoolLiquidityUpdate::new(60, 120, 500_i128, 11),
    );
    assert_eq!(
        outcome,
        Ok(ApplyOutcome::Buffered(BufferKind::Pump)),
        "an unregistered pool's tick mutation is STAGED, not dropped"
    );
    assert_eq!(core.buffered_event_count(&pool_addr), 1);
}

#[test]
fn v4_liquidity_update_door_reports_the_pump_buffer_for_an_unregistered_pool() {
    use crate::concentrated_liquidity_route::{ApplyOutcome, BufferKind};

    let pool_manager = Address::from([0x44u8; 20]);
    let pool_id_bytes: [u8; 32] = [0xeeu8; 32];
    let mut core = BotState::new();
    let outcome = core.apply_liquidity_update(
        PoolLookup::V4 {
            pool_manager,
            pool_id: pool_id_bytes,
        },
        PoolLiquidityUpdate::from_v4_wire(60, 120, I256::try_from(500i128).unwrap(), 11).unwrap(),
    );
    assert_eq!(
        outcome,
        Ok(ApplyOutcome::Buffered(BufferKind::Pump)),
        "an unregistered pool's tick mutation is STAGED, not dropped"
    );
    assert_eq!(
        core.concentrated_liquidity
            .v4_buffer
            .event_count(&(pool_manager, pool_id_bytes)),
        1
    );
}

#[test]
fn live_pool_swap_doors_report_applied() {
    use crate::concentrated_liquidity_route::ApplyOutcome;

    let mut core = BotState::new();
    // V3: a Sparse registration lands `Live` (direct-apply).
    let pool_addr = Address::from([0x94u8; 20]);
    let v3_id = register_v3_on_core(&mut core, pool_addr, 0);
    assert_eq!(
        core.apply_swap(pool_addr, U256::from(2u128) << 96, 2_000_000, 1, 5, &[],),
        Ok(ApplyOutcome::Applied(v3_id)),
        "a swap on a live pool applies directly and names the pool"
    );

    // V4: a Tracked registration is `Quarantined`; release it to `Live`.
    let pool_manager = Address::from([0x44u8; 20]);
    let pool_id_bytes: [u8; 32] = [0xeeu8; 32];
    let v4_id = register_v4_on_core(&mut core, 10);
    PoolLookup::V4 {
        pool_manager,
        pool_id: pool_id_bytes,
    }
    .mark_registration_live(&mut core);
    assert_eq!(
        core.apply_swap_update(
            &V4SwapUpdate {
                pool_manager,
                pool_id: pool_id_bytes,
                sqrt_price_x96: U256::from(2u128) << 96,
                liquidity: 2_000_000,
                tick: 1,
                tick_priors: Box::default(),
            },
            11,
        ),
        Ok(ApplyOutcome::Applied(v4_id)),
        "a swap on a live pool applies directly and names the pool"
    );
}
