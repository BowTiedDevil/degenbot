//! The live map advances through the liquidity map's one door.
//!
//! The pools' live writer (`apply_liquidity_update`) and the historical feeder
//! apply the SAME movement deltas, so the two must reach byte-identical
//! canonical rows — and the live row type must BE the map's row type.

#![expect(clippy::expect_used)]

use alloy::primitives::{aliases::I256, U128, U256};
use hashbrown::{HashMap, HashSet};

use degenbot_math::concentrated_liquidity::liquidity_map::{
    ChainPosition, Feeder, LiquidityDelta, LiquidityMap,
};
use degenbot_math::concentrated_liquidity::liquidity_mapping::LiquidityAtTick;
use degenbot_math::concentrated_liquidity::tick_math::get_sqrt_ratio_at_tick_internal;
use degenbot_pools::{
    ConcentratedLiquidityPoolMut, PoolTickCoverage, RegistrationLifecycle, ReorgJournal, TickInfo,
    TickRangeCache, V3BlockDelta, V3PoolState,
};

const SPACING: i32 = 10;

fn live_pool() -> V3PoolState {
    V3PoolState {
        sqrt_price_x96: U256::from(get_sqrt_ratio_at_tick_internal(0).expect("tick 0 ratio")),
        liquidity: 0,
        tick: 0,
        update_block: 0,
        tick_data_block: 0,
        initial_state_block: 0,
        tick_data: HashMap::new(),
        snapshot_seed: None,
        post_drain_snapshot: None,
        coverage: PoolTickCoverage::Tracked,
        known_bitmap_words: HashSet::new(),
        fetcher: None,
        journal: ReorgJournal::<V3BlockDelta>::new(8),
        state_nonce: 0,
        registration_lifecycle: RegistrationLifecycle::default(),
        cached_tick_ranges: parking_lot::Mutex::new(TickRangeCache::default()),
    }
}

/// The pool's registration seed: an empty row set stamped at the seed block,
/// which is the state a live pool starts from.
fn seeded_map() -> LiquidityMap {
    LiquidityMap::restored(
        SPACING,
        HashMap::new(),
        Some(ChainPosition::at_block(0)),
        None,
    )
}

fn movement(block: u64, tick_lower: i32, tick_upper: i32, amount: i64) -> LiquidityDelta {
    LiquidityDelta::range(
        ChainPosition::at_log(block, 0),
        tick_lower,
        tick_upper,
        I256::try_from(amount).expect("amount fits I256"),
    )
}

fn movements() -> Vec<LiquidityDelta> {
    vec![
        movement(11, -1000, 1000, 1_000_000),
        movement(12, -1000, 1000, 250_000),
        movement(13, -500, 500, 500_000),
        movement(14, -500, 500, -500_000),
        movement(15, -1000, 1000, -1_000_000),
    ]
}

#[test]
fn the_live_map_advances_through_the_module_door() {
    let mut pool = live_pool();
    let mut map = seeded_map();
    for delta in movements() {
        pool.apply_liquidity_update(
            delta.tick_lower,
            delta.tick_upper,
            i128::try_from(delta.liquidity_delta).expect("delta fits i128"),
            delta.position.block(),
        );
        map.apply_canonical(&delta, Feeder::Live)
            .expect("the map admits the movement");
    }
    assert!(!pool.tick_data.is_empty());
    assert_eq!(pool.tick_data, *map.tick_data());
}

#[test]
fn the_live_mid_flight_state_matches_the_map() {
    let mut pool = live_pool();
    let mut map = seeded_map();
    let movements = movements();
    for delta in &movements[..3] {
        pool.apply_liquidity_update(
            delta.tick_lower,
            delta.tick_upper,
            i128::try_from(delta.liquidity_delta).expect("delta fits i128"),
            delta.position.block(),
        );
        map.apply_canonical(delta, Feeder::Live)
            .expect("the map admits the movement");
    }
    assert_eq!(pool.tick_data, *map.tick_data());
}

#[test]
fn one_row_type_is_shared() {
    let row: TickInfo = LiquidityAtTick {
        liquidity_net: -7,
        liquidity_gross: U128::from(9u128),
        block: 5,
    };
    assert_eq!(row.liquidity_net, -7);
}
