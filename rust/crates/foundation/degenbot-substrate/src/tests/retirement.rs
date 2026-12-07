use super::*;
use crate::concentrated_liquidity_route::Phase;
use degenbot_pools::{BufferedPoolEvent, BufferedV3LiquidityUpdate, BufferedV3PoolEvent};

fn v3_params(addr: Address) -> RegisterV3PoolParams {
    RegisterV3PoolParams {
        address: addr,
        token0: make_token0(),
        token1: make_token1(),
        fee: 3_000,
        tick_spacing: 60,
        factory: make_factory(),
        sqrt_price_x96: U256::from(1u64) << 96,
        liquidity: 1_000_000,
        tick: 0,
        tick_data: HashMap::new(),
        update_block: 0,
        tick_data_block: None,
        coverage: PoolTickCoverage::Sparse,
        fetcher: None,
        ..Default::default()
    }
}

fn stage_live_activity(core: &mut BotState, addr: Address, block: u64) {
    core.route_event(
        Phase::Live,
        PoolLookup::from_address(addr),
        BufferedPoolEvent::V3(BufferedV3PoolEvent::Liquidity(BufferedV3LiquidityUpdate {
            tick_lower: -100,
            tick_upper: 100,
            liquidity_delta: 500,
            block_number: block,
        })),
        &[],
    )
    .expect("a live-phase tick mutation for an unregistered pool stages into the pump buffer");
}

/// Retirement drops every per-key container: the entry table, both key
/// indexes, the quarantine set, the family buffers, and the event horizon.
#[test]
fn retirement_drops_every_container_naming_the_pool() {
    let mut core = BotState::new();
    let addr = Address::from([0x5au8; 20]);
    stage_live_activity(&mut core, addr, 10);
    let pool_id = core
        .register_v3_pool(&v3_params(addr))
        .expect("test setup: V3 registration");
    assert!(core.quarantine_pool(pool_id));

    assert!(core.unregister_pool(PoolLookup::from_address(addr)));

    assert_eq!(
        core.pool_id_by_address(&addr),
        None,
        "the key binding is gone"
    );
    assert_eq!(core.pool_count(), 0, "the entry is gone");
    assert!(
        !core.is_pool_quarantined(pool_id),
        "a retired id is never reported as quarantined"
    );
    assert_eq!(
        core.quarantined_pool_count(),
        0,
        "the quarantine set drops the retired id"
    );
    assert_eq!(
        core.buffered_event_count(&addr),
        0,
        "the family buffer drops the retired key"
    );
    assert_eq!(
        core.concentrated_liquidity().event_horizon(&addr),
        0,
        "the event horizon drops the retired key"
    );
}

/// A re-registration under a retired key starts from nothing: fresh id, no
/// quarantine membership, no buffered events, no witnessed horizon.
#[test]
fn re_registration_starts_unquarantined_and_unbuffered() {
    let mut core = BotState::new();
    let addr = Address::from([0x5bu8; 20]);
    let first = core
        .register_v3_pool(&v3_params(addr))
        .expect("test setup: V3 registration");
    stage_live_activity(&mut core, addr, 20);
    assert!(core.quarantine_pool(first));
    assert!(core.unregister_pool(PoolLookup::from_address(addr)));

    let second = core
        .register_v3_pool(&v3_params(addr))
        .expect("a retired key re-registers");
    assert_ne!(second, first, "a retired id is not recycled");
    assert!(
        !core.is_pool_quarantined(second),
        "a re-registered pool starts unquarantined"
    );
    assert_eq!(core.quarantined_pool_count(), 0);
    assert_eq!(
        core.buffered_event_count(&addr),
        0,
        "no stale buffered event replays onto the fresh pool"
    );
    assert_eq!(
        core.concentrated_liquidity().event_horizon(&addr),
        0,
        "no stale witness horizon carries over onto the fresh pool"
    );
}

/// A retirement that names no registration changes nothing, and a retired id
/// holds no quarantine membership left to release.
#[test]
fn unregister_of_an_unknown_key_leaves_the_quarantine_set_unchanged() {
    let mut core = BotState::new();
    let live = Address::from([0x5cu8; 20]);
    let live_id = core
        .register_v3_pool(&v3_params(live))
        .expect("test setup: V3 registration");
    assert!(core.quarantine_pool(live_id));

    let leaving = Address::from([0x5du8; 20]);
    let retired_id = core
        .register_v3_pool(&v3_params(leaving))
        .expect("test setup: second V3 registration");
    assert!(core.quarantine_pool(retired_id));
    assert!(core.unregister_pool(PoolLookup::from_address(leaving)));

    assert!(
        !core.unregister_pool(PoolLookup::from_address(Address::from([0x5fu8; 20]))),
        "an unknown key retires nothing"
    );
    assert!(
        !core.release_pool(retired_id),
        "a retired id holds no quarantine membership to release"
    );
    assert!(
        core.is_pool_quarantined(live_id),
        "the live pool's quarantine membership is untouched"
    );
    assert_eq!(core.quarantined_pool_count(), 1);
}

/// No container answers for a retired id: not the family state, not the
/// quarantine set, not a transition.
#[test]
fn a_retired_id_is_never_reported_as_an_existing_pool() {
    let mut core = BotState::new();
    let addr = Address::from([0x60u8; 20]);
    let retired = core
        .register_v3_pool(&v3_params(addr))
        .expect("test setup: V3 registration");
    assert!(core.quarantine_pool(retired));
    assert!(core.unregister_pool(PoolLookup::from_address(addr)));

    assert!(
        core.pool_slice::<degenbot_pools::V3PoolState>(retired)
            .is_none(),
        "no family state answers for a retired id"
    );
    assert!(!core.is_pool_quarantined(retired));
    assert!(
        !core.quarantine_pool(retired),
        "a retired id cannot be quarantined"
    );
    assert!(!core.release_pool(retired), "nor released");
    assert_eq!(core.quarantined_pool_count(), 0);
}
