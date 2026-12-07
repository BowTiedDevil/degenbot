use super::*;

// -----------------------------------------------------------------------
// Balancer weighted solve branch
// -----------------------------------------------------------------------
/// Two-token Balancer weighted pool params, 50/50 weights, 0.1% fee.
fn balancer_weighted_5050_params(
    addr: Address,
    balance0: u128,
    balance1: u128,
) -> crate::bot_core::RegisterBalancerWeightedPoolParams {
    crate::bot_core::RegisterBalancerWeightedPoolParams {
        address: addr,
        vault: Address::repeat_byte(0xba),
        pool_id: [0u8; 32],
        tokens: vec![Address::repeat_byte(0x01), Address::repeat_byte(0x02)],
        weights: vec![
            U256::from(500_000_000_000_000_000u128),
            U256::from(500_000_000_000_000_000u128),
        ],
        scaling_factors: vec![U256::from(1u64), U256::from(1u64)],
        swap_fee: 1_000_000_000_000_000u128, // 0.1% of 1e18
        pow_version: 2,
        // Balances are passed as token amounts; multiply by 1e18 to
        // upscale to 18-decimal fixed-point (scaling_factors=[1,1]).
        balances: vec![
            U256::from(balance0) * U256::from(10u64).pow(U256::from(18u64)),
            U256::from(balance1) * U256::from(10u64).pow(U256::from(18u64)),
        ],
        update_block: 0,
    }
}
/// 80/20 weighted pool params.
fn balancer_weighted_8020_params(
    addr: Address,
    balance0: u128,
    balance1: u128,
) -> crate::bot_core::RegisterBalancerWeightedPoolParams {
    crate::bot_core::RegisterBalancerWeightedPoolParams {
        address: addr,
        vault: Address::repeat_byte(0xba),
        pool_id: [0u8; 32],
        tokens: vec![Address::repeat_byte(0x01), Address::repeat_byte(0x02)],
        weights: vec![
            U256::from(800_000_000_000_000_000u128),
            U256::from(200_000_000_000_000_000u128),
        ],
        scaling_factors: vec![U256::from(1u64), U256::from(1u64)],
        swap_fee: 1_000_000_000_000_000u128,
        pow_version: 2,
        balances: vec![
            U256::from(balance0) * U256::from(10u64).pow(U256::from(18u64)),
            U256::from(balance1) * U256::from(10u64).pow(U256::from(18u64)),
        ],
        update_block: 0,
    }
}
/// ADR-107 D10: a homogeneous Balancer-weighted route is refused at the
/// registration door, before the registry and any eager solve.
#[test]
fn balancer_weighted_route_refuses_at_registration() {
    let mut engine = ArbitrageEngine::new();
    let pool_a = engine
        .core
        .write_at(degenbot_substrate::state_lock::LockSite::Solver)
        .register_balancer_weighted_pool(&balancer_weighted_5050_params(
            Address::from([0xd3u8; 20]),
            1000,
            2000,
        ))
        .expect("balancer weighted registration");
    let pool_b = engine
        .core
        .write_at(degenbot_substrate::state_lock::LockSite::Solver)
        .register_balancer_weighted_pool(&balancer_weighted_5050_params(
            Address::from([0xd4u8; 20]),
            1000,
            1950,
        ))
        .expect("balancer weighted registration");
    let refusal = refused_registration(
        &mut engine,
        vec![
            PoolHop {
                pool_id: pool_a,
                zero_for_one: true,
            },
            PoolHop {
                pool_id: pool_b,
                zero_for_one: false,
            },
        ],
    );
    assert_eq!(
        refusal.family(),
        Some(degenbot_pools::Family::BalancerWeighted)
    );
    assert_eq!(refusal.hop(), Some(0));
    assert!(engine.cycle.path_resolved.is_empty());
}

#[test]
fn balancer_weighted_5050_finds_profitable_arb() {
    let engine = ArbitrageEngine::new();
    let one = U256::from(10u64).pow(U256::from(18u64));
    let _ = one; // reserved for future reserve-scale assertions
                 // Pool A: 1000 token0 / 2000 token1 (50/50 — reduces to constant product)
    let pool_a = engine
        .core
        .write_at(degenbot_substrate::state_lock::LockSite::Solver)
        .register_balancer_weighted_pool(&balancer_weighted_5050_params(
            Address::from([0xd1u8; 20]),
            1000,
            2000,
        ))
        .expect("balancer weighted registration");
    // Pool B: 1000 token0 / 1950 token1 (mispriced — cheaper token1 here)
    let pool_b = engine
        .core
        .write_at(degenbot_substrate::state_lock::LockSite::Solver)
        .register_balancer_weighted_pool(&balancer_weighted_5050_params(
            Address::from([0xd2u8; 20]),
            1000,
            1950,
        ))
        .expect("balancer weighted registration");
    // Path: token0 → token1 (pool A) → token0 (pool B)
    let resolved = resolve_unregistered(
        &engine,
        &[
            (pool_a, HopType::BalancerWeighted, true),
            (pool_b, HopType::BalancerWeighted, false),
        ],
    );
    let r = ::degenbot_pools::solve::solve_path(&resolved, &::degenbot_pools::GateDeps::offline())
        .result
        .expect("a profitable 50/50 weighted cycle solves");
    assert!(
        !r.optimal_input.is_zero(),
        "optimal input should be non-zero"
    );
    assert!(!r.profit.is_zero(), "profit should be non-zero");
}
#[test]
fn balancer_weighted_8020_finds_profitable_arb() {
    let engine = ArbitrageEngine::new();
    // 80/20 pools with a mispricing to create an arb cycle.
    let pool_a = engine
        .core
        .write_at(degenbot_substrate::state_lock::LockSite::Solver)
        .register_balancer_weighted_pool(&balancer_weighted_8020_params(
            Address::from([0xe1u8; 20]),
            800_000,
            200_000,
        ))
        .expect("balancer weighted registration");
    let pool_b = engine
        .core
        .write_at(degenbot_substrate::state_lock::LockSite::Solver)
        .register_balancer_weighted_pool(&balancer_weighted_8020_params(
            Address::from([0xe2u8; 20]),
            800_000,
            195_000,
        ))
        .expect("balancer weighted registration");
    let resolved = resolve_unregistered(
        &engine,
        &[
            (pool_a, HopType::BalancerWeighted, true),
            (pool_b, HopType::BalancerWeighted, false),
        ],
    );
    let r = ::degenbot_pools::solve::solve_path(&resolved, &::degenbot_pools::GateDeps::offline())
        .result
        .expect("a profitable 80/20 weighted cycle solves");
    assert!(!r.optimal_input.is_zero());
    assert!(!r.profit.is_zero());
}
#[test]
fn balancer_weighted_5050_matches_v2_mobius_on_same_reserves() {
    // A 50/50 weighted pool IS constant product. The engine's Balancer
    // weighted solve must agree with the V2 Möbius solve on identical
    // reserves + fee.
    let mut engine = ArbitrageEngine::new();
    // V2 pools: 0.3% fee, 1000/2000 reserves in 18-decimal (matching BW scale).
    let v2_a = engine.register_v2_pool(
        Address::from([0xf1u8; 20]),
        (U256::from(1000u64) * U256::from(10u64).pow(U256::from(18u64))).to::<U112>(),
        (U256::from(2000u64) * U256::from(10u64).pow(U256::from(18u64))).to::<U112>(),
        GAMMA_03,
        FEE_DENOM_03,
    );
    let v2_b = engine.register_v2_pool(
        Address::from([0xf2u8; 20]),
        (U256::from(1000u64) * U256::from(10u64).pow(U256::from(18u64))).to::<U112>(),
        (U256::from(1950u64) * U256::from(10u64).pow(U256::from(18u64))).to::<U112>(),
        GAMMA_03,
        FEE_DENOM_03,
    );
    // Balancer 50/50 weighted pools with 0.3% fee, same reserves.
    let bw_params = |addr: Address, b0: u128, b1: u128| {
        crate::bot_core::RegisterBalancerWeightedPoolParams {
            address: addr,
            vault: Address::repeat_byte(0xba),
            pool_id: [0u8; 32],
            tokens: vec![Address::repeat_byte(0x01), Address::repeat_byte(0x02)],
            weights: vec![
                U256::from(500_000_000_000_000_000u128),
                U256::from(500_000_000_000_000_000u128),
            ],
            scaling_factors: vec![U256::from(1u64), U256::from(1u64)],
            swap_fee: 3_000_000_000_000_000u128, // 0.3% of 1e18
            pow_version: 2,
            balances: vec![
                U256::from(b0) * U256::from(10u64).pow(U256::from(18u64)),
                U256::from(b1) * U256::from(10u64).pow(U256::from(18u64)),
            ],
            update_block: 0,
        }
    };
    let bw_a = engine
        .core
        .write_at(degenbot_substrate::state_lock::LockSite::Solver)
        .register_balancer_weighted_pool(&bw_params(Address::from([0xf3u8; 20]), 1000, 2000))
        .expect("balancer weighted registration");
    let bw_b = engine
        .core
        .write_at(degenbot_substrate::state_lock::LockSite::Solver)
        .register_balancer_weighted_pool(&bw_params(Address::from([0xf4u8; 20]), 1000, 1950))
        .expect("balancer weighted registration");
    // Solve V2-V2 path
    register_path(
        &mut engine,
        vec![
            PoolHop {
                pool_id: v2_a,
                zero_for_one: true,
            },
            PoolHop {
                pool_id: v2_b,
                zero_for_one: false,
            },
        ],
    )
    .unwrap();
    let v2_results = engine.cycle.solve_all_ok(&engine.registry);
    let v2_profit = v2_results.values().next().unwrap().profit;
    // Solve Balancer-V2-V2 path (clear and re-solve)
    drop(
        engine
            .core
            .write_at(degenbot_substrate::state_lock::LockSite::Solver),
    );
    let resolved = resolve_unregistered(
        &engine,
        &[
            (bw_a, HopType::BalancerWeighted, true),
            (bw_b, HopType::BalancerWeighted, false),
        ],
    );
    let bw_result =
        ::degenbot_pools::solve::solve_path(&resolved, &::degenbot_pools::GateDeps::offline())
            .result
            .expect("the weighted path should solve");
    // The two profits should be in the same ballpark (within 1% of each
    // other — the Balancer weighted solve uses golden-section search, not
    // the exact Möbius closed form, so there's small search imprecision).
    let one_pct = v2_profit / U256::from(100u64);
    let diff = if v2_profit > bw_result.profit {
        v2_profit - bw_result.profit
    } else {
        bw_result.profit - v2_profit
    };
    assert!(
        diff <= one_pct,
        "50/50 weighted profit {} should match V2 Möbius profit {} within 1%",
        bw_result.profit,
        v2_profit,
    );
}
#[test]
fn balancer_weighted_mixed_with_v2_finds_arb() {
    let engine = ArbitrageEngine::new();
    let one_e18 = U256::from(10u64).pow(U256::from(18u64));
    // V2 pool: token0/token1, 1000/2000 in 18dp, 0.3% fee
    let v2 = engine.register_v2_pool(
        Address::from([0xa1u8; 20]),
        (U256::from(1000u64) * one_e18).to::<U112>(),
        (U256::from(2000u64) * one_e18).to::<U112>(),
        GAMMA_03,
        FEE_DENOM_03,
    );
    // Balancer weighted 50/50 pool: 1000/1950, 0.3% fee (mispriced)
    let bw_params = crate::bot_core::RegisterBalancerWeightedPoolParams {
        address: Address::from([0xa2u8; 20]),
        vault: Address::repeat_byte(0xba),
        pool_id: [0u8; 32],
        tokens: vec![Address::repeat_byte(0x01), Address::repeat_byte(0x02)],
        weights: vec![
            U256::from(500_000_000_000_000_000u128),
            U256::from(500_000_000_000_000_000u128),
        ],
        scaling_factors: vec![U256::from(1u64), U256::from(1u64)],
        swap_fee: 3_000_000_000_000_000u128, // 0.3%
        pow_version: 2,
        balances: vec![
            U256::from(1000u64) * U256::from(10u64).pow(U256::from(18u64)),
            U256::from(1950u64) * U256::from(10u64).pow(U256::from(18u64)),
        ],
        update_block: 0,
    };
    let bw = engine
        .core
        .write_at(degenbot_substrate::state_lock::LockSite::Solver)
        .register_balancer_weighted_pool(&bw_params)
        .expect("balancer weighted registration");
    // V2 → Balancer weighted path
    let resolved = resolve_unregistered(
        &engine,
        &[
            (v2, HopType::V2, true),
            (bw, HopType::BalancerWeighted, false),
        ],
    );
    // V2+Balancer-weighted is all-V2-or-weighted with no concentrated liquidity — should solve
    assert!(
        ::degenbot_pools::solve::solve_path(&resolved, &::degenbot_pools::GateDeps::offline())
            .result
            .is_some(),
        "should find V2+Balancer-weighted arb"
    );
}
#[test]
fn balancer_weighted_rejects_mixed_with_concentrated_liquidity() {
    use std::sync::Arc;
    let core = Arc::new(degenbot_substrate::state_lock::StateLock::new(
        degenbot_substrate::BotState::new(),
    ));
    // Register a Balancer weighted pool
    let bw = core
        .write_at(degenbot_substrate::state_lock::LockSite::Solver)
        .register_balancer_weighted_pool(&balancer_weighted_5050_params(
            Address::from([0xb1u8; 20]),
            1000,
            2000,
        ))
        .expect("balancer weighted registration");
    // Register a V3 pool
    let v3 = core
        .write_at(degenbot_substrate::state_lock::LockSite::Solver)
        .register_v3_pool(&RegisterV3PoolParams {
            address: Address::from([0xc1u8; 20]),
            token0: Address::repeat_byte(0x01),
            token1: Address::repeat_byte(0x02),
            fee: 500,
            tick_spacing: 10,
            sqrt_price_x96: U256::from(1u64) << 96,
            tick: 0,
            liquidity: 1_000_000,
            tick_data: HashMap::new(),
            update_block: 0,
            tick_data_block: None,
            ..Default::default()
        })
        .expect("test setup: V3 registration");
    let mut engine = ArbitrageEngine::with_core(Arc::clone(&core));
    let refusal = refused_registration(
        &mut engine,
        vec![
            PoolHop {
                pool_id: bw,
                zero_for_one: true,
            },
            PoolHop {
                pool_id: v3,
                zero_for_one: false,
            },
        ],
    );
    assert_eq!(
        refusal.family(),
        Some(degenbot_pools::Family::BalancerWeighted)
    );
    assert_eq!(refusal.hop(), Some(0));
    assert_eq!(refusal.arm(), Some(degenbot_pools::Arm::Settlement));
    assert!(
        engine.cycle.path_resolved.is_empty(),
        "the refused route resolved nothing"
    );
}
