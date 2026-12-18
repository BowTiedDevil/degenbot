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
/// decoder: one optional `0x`/`0X` prefix, exactly 64 hex digits, or refuse.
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
///
/// # Errors
///
/// Refuses a fixture whose `liquidity_update_block` is absent: the block the
/// reserves were measured at has no stand-in, and zero is a real block (a
/// replay at "genesis" would read as a measurement the capture never made).
pub fn register_v2(core: &mut BotState, p: &PoolData) -> Result<u64, String> {
    // The fixture's own retained ratio when BOTH halves are present, else the
    // Sushi default for a fixture that recorded neither; a half-recorded pair
    // is refused rather than silently defaulted.
    let (gamma_numer, denominator) = match (p.fee_gamma, p.fee_denom) {
        (Some(g), Some(d)) => (g, d),
        (None, None) => V2_DEFAULT_FEE,
        (Some(_), None) | (None, Some(_)) => {
            return Err(
                "register_v2: the fixture records only one half of the fee pair (fee_gamma/fee_denom must both be present)"
                    .to_owned(),
            );
        }
    };
    let fee = FeeRatio::new(gamma_numer, denominator)
        .map_err(|refusal| format!("register_v2: unusable fee pair: {refusal}"))?;
    // The reserves' measurement block is REQUIRED: zero is a real block, so an
    // absent stamp registered as zero replays the pool as if its reserves were
    // measured at genesis. A capture that did not record the block is refused.
    let update_block = p
        .liquidity_update_block
        .ok_or_else(|| "register_v2: the fixture records no liquidity_update_block".to_owned())?;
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
        update_block,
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
    // fact-fallback: an absent probe override is the recorded sqrt price, not a default
    let sqrt_price_x96 = sqrt_override.unwrap_or(p.sqrt_price_x96.expect("v3 sqrt_price_x96").0);
    // fact-fallback: an absent probe override is the recorded tick, not a default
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

/// The pool key a fixture's V4 pool describes, with the hook's ABSENCE resolved
/// only where the recorded `pool_id` re-derives from that hookless key.
///
/// The hook rides `keccak(abi.encode(pool_key))`, so `Address::ZERO` is a
/// measurement the hash confirms, never an assumption: a fixture whose id was
/// minted from a key that carries a hook is refused by name instead of being
/// registered (or simulated) as a pool the chain never minted.
fn v4_key_with_proven_hook(p: &PoolData, recorded_id: V4PoolId) -> Result<V4PoolKey, String> {
    let pool_key = V4PoolKey {
        currency0: p.currency0.expect("v4 currency0"),
        currency1: p.currency1.expect("v4 currency1"),
        fee: p.fee_currency0.expect("v4 fee"),
        tick_spacing: p.tick_spacing.expect("v4 tick_spacing"),
        // fact-fallback: a hookless key is Address::ZERO, and the recorded pool_id re-derives from it
        hooks: p.hooks.unwrap_or(Address::ZERO),
    };
    if p.hooks.is_none() {
        let derived = degenbot_pools::v4_pool_id(&pool_key);
        if derived.0 != recorded_id {
            return Err(format!(
                "the fixture records no hooks and its pool_id does not re-derive from a hookless key (derived {derived:#x})"
            ));
        }
    }
    Ok(pool_key)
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
    let recorded_id = v4_pool_id_bytes(p.pool_id.as_ref().expect("v4 pool_id"))?;
    let pool_key =
        v4_key_with_proven_hook(p, recorded_id).map_err(|e| format!("register_v4: {e}"))?;
    core.register_v4_pool(&RegisterV4PoolParams {
        pool_manager: p.pool_manager.expect("v4 pool_manager"),
        pool_id: recorded_id,
        pool_key,
        // A recorded zero protocol fee is a real zero; an unrecorded one is not.
        protocol_fee: protocol_fee_override
            .or(p.protocol_fee)
            .ok_or_else(|| String::from("register_v4: the fixture carries no protocol_fee"))?,
        sqrt_price_x96: p.sqrt_price_x96.expect("v4 sqrt_price_x96").0,
        liquidity: u128::try_from(p.liquidity.expect("v4 liquidity").0).unwrap(),
        tick: p.tick.expect("v4 tick"),
        tick_data: tick_map(
            &p.tick_data,
            p.liquidity_update_block.expect("v4 update_block"),
        ),
        update_block: p.liquidity_update_block.expect("v4 update_block"),
        coverage: PoolTickCoverage::Tracked,
        state_view: alloy::primitives::Address::ZERO,
        tick_data_block: None,
        fetcher: None,
        known_bitmap_words: Vec::new(),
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
    let recorded_id = v4_pool_id_bytes(p.pool_id.as_ref().expect("v4 pool_id"))
        .expect("v4 pool_id is one-prefixed hex");
    let params = RegisterV4PoolParams {
        pool_manager: p.pool_manager.expect("v4 pool_manager"),
        pool_id: recorded_id,
        // Same resolution as register_v4_with: the fixture's own hook address,
        // or ZERO only where the hash proves the hookless key.
        pool_key: v4_key_with_proven_hook(p, recorded_id)
            .expect("v4 key: hook recorded or proven absent"),
        protocol_fee: p.protocol_fee.expect("v4 protocol_fee"),
        sqrt_price_x96: p.sqrt_price_x96.expect("v4 sqrt_price_x96").0,
        liquidity: u128::try_from(p.liquidity.expect("v4 liquidity").0).unwrap(),
        tick: p.tick.expect("v4 tick"),
        tick_data: tick_map(
            &p.tick_data,
            p.liquidity_update_block.expect("v4 update_block"),
        ),
        update_block: p.liquidity_update_block.expect("v4 update_block"),
        coverage: PoolTickCoverage::Tracked,
        state_view: alloy::primitives::Address::ZERO,
        tick_data_block: None,
        fetcher: None,
        known_bitmap_words: Vec::new(),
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
    use crate::investigation::fixture::{Amount, PathFixture};
    use degenbot_substrate::BotState;

    const CAPTURE_73385: &str = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../../tests/fixtures/path73385_v4_block25706469.json"
    );
    const CAPTURE_5000: &str = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../../tests/fixtures/path5000_v2v4v3_block25704509.json"
    );
    const CAPTURE_110302: &str = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../../tests/fixtures/path110302_v3v4v2_block25711761.json"
    );
    const CAPTURE_182449: &str = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../../tests/fixtures/path182449_v4v4v2_block25731019.json"
    );

    /// Both committed captures record the pool key's hook address — recaptured
    /// from the PoolManager's `Initialize` event on the live node, so `hooks` is
    /// a measured field and never a default. Registering each captured V4 pool
    /// must keep the recorded hook in its identity: the key hashes to the
    /// captured `pool_id`, which a substituted hook address cannot.
    #[test]
    fn both_committed_captures_record_the_hook_address_and_round_trip_the_pool_id() {
        for path in [CAPTURE_73385, CAPTURE_5000] {
            let fixture = PathFixture::load(path).expect("fixture parses");
            let v4 = &fixture.pools["v4"];
            let recorded = v4.hooks.expect("pools.v4 records the hook address");
            let mut core = BotState::new();
            let registered = register_v4(&mut core, v4).expect("register");
            let identity = core
                .pool_slice::<degenbot_pools::V4PoolIdentity>(registered)
                .expect("identity");
            assert_eq!(
                identity.pool_key.hooks, recorded,
                "{path}: the recorded hook must survive registration"
            );
            assert_eq!(
                degenbot_pools::v4_pool_id(&identity.pool_key),
                identity.pool_id,
                "{path}: the recorded key must round-trip the captured pool_id"
            );
        }
    }

    /// An unrecorded hook is REFUSED, never defaulted to `Address::ZERO`: a
    /// missing field is not "this pool has no hooks", and the hook rides the
    /// key that `pool_id` hashes.
    #[test]
    fn a_fixture_without_a_recorded_hook_is_refused() {
        let p = PoolData {
            pool_manager: Some(Address::new([0x44u8; 20])),
            pool_id: Some(format!("0x{}", "ab".repeat(32))),
            currency0: Some(Address::new([0x22u8; 20])),
            currency1: Some(Address::new([0xa0u8; 20])),
            fee_currency0: Some(100),
            tick_spacing: Some(1),
            tick: Some(0),
            sqrt_price_x96: Some(Amount(U256::from(1u128 << 96))),
            liquidity: Some(Amount(U256::from(1_000_000u64))),
            liquidity_update_block: Some(0),
            protocol_fee: Some(0),
            hooks: None,
            ..Default::default()
        };
        let mut core = BotState::new();
        let refusal = register_v4_with(&mut core, &p, None)
            .expect_err("an unrecorded hook address must refuse, never default to ZERO");
        assert!(
            refusal.contains("hooks"),
            "the refusal names the missing field: {refusal}"
        );
    }

    /// An ABSENT hook field is a measurement the recorded `pool_id` can
    /// confirm: the key it would mint hashes to exactly the id the chain minted.
    /// These captures record no `hooks` and their ids re-derive from a hookless
    /// key, so registration accepts them with `Address::ZERO`.
    #[test]
    fn a_missing_hook_is_accepted_only_when_the_pool_id_rederives() {
        let mut seen = 0;
        for path in [CAPTURE_110302, CAPTURE_182449] {
            let fixture = PathFixture::load(path).expect("fixture parses");
            for (name, v4) in fixture.pools.iter().filter(|(k, _)| k.starts_with("v4")) {
                assert!(
                    v4.hooks.is_none(),
                    "{path}/{name}: this capture records no hooks"
                );
                let mut core = BotState::new();
                let registered = register_v4(&mut core, v4).expect("a re-derivable key registers");
                let identity = core
                    .pool_slice::<degenbot_pools::V4PoolIdentity>(registered)
                    .expect("identity");
                assert_eq!(identity.pool_key.hooks, Address::ZERO);
                assert_eq!(
                    degenbot_pools::v4_pool_id(&identity.pool_key),
                    identity.pool_id,
                    "{path}/{name}: the hookless key must round-trip the captured pool_id"
                );
                seen += 1;
            }
        }
        assert!(
            seen >= 3,
            "the three hookless committed pools were exercised"
        );
    }

    /// The ZERO default is accepted ONLY on that proof: a fixture whose
    /// recorded `pool_id` was minted from a key that carries a hook is refused
    /// by name, rather than silently registering a different pool.
    #[test]
    fn a_hook_that_forges_the_key_is_refused() {
        let fixture = PathFixture::load(CAPTURE_110302).expect("fixture parses");
        let mut p = fixture.pools["v4"].clone();
        assert!(p.hooks.is_none(), "this capture records no hooks");
        p.pool_id = Some(format!("0x{}", "dead".repeat(16)));
        let mut core = BotState::new();
        let refusal = register_v4(&mut core, &p)
            .expect_err("a key that does not re-derive the recorded pool_id must refuse");
        assert!(
            refusal.contains("re-derive"),
            "the refusal names the cause: {refusal}"
        );
    }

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
            // A recorded zero protocol fee: the fixture states the pool's own
            // value rather than leaving the field unrecorded.
            protocol_fee: Some(0),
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

#[cfg(test)]
#[expect(clippy::expect_used)]
mod v2_update_block_tests {
    //! A V2 capture's measurement block is a MEASUREMENT: zero is a real block,
    //! so an absent stamp must refuse rather than register as "measured at
    //! genesis".
    use super::*;
    use crate::investigation::fixture::{Amount, PathFixture};
    use degenbot_substrate::BotState;

    const CAPTURE_110302: &str = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../../tests/fixtures/path110302_v3v4v2_block25711761.json"
    );

    /// A V2 fixture whose captured state carries no measurement block is
    /// REFUSED by name: registering it at block 0 would replay the pool as if
    /// its reserves had been measured at genesis.
    #[test]
    fn a_v2_fixture_without_an_update_block_is_refused() {
        let p = PoolData {
            address: Some(Address::new([0x11u8; 20])),
            token0: Some(Address::new([0xa0u8; 20])),
            token1: Some(Address::new([0xa1u8; 20])),
            reserve0: Some(Amount(U256::from(1_000u64))),
            reserve1: Some(Amount(U256::from(2_000u64))),
            liquidity_update_block: None,
            ..Default::default()
        };
        let mut core = BotState::new();
        let refusal = register_v2(&mut core, &p)
            .expect_err("an absent update_block must refuse, never register block 0");
        assert!(
            refusal.contains("liquidity_update_block"),
            "the refusal names the missing measurement: {refusal}"
        );
    }

    /// A capture that recorded only one half of the fee pair is refused by name,
    /// never silently registered at the Sushi 997/1000 default.
    #[test]
    fn a_v2_fixture_with_a_partial_fee_pair_is_refused() {
        let base = PoolData {
            address: Some(Address::new([0x11u8; 20])),
            token0: Some(Address::new([0xa0u8; 20])),
            token1: Some(Address::new([0xa1u8; 20])),
            reserve0: Some(Amount(U256::from(1_000u64))),
            reserve1: Some(Amount(U256::from(2_000u64))),
            liquidity_update_block: Some(123),
            ..Default::default()
        };
        for p in [
            PoolData {
                fee_gamma: Some(997),
                ..base.clone()
            },
            PoolData {
                fee_denom: Some(1000),
                ..base
            },
        ] {
            let mut core = BotState::new();
            let refusal = register_v2(&mut core, &p)
                .expect_err("a partial fee pair must refuse, never default");
            assert!(
                refusal.contains("fee"),
                "the refusal names the incomplete fee pair: {refusal}"
            );
        }
    }

    /// A loaded path capture carries the block its states were read at
    /// (`target_block`, the file name's block): a pool entry without its own
    /// stamp inherits it, so the replay registers a measured block instead of an
    /// absent field that registration would mint as zero.
    #[test]
    fn loaded_path_fixtures_stamp_pools_with_the_capture_block() {
        let fixture = PathFixture::load(CAPTURE_110302).expect("fixture parses");
        let target = fixture.target_block.expect("the capture records its block");
        assert!(target > 0, "the capture block is a real height");
        let v2 = &fixture.pools["v2_2"];
        assert_eq!(
            v2.liquidity_update_block,
            Some(target),
            "the V2 entry's stamp is the capture's own block"
        );
        for (name, pool) in &fixture.pools {
            assert!(
                pool.liquidity_update_block.is_some_and(|block| block > 0),
                "{name}: every pool carries a measurement block, never absent or zero"
            );
        }
    }
}
