//! Registration-anchor fused lookups over the state lock (relocated with
//! `BotState` + `StateLock` per ADR-067; consumers live in the host
//! crate's registration lifecycle).

use alloy::primitives::Address;
use degenbot_decoders::v4_swap_decoder::V4PoolId;

use crate::state_lock::{LockSite, StateLock};
use crate::BotState;

/// Guard-scoped leases for the registration-anchor lookups.
///
/// Each accessor takes the `Registration` read exactly once — through
/// [`StateLock::read_with`] — and chains the whole two-step lookup inside that
/// one closure: V3 `address → pool_id → value`, V4
/// `(pool_manager, pool_id) → pool_id → value`. A caller receives the value,
/// never a guard, so no path here can hold read#1 while requesting read#2 on
/// the same lock: the nested-read self-deadlock (a writer queued between two
/// acquisitions) is not reachable from these lookups. Rationale, and the
/// single-step alternative, in the `NEVER NEST ACQUISITIONS` note on
/// [`crate::state_lock`].
///
/// The clock accessors return `0` when the pool is unregistered — the same
/// unset-clock sentinel as [`BotState::pool_tick_data_block`] — so the
/// caller's fallback to the aggregate snapshot block `S` is unchanged; the
/// spacing accessors return `None` for an unregistered key.
impl StateLock<BotState> {
    /// V3: pool address → `pool_id` → `tick_data_block` under one read lease.
    #[must_use]
    pub fn pool_tick_data_block_by_address(&self, address: &Address) -> u64 {
        self.read_with(LockSite::Registration, |state| {
            let Some(id) = state.pool_id_by_address(address) else {
                return 0;
            };
            state.pool_tick_data_block(id)
        })
    }

    /// V3: pool address → immutable tick spacing under one read lease.
    #[must_use]
    pub fn pool_tick_spacing_by_address(&self, address: &Address) -> Option<i32> {
        self.read_with(LockSite::Registration, |state| {
            let id = state.pool_id_by_address(address)?;
            state
                .pool_slice::<degenbot_pools::V3PoolIdentity>(id)
                .map(|identity| identity.tick_spacing)
        })
    }

    /// V4: `(pool_manager, pool_id)` → immutable tick spacing under one read
    /// lease.
    #[must_use]
    pub fn pool_tick_spacing_by_v4_key(
        &self,
        pool_manager: Address,
        pool_id: &V4PoolId,
    ) -> Option<i32> {
        self.read_with(LockSite::Registration, |state| {
            let id = state.pool_id_by_key(pool_manager, pool_id)?;
            state
                .pool_slice::<degenbot_pools::V4PoolIdentity>(id)
                .map(|identity| identity.pool_key.tick_spacing)
        })
    }

    /// V4: `(pool_manager, pool_id)` → `pool_id` → `tick_data_block` under one
    /// read lease.
    #[must_use]
    pub fn pool_tick_data_block_by_v4_key(&self, pool_manager: Address, pool_id: &V4PoolId) -> u64 {
        self.read_with(LockSite::Registration, |state| {
            let Some(id) = state.pool_id_by_key(pool_manager, pool_id) else {
                return 0;
            };
            state.pool_tick_data_block(id)
        })
    }
}

#[expect(clippy::expect_used)]
#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use alloy::primitives::{Address, U256};
    use hashbrown::HashMap;

    use super::{BotState, StateLock, V4PoolId};
    use crate::state_lock::LockSite;
    use crate::{PoolTickCoverage, RegisterV3PoolParams, RegisterV4PoolParams, V4PoolKey};

    fn new_core() -> Arc<StateLock<BotState>> {
        Arc::new(StateLock::new(BotState::new()))
    }

    // ── Fused single-acquisition lookups ────────────────────────
    //
    // The tests below pin the single-acquisition invariant of the leased
    // lookups, and calibrate the acquisition counter against the
    // one-expression composition that takes two reads.

    /// Register a V3 pool whose liquidity clock (`tick_data_block`) is
    /// `clock` — the value a fused lookup must return.
    fn reg_v3_with_clock(core: &mut BotState, address: Address, clock: u64) -> u64 {
        core.register_v3_pool(&RegisterV3PoolParams {
            address,
            token0: Address::ZERO,
            token1: Address::from([1u8; 20]),
            fee: 3000,
            tick_spacing: 60,
            factory: Address::ZERO,
            sqrt_price_x96: U256::from(1u128) << 96,
            liquidity: 1_000_000,
            tick: 0,
            tick_data: HashMap::new(),
            update_block: clock + 1,
            tick_data_block: Some(clock),
            coverage: PoolTickCoverage::Sparse,
            fetcher: None,
            ..Default::default()
        })
        .expect("test setup: V3 registration with a liquidity clock")
    }

    /// V4 twin of [`reg_v3_with_clock`], keyed by `(pool_manager, pool_id)`.
    fn reg_v4_with_clock(core: &mut BotState, pm: Address, pid: V4PoolId, clock: u64) -> u64 {
        core.register_v4_pool(&RegisterV4PoolParams {
            pool_manager: pm,
            pool_id: pid,
            pool_key: V4PoolKey {
                currency0: Address::ZERO,
                currency1: Address::from([1u8; 20]),
                fee: 500,
                tick_spacing: 10,
                hooks: Address::ZERO,
            },
            sqrt_price_x96: U256::from(1u128) << 96,
            liquidity: 1_000_000,
            tick: 0,
            tick_data: HashMap::new(),
            update_block: clock + 1,
            tick_data_block: Some(clock),
            state_view: alloy::primitives::Address::ZERO,
            protocol_fee: 0,
            coverage: degenbot_pools::PoolTickCoverage::Sparse,
            fetcher: None,
            known_bitmap_words: Vec::new(),
        })
        .expect("test setup: V4 registration with a liquidity clock")
    }

    /// A leased lookup takes the `Registration` read EXACTLY ONCE.
    ///
    /// The lock's test-only acquisition counter is the assertion because an
    /// in-process hang cannot be asserted cleanly. The pre-fusion one-expression
    /// composition is measured alongside as calibration, proving the counter can
    /// see a second (nested) acquisition.
    #[test]
    fn fused_lookups_acquire_the_registration_lock_exactly_once() {
        let core = new_core();
        let addr = Address::from([0x81u8; 20]);
        let pm = Address::from([0x91u8; 20]);
        let pid = [0xd1u8; 32];
        {
            let mut c = core.write_at(LockSite::Registration);
            reg_v3_with_clock(&mut c, addr, 4242);
            reg_v4_with_clock(&mut c, pm, pid, 7777);
        }

        // Calibration: the pre-fusion composition (read#1 held as the
        // expression temporary, read#2 inside the `map_or` closure) takes
        // TWO acquisitions. Single-threaded here, so it does not deadlock —
        // the queued-writer cycle is pinned by the host crate's registration-lifecycle tests.
        let before = core.read_acquires_for_tests();
        let legacy = core
            .read_at(LockSite::Registration)
            .pool_id_by_address(&addr)
            .map_or(0, |id| {
                core.read_at(LockSite::Registration)
                    .pool_tick_data_block(id)
            });
        assert_eq!(legacy, 4242);
        assert_eq!(
            core.read_acquires_for_tests() - before,
            2,
            "the pre-fusion composition takes two reads (counter calibration)"
        );

        let before = core.read_acquires_for_tests();
        let v3 = core.pool_tick_data_block_by_address(&addr);
        assert_eq!(
            core.read_acquires_for_tests() - before,
            1,
            "the fused V3 lookup must take exactly one Registration read"
        );
        assert_eq!(
            v3, 4242,
            "fused V3 lookup returns the pool's liquidity clock"
        );

        let before = core.read_acquires_for_tests();
        let v4 = core.pool_tick_data_block_by_v4_key(pm, &pid);
        assert_eq!(
            core.read_acquires_for_tests() - before,
            1,
            "the fused V4 lookup must take exactly one Registration read"
        );
        assert_eq!(
            v4, 7777,
            "fused V4 lookup returns the pool's liquidity clock"
        );

        let before = core.read_acquires_for_tests();
        assert_eq!(core.pool_tick_spacing_by_address(&addr), Some(60));
        assert_eq!(
            core.read_acquires_for_tests() - before,
            1,
            "the fused V3 tick-spacing lookup must take exactly one Registration read"
        );

        let before = core.read_acquires_for_tests();
        assert_eq!(core.pool_tick_spacing_by_v4_key(pm, &pid), Some(10));
        assert_eq!(
            core.read_acquires_for_tests() - before,
            1,
            "the fused V4 tick-spacing lookup must take exactly one Registration read"
        );

        // Unregistered keys keep the unset-clock sentinel 0, still one read.
        let before = core.read_acquires_for_tests();
        assert_eq!(
            core.pool_tick_data_block_by_address(&Address::from([0xeeu8; 20])),
            0
        );
        assert_eq!(core.pool_tick_data_block_by_v4_key(pm, &[0xeeu8; 32]), 0);
        assert_eq!(
            core.read_acquires_for_tests() - before,
            2,
            "one read per fused lookup, registered or not"
        );

        let before = core.read_acquires_for_tests();
        assert_eq!(
            core.pool_tick_spacing_by_address(&Address::from([0xeeu8; 20])),
            None
        );
        assert_eq!(core.pool_tick_spacing_by_v4_key(pm, &[0xeeu8; 32]), None);
        assert_eq!(
            core.read_acquires_for_tests() - before,
            2,
            "one read per fused spacing lookup, registered or not"
        );
    }

    /// The fused accessors stay live and coherent under a concurrent writer
    /// stampede: a lookup that took two reads with a queued writer between them
    /// would park (the cycle above). The acquisition counter pins the lock-order
    /// contract timing-free — exactly one read per fused lookup, so two per
    /// iteration; `recv_timeout` is only the hang watchdog so a regression
    /// fails the test instead of hanging the suite.
    #[test]
    fn fused_lookup_stays_live_under_concurrent_writer() {
        let core = new_core();
        let addr = Address::from([0x83u8; 20]);
        {
            let mut c = core.write_at(LockSite::Registration);
            reg_v3_with_clock(&mut c, addr, 4242);
        }

        let (observed_tx, observed_rx) = std::sync::mpsc::channel();
        let reader_core = Arc::clone(&core);
        let reader = std::thread::spawn(move || {
            let before = reader_core.read_acquires_for_tests();
            let observed: Vec<(u64, Option<i32>)> = (0..2_000)
                .map(|_| {
                    (
                        reader_core.pool_tick_data_block_by_address(&addr),
                        reader_core.pool_tick_spacing_by_address(&addr),
                    )
                })
                .collect();
            let acquires = reader_core.read_acquires_for_tests() - before;
            observed_tx
                .send((observed, acquires))
                .expect("send observations");
        });
        let writer_core = Arc::clone(&core);
        let writer = std::thread::spawn(move || {
            for block in 0..2_000 {
                writer_core
                    .write_at(LockSite::Registration)
                    .concentrated_liquidity_mut()
                    .advance_pump_complete_cutoff(block);
            }
        });

        let (observed, acquires) = observed_rx
            .recv()
            .expect("the reader completes under a concurrent writer (no nested-read cycle)");
        writer.join().expect("writer joins");
        reader.join().expect("reader joins");
        assert_eq!(observed.len(), 2_000);
        assert_eq!(
            acquires, 4_000,
            "two fused lookups per iteration, one Registration read each"
        );
        assert!(
            observed
                .iter()
                .all(|&(clock, spacing)| clock == 4242 && spacing == Some(60)),
            "every fused lookup observes the registered clock and tick spacing"
        );
    }
}
