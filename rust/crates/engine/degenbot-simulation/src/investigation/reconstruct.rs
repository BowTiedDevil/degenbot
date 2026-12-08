//! Reconstruct captured-path pools from [`PoolData`](crate::investigation::PoolData)
//! into either a live `BotState` (via `register_*`) or standalone
//! `V3PoolState`/`V4PoolState` (for the oracle twins). Centralizes the
//! `tick_map`/`v4_pool_id_bytes`/`build_*_state` boilerplate every path-fixture
//! example previously re-derived.

#![expect(clippy::unwrap_used, clippy::expect_used)] // run-once investigation tooling

use hashbrown::HashMap;

use alloy::primitives::{aliases::U112, Address, B256, U256};

use degenbot_core::fee::FeeRatio;
use degenbot_decoders::v4_swap_decoder::V4PoolId;
use degenbot_pools::TickInfo;
use degenbot_pools::{DexVariant, RegisterV2PoolParams};
use degenbot_pools::{PoolTickCoverage, RegisterV3PoolParams, V3PoolState};
use degenbot_pools::{RegisterV4PoolParams, V4PoolKey, V4PoolState};
use degenbot_substrate::BotState;

use super::fixture::{PoolData, TickJson};

/// Convert a fixture's captured tick map (string keys, `liquidity_net/gross`)
/// into the `TickInfo` map the pool states need.
pub fn tick_map(data: &HashMap<String, TickJson>, block: u64) -> HashMap<i32, TickInfo> {
    data.iter()
        .map(|(t, v)| {
            (
                t.parse::<i32>().unwrap(),
                TickInfo {
                    liquidity_gross: alloy::primitives::U128::from(
                        v.liquidity_gross.parse::<u128>().unwrap(),
                    ),
                    liquidity_net: v.liquidity_net.parse::<i128>().unwrap(),
                    block,
                },
            )
        })
        .collect()
}

/// Parse a 32-byte `pool_id` hex string (`0x`+64) into the decoder's `V4PoolId`.
///
/// The text is held to the workspace's one prefix rule
/// (`degenbot_core::hex_utils::strip_hex_prefix`) and decoded by the shared
/// decoder — the hand-rolled chunk loop this replaced was a second decoder, and
/// `trim_start_matches` stripped every repeat, so a `0x0x…`-spelled captured
/// id registered a pool the fixture never named.
///
/// # Errors
///
/// Returns the refusal when the text is not one-prefixed 64-digit hex: a
/// best-guess id would register and simulate the wrong pool under the fixture's
/// captured identity.
pub fn v4_pool_id_bytes(hex: &str) -> Result<V4PoolId, String> {
    let body = degenbot_core::hex_utils::strip_hex_prefix(hex)
        .map_err(|error| format!("v4 pool id {hex:?}: {error}"))?;
    let bytes = alloy::hex::decode(body).map_err(|error| format!("v4 pool id {hex:?}: {error}"))?;
    let array: [u8; 32] = bytes
        .try_into()
        .map_err(|bytes: Vec<u8>| format!("v4 pool id {hex:?}: {} bytes, not 32", bytes.len()))?;
    Ok(array)
}

/// Default V2 fee (Sushi/Uni 0.3%) when the fixture carries no
/// `fee_gamma`/`fee_denom`.
pub const V2_DEFAULT_FEE: (u64, u64) = (997, 1000);

/// Register a captured V2 pool into `core`. Returns the bot's pool id.
///
/// Fee: `fee_gamma`/`fee_denom` from the fixture when present, else the Sushi
/// `997/1000` default (matches the legacy `_v2_get_amount_out` convention the
/// live bot uses).
pub fn register_v2(core: &mut BotState, p: &PoolData) -> Result<u64, String> {
    // The fixture's own retained ratio when present, else the Sushi default;
    // an out-of-bound capture is refused rather than registered.
    let (gamma_numer, denominator) = match (p.fee_gamma, p.fee_denom) {
        (Some(g), Some(d)) => (g, d),
        _ => V2_DEFAULT_FEE,
    };
    let fee = FeeRatio::new(gamma_numer, denominator)
        .map_err(|refusal| format!("register_v2: unusable fee pair: {refusal}"))?;
    core.register_v2_pool(&RegisterV2PoolParams {
        address: p.address.expect("v2 pool address"),
        token0: p.token0.expect("v2 token0"),
        token1: p.token1.expect("v2 token1"),
        reserve0: U112::try_from(u128::try_from(p.reserve0.expect("v2 reserve0").0).unwrap())
            .unwrap(),
        reserve1: U112::try_from(u128::try_from(p.reserve1.expect("v2 reserve1").0).unwrap())
            .unwrap(),
        fee_token0: fee,
        fee_token1: fee,
        factory: Address::ZERO,
        deployer: Address::ZERO,
        init_hash: B256::ZERO,
        update_block: p.liquidity_update_block.unwrap_or(0),
        variant: DexVariant::UniswapV2,
        stable_swap: false,
    })
    .map_err(|e| format!("register_v2: {e:?}"))
}

/// Register a captured V3 pool into `core`. Returns the bot's pool id.
pub fn register_v3(core: &mut BotState, p: &PoolData) -> Result<u64, String> {
    register_v3_with(core, p, None, None)
}

/// `register_v3` with optional scalar overrides (used to probe a DB-stale
/// snapshot against verified-current on-chain `sqrt_price`/`tick`).
pub fn register_v3_with(
    core: &mut BotState,
    p: &PoolData,
    sqrt_override: Option<U256>,
    tick_override: Option<i32>,
) -> Result<u64, String> {
    let sqrt_price_x96 = sqrt_override.unwrap_or(p.sqrt_price_x96.expect("v3 sqrt_price_x96").0);
    let tick = tick_override.unwrap_or(p.tick.expect("v3 tick"));
    core.register_v3_pool(&RegisterV3PoolParams {
        address: p.address.expect("v3 pool address"),
        token0: p.token0.expect("v3 token0"),
        token1: p.token1.expect("v3 token1"),
        fee: p.fee_token0.expect("v3 fee"),
        tick_spacing: p.tick_spacing.expect("v3 tick_spacing"),
        factory: Address::ZERO,
        sqrt_price_x96,
        liquidity: u128::try_from(p.liquidity.expect("v3 liquidity").0).unwrap(),
        tick,
        tick_data: tick_map(
            &p.tick_data,
            p.liquidity_update_block.expect("v3 update_block"),
        ),
        update_block: p.liquidity_update_block.expect("v3 update_block"),
        tick_data_block: None,
        coverage: PoolTickCoverage::Tracked,
        deployer: Address::ZERO,
        init_hash: B256::ZERO,
        ..Default::default()
    })
    .map_err(|e| format!("register_v3: {e:?}"))
}

/// Register a captured V4 pool into `core`. Returns the bot's pool id.
pub fn register_v4(core: &mut BotState, p: &PoolData) -> Result<u64, String> {
    register_v4_with(core, p, None)
}

/// `register_v4` with an optional `protocol_fee` override (the DB does not hold
/// live V4 scalars; the fixture carries the captured value, and an investigation
/// may probe an alternate fee).
pub fn register_v4_with(
    core: &mut BotState,
    p: &PoolData,
    protocol_fee_override: Option<u32>,
) -> Result<u64, String> {
    core.register_v4_pool(&RegisterV4PoolParams {
        pool_manager: p.pool_manager.expect("v4 pool_manager"),
        pool_id: v4_pool_id_bytes(p.pool_id.as_ref().expect("v4 pool_id"))?,
        pool_key: V4PoolKey {
            currency0: p.currency0.expect("v4 currency0"),
            currency1: p.currency1.expect("v4 currency1"),
            fee: p.fee_currency0.expect("v4 fee"),
            tick_spacing: p.tick_spacing.expect("v4 tick_spacing"),
            // The REAL hook address from the fixture (captured from the DB
            // row). A ZERO default would break the keccak(pool_key) round-trip
            // and blind the ADR-037 guards in replay.
            hooks: p.hooks.unwrap_or_default(),
        },
        protocol_fee: protocol_fee_override.unwrap_or(p.protocol_fee.unwrap_or(0)),
        sqrt_price_x96: p.sqrt_price_x96.expect("v4 sqrt_price_x96").0,
        liquidity: u128::try_from(p.liquidity.expect("v4 liquidity").0).unwrap(),
        tick: p.tick.expect("v4 tick"),
        tick_data: tick_map(
            &p.tick_data,
            p.liquidity_update_block.expect("v4 update_block"),
        ),
        update_block: p.liquidity_update_block.expect("v4 update_block"),
        coverage: PoolTickCoverage::Tracked,
        ..Default::default()
    })
    .map_err(|e| format!("register_v4: {e:?}"))
}

/// Build a standalone `V3PoolState` from captured `PoolData` (no `BotState`) —
/// used to drive `v3_simulate_swap` (the tier-3 validated oracle twin).
pub fn build_v3_state(p: &PoolData) -> V3PoolState {
    let (_identity, state) = V3PoolState::from_params(
        RegisterV3PoolParams {
            address: p.address.expect("v3 pool address"),
            token0: p.token0.expect("v3 token0"),
            token1: p.token1.expect("v3 token1"),
            fee: p.fee_token0.expect("v3 fee"),
            tick_spacing: p.tick_spacing.expect("v3 tick_spacing"),
            factory: Address::ZERO,
            sqrt_price_x96: p.sqrt_price_x96.expect("v3 sqrt_price_x96").0,
            liquidity: u128::try_from(p.liquidity.expect("v3 liquidity").0).unwrap(),
            tick: p.tick.expect("v3 tick"),
            tick_data: tick_map(
                &p.tick_data,
                p.liquidity_update_block.expect("v3 update_block"),
            ),
            update_block: p.liquidity_update_block.expect("v3 update_block"),
            tick_data_block: None,
            coverage: PoolTickCoverage::Tracked,
            deployer: Address::ZERO,
            init_hash: B256::ZERO,
            ..Default::default()
        },
        8,
    );
    state
}

/// Build a standalone `V4PoolState` from captured `PoolData` (no `BotState`) —
/// used to drive `v4_simulate_swap`.
pub fn build_v4_state(p: &PoolData) -> V4PoolState {
    let params = RegisterV4PoolParams {
        pool_manager: p.pool_manager.expect("v4 pool_manager"),
        pool_id: v4_pool_id_bytes(p.pool_id.as_ref().expect("v4 pool_id"))
            .expect("v4 pool_id is one-prefixed hex"),
        pool_key: V4PoolKey {
            currency0: p.currency0.expect("v4 currency0"),
            currency1: p.currency1.expect("v4 currency1"),
            fee: p.fee_currency0.expect("v4 fee"),
            tick_spacing: p.tick_spacing.expect("v4 tick_spacing"),
            // Same as register_v4_with: carry the REAL hook address.
            hooks: p.hooks.unwrap_or_default(),
        },
        protocol_fee: p.protocol_fee.unwrap_or(0),
        sqrt_price_x96: p.sqrt_price_x96.expect("v4 sqrt_price_x96").0,
        liquidity: u128::try_from(p.liquidity.expect("v4 liquidity").0).unwrap(),
        tick: p.tick.expect("v4 tick"),
        tick_data: tick_map(
            &p.tick_data,
            p.liquidity_update_block.expect("v4 update_block"),
        ),
        update_block: p.liquidity_update_block.expect("v4 update_block"),
        coverage: PoolTickCoverage::Tracked,
        ..Default::default()
    };
    let (_identity, state) = V4PoolState::from_params(params, 8);
    state
}

#[cfg(test)]
mod hook_wiring_tests {
    //! Replay-vs-DB hook parity: a captured-path V4 pool with a
    //! nonzero hook address must register with the REAL hook in its identity so
    //! the pool key round-trips `keccak(abi.encode(pool_key))` and the ADR-037
    //! guard surface stays truthful in investigations.
    use super::*;
    use crate::investigation::fixture::Amount;
    use degenbot_substrate::BotState;

    #[test]
    fn replay_v4_pool_carries_hook_from_fixture() {
        let t0 = Address::new([0x22u8; 20]);
        let t1 = Address::new([0xa0u8; 20]);
        let mut hook_bytes = [0u8; 20];
        hook_bytes[19] = 0x80; // low16 = 0x0080 = BEFORE_SWAP (amount-modifying)
        let hook = Address::new(hook_bytes);
        let pm = Address::new([0x44u8; 20]);
        let pool_id = degenbot_pools::v4_pool_id(&V4PoolKey {
            currency0: t0,
            currency1: t1,
            fee: 100,
            tick_spacing: 4,
            hooks: hook,
        });
        let p = PoolData {
            pool_manager: Some(pm),
            pool_id: Some(format!("0x{}", alloy::hex::encode(pool_id))),
            currency0: Some(t0),
            currency1: Some(t1),
            fee_currency0: Some(100),
            tick_spacing: Some(4),
            tick: Some(0),
            sqrt_price_x96: Some(Amount(U256::from(1u128 << 96))),
            liquidity: Some(Amount(U256::from(1_000_000u64))),
            liquidity_update_block: Some(0),
            hooks: Some(hook),
            ..Default::default()
        };
        let mut core = BotState::new();
        let registered = register_v4(&mut core, &p).expect("register");
        let identity = core
            .pool_slice::<degenbot_pools::V4PoolIdentity>(registered)
            .expect("identity");
        assert_eq!(
            identity.pool_key.hooks, hook,
            "hook address must survive replay registration"
        );
        assert_eq!(
            degenbot_pools::v4_pool_id(&identity.pool_key),
            identity.pool_id,
            "replayed identity must round-trip the pool_id hash",
        );
    }
}

/// The captured `pool_id` door: a fixture's V4 id is a 32-byte hex string, and
/// a `0x0x…`-spelled one is not the id it resembles. The door refuses rather
/// than returning a best-guess id: a wrong id would register and simulate the
/// wrong pool under the fixture's captured identity.
#[cfg(test)]
mod v4_pool_id_tests {
    use super::v4_pool_id_bytes;

    fn canonical() -> String {
        format!("0x{}", "ab".repeat(32))
    }

    #[test]
    fn a_second_prefix_is_not_a_v4_pool_id() {
        let id = v4_pool_id_bytes(&canonical()).unwrap();
        assert_eq!(id, [0xabu8; 32], "the captured spelling parses");
        assert_eq!(
            v4_pool_id_bytes(&format!("0X{}", &canonical()[2..])).unwrap(),
            id,
            "one capital prefix names the same id"
        );
        for spelling in ["0x0x", "0x0X", "0X0x", "0X0X"] {
            let doubled = format!("{spelling}{}", "ab".repeat(32));
            let refusal = v4_pool_id_bytes(&doubled).expect_err("a second prefix is not a pool id");
            assert!(
                refusal.contains("more than one"),
                "{doubled}: the refusal names the rule it broke: {refusal}"
            );
        }
        assert!(
            v4_pool_id_bytes(&format!("0x{}", "ab".repeat(31))).is_err(),
            "a 31-byte id is not a V4 pool id"
        );
    }
}
