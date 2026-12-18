//! The V4 adapter's fixture seam for the merged concentrated liquidity state test suites
//! (ADR-080 D4): construction + event application for [`V4PoolState`],
//! reached through the shared `ClStateFixture` trait. Everything the shared
//! batteries assert lives in the state modules' tests
//! (`families/concentrated_liquidity/state_{journal,seeding,walk}/tests.rs`);
//! this impl only knows how to build and drive the adapter.

use super::V4PoolState;
use crate::families::concentrated_liquidity::state_fixture::{ClStateFixture, LIQ};
use crate::families::concentrated_liquidity::state_mutation::ConcentratedLiquidityPoolMut;
use crate::state::int_v3_hop::IntV3TickRangeSequence;
use crate::state::state_history::{ReorgJournal, V3BlockDelta};
use crate::state::v3_state::{PoolTickCoverage, RegistrationLifecycle};
use crate::TickInfo;
use alloy::primitives::{U128, U160, U256};
use degenbot_math::concentrated_liquidity::tick_math::{
    get_sqrt_ratio_at_tick_internal, get_tick_at_sqrt_ratio_internal,
};
use hashbrown::{HashMap, HashSet};

impl ClStateFixture for V4PoolState {
    #[expect(clippy::expect_used, reason = "the fixture liquidity fits i128")]
    fn with_position(liq: u128) -> Self {
        let sp_0 = U256::from(1u128) << 96;
        let liq_u128 = U256::from(liq).to::<U128>();
        let mut tick_data = HashMap::new();
        tick_data.insert(
            -60,
            TickInfo {
                liquidity_gross: liq_u128,
                liquidity_net: i128::try_from(liq).expect("fixture liquidity fits i128"),
                block: 0,
            },
        );
        tick_data.insert(
            60,
            TickInfo {
                liquidity_gross: liq_u128,
                liquidity_net: -i128::try_from(liq).expect("fixture liquidity fits i128"),
                block: 0,
            },
        );
        V4PoolState {
            sqrt_price_x96: sp_0,
            liquidity: liq,
            tick: 0,
            update_block: 0,
            tick_data_block: 0,
            initial_state_block: 0,
            state_nonce: 0,
            registration_lifecycle: RegistrationLifecycle::default(),
            protocol_fee: 0,
            tick_data,
            coverage: PoolTickCoverage::Tracked,
            known_bitmap_words: HashSet::new(),
            fetcher: None,
            journal: ReorgJournal::<V3BlockDelta>::new(8),
            snapshot_seed: None,
            post_drain_snapshot: None,
            cached_tick_ranges: parking_lot::Mutex::new(super::TickRangeCache::default()),
        }
    }

    fn pool_state() -> Self {
        // The rewind battery's registration-state pool: same shape, but an
        // empty depth-16 journal. The battery holds at most the registration
        // anchor plus five scripted events, so depth 16 never evicts a rewind
        // target under test.
        let mut state = Self::with_position(LIQ);
        state.journal = ReorgJournal::<V3BlockDelta>::new(16);
        state
    }

    fn seed_genesis(&mut self, block: u64) {
        ConcentratedLiquidityPoolMut::seed_genesis(self, block);
    }

    fn set_coverage(&mut self, coverage: PoolTickCoverage) {
        self.coverage = coverage;
    }

    fn apply_swap(
        &mut self,
        sqrt_price_x96: U256,
        liquidity: u128,
        tick: i32,
        block: u64,
        tick_priors: &[(i32, TickInfo)],
    ) {
        ConcentratedLiquidityPoolMut::apply_swap(
            self,
            sqrt_price_x96,
            liquidity,
            tick,
            block,
            tick_priors,
        );
    }

    fn apply_liquidity_update(&mut self, lower: i32, upper: i32, delta: i128, block: u64) {
        ConcentratedLiquidityPoolMut::apply_liquidity_update_unchecked(
            self, lower, upper, delta, block,
        );
    }

    fn replace_tick_data(
        &mut self,
        tick_data: HashMap<i32, TickInfo>,
        tick_data_block: u64,
        tick_spacing: i32,
    ) -> bool {
        ConcentratedLiquidityPoolMut::replace_tick_data(
            self,
            tick_data,
            tick_data_block,
            tick_spacing,
        )
    }

    fn merge_tick_word(&mut self, fetched: &crate::sim::tick_fetch::FetchedTickWord) -> bool {
        ConcentratedLiquidityPoolMut::merge_tick_word(self, fetched)
    }

    fn mark_words_known(&mut self, words: &[i32]) {
        ConcentratedLiquidityPoolMut::mark_bitmap_words_known(self, words);
    }

    fn build_int_sequence(
        &self,
        tick_spacing: i32,
        fee: u32,
        zero_for_one: bool,
    ) -> Option<IntV3TickRangeSequence> {
        // V4's packed `slot0.protocolFee` rides the adapter call as the
        // fee-combine input (zero in every fixture state here).
        V4PoolState::build_int_v4_sequence(self, tick_spacing, fee, zero_for_one)
    }

    fn state_nonce(&self) -> u64 {
        self.state_nonce
    }

    fn cached_slot(
        &self,
        zero_for_one: bool,
    ) -> crate::families::concentrated_liquidity::state_walk::CachedTickRanges {
        let cache = self.cached_tick_ranges.lock();
        if zero_for_one {
            cache.zfo.clone()
        } else {
            cache.ofz.clone()
        }
    }

    #[expect(clippy::expect_used, reason = "fixture tick is in the valid range")]
    fn set_tick(&mut self, tick: i32) {
        self.tick = tick;
        self.sqrt_price_x96 =
            U256::from(get_sqrt_ratio_at_tick_internal(tick).expect("fixture tick in range"));
    }

    fn set_sqrt_price(&mut self, sqrt_price_x96: U256) {
        self.sqrt_price_x96 = sqrt_price_x96;
        if let Some(tick) = U160::checked_from_limbs_slice(sqrt_price_x96.as_limbs())
            .and_then(|sqrt_u160| get_tick_at_sqrt_ratio_internal(sqrt_u160).ok())
        {
            self.tick = tick.as_i32();
        }
    }

    fn set_initial_state_block(&mut self, block: u64) {
        self.initial_state_block = block;
    }
}
