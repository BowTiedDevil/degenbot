//! **Real v4-core `PoolManager` oracle driver** — deploy the canonical
//! PoolManager (via the committed `V4SwapOracleHarness` unlocker artifact), seed
//! a reconstructed pool's storage slot-for-slot, and drive a swap — as a reuseable
//! building block for the path-investigation fixtures (the deep, contract-agnostic
//! evm2 spine is [`crate::oracle`]; this module layers the V4
//! pool-specific deploy/seed/swap/call-encoding on top of it).
//!
//! **Layering.** Investigation tooling (like the wider [`crate::investigation`])
//! — run-once diagnostic scaffolding, not library surface — so it relaxes the
//! pedantic `doc_markdown`/`cast_possible_wrap` nits the production cores keep.
//! It still emits no `pyo3` and holds no engine state — it is a thin,
//! contract-level evm2 driver over the reusable [`crate::oracle`] spine. The
//! module-level `#![expect]` below carries its own lint relaxations, so the
//! declaration needs no wrapper in `investigation`.
//!
//! The deploy+seed+drive sequence here is shared by the committed
//! tier-3-path5000 regression test
//! (`rust/crates/facade/degenbot/tests/tier3_path5000_v4_clamp.rs`). The
//! reference-bytecode V4 test
//! (`tests/tier3_v4_pool_swap_vs_reference_bytecode.rs`) keeps its own
//! creation-bytecode, seeding and swap-encoding helpers.

#![expect(
    clippy::cast_possible_wrap,
    clippy::doc_markdown,
    clippy::must_use_candidate,
    clippy::expect_used,
    clippy::panic
)]

use std::path::PathBuf;

use hashbrown::{HashMap, HashSet};

use crate::oracle::{self, HarnessFailed, SetupError, TxSpec, Verdict};
use alloy::primitives::{aliases::I256, Address, Bytes, U160, U256};
use degenbot_pools::{
    encode_v4_liquidity_slot, encode_v4_slot0, encode_v4_tick_info_slot, v4_liquidity_slot,
    v4_pool_id, v4_pool_state_base_slot, v4_slot0_slot, v4_tick_bitmap_word_slot,
    v4_tick_mapping_slot, V4Slot0Parts,
};
use degenbot_pools::{V4PoolKey, V4PoolState};

/// Resolve the tier3-oracle artifacts root from the repo (the crate's
/// `CARGO_MANIFEST_DIR` is `<repo>/rust/crates/engine/degenbot-simulation`).
fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../../../")
        .canonicalize()
        .expect("canonicalize repo root")
}

/// Load a foundry-shaped harness artifact's creation bytecode (committed, so no
/// toolchain is needed at runtime).
#[expect(clippy::missing_panics_doc)]
pub fn load_creation_bytecode(file: &str, contract: &str) -> Bytes {
    let artifact_path = repo_root()
        .join("tier3-oracle")
        .join("artifacts")
        .join(file)
        .join(format!("{contract}.json"));
    let raw = std::fs::read_to_string(&artifact_path)
        .unwrap_or_else(|_| panic!("missing artifact {}", artifact_path.display()));
    let artifact = serde_json::from_str::<serde_json::Value>(&raw).expect("valid artifact json");
    let code = artifact["bytecode"]["object"]
        .as_str()
        .expect("creation bytecode object");
    Bytes::from(alloy::hex::decode(code).expect("hex object"))
}

/// ABI-encode the V4SwapOracleHarness constructor args `(uint24 fee, int24
/// tickSpacing)`.
pub fn harness_constructor_args(fee: u32, tick_spacing: i32) -> Vec<u8> {
    let mut args = vec![0u8; 64];
    args[28..32].copy_from_slice(&fee.to_be_bytes());
    args[60..64].copy_from_slice(&tick_spacing.to_be_bytes());
    args
}

/// Bitmap word value for one word from `tick_data` — the V4 bitmask packing is
/// identical to V3, so delegate to the shared V3 helper.
fn compute_v4_word_from_raw(
    tick_data: &HashMap<i32, degenbot_pools::TickInfo>,
    tick_spacing: i32,
    word_pos: i16,
) -> U256 {
    degenbot_pools::compute_v3_tick_bitmap_word_from_raw(tick_data, tick_spacing, word_pos)
}

/// Seed the V4 `Pool.State` storage for the single pool at the manager, from a
/// reconstructed `V4PoolState`. The pool key's currencies are the harness's
/// deployed mock token addresses (read back via getters) so the derived poolId
/// matches the one the harness's `swap` will actually touch.
///
/// # Errors
///
/// A [`HarnessFailed`] naming the seed step when a seeded tick's compressed
/// word position does not fit the pool's `int16` word index: no bitmap word
/// holds that tick, so the seed refuses instead of choosing a word for it. The
/// refusal happens before any slot is written.
pub fn seed_v4_pool_storage(
    evm: &mut oracle::FixtureEvm,
    manager: Address,
    pool_key: &V4PoolKey,
    state: &V4PoolState,
    fee: u32,
) -> Result<(), HarnessFailed> {
    let pool_id = v4_pool_id(pool_key);
    let base = v4_pool_state_base_slot(pool_id);

    let mut slots = Vec::new();
    slots.push((
        v4_slot0_slot(base),
        encode_v4_slot0(V4Slot0Parts {
            sqrt_price_x96: state.sqrt_price_x96,
            tick: state.tick,
            protocol_fee: state.protocol_fee,
            lp_fee: fee,
        }),
    ));
    slots.push((
        v4_liquidity_slot(base),
        encode_v4_liquidity_slot(state.liquidity),
    ));
    for (tick, info) in &state.tick_data {
        slots.push((
            v4_tick_mapping_slot(*tick, base),
            encode_v4_tick_info_slot(info),
        ));
    }
    let mut word_positions: HashSet<i16> = HashSet::new();
    for &tick in state.tick_data.keys() {
        let compressed = tick.div_euclid(pool_key.tick_spacing);
        // A tick outside the pool's own range has no bitmap word. Word 0 is a
        // real word, so seeding it would anchor bits the pool never set — and a
        // position the pool's `int16` index cannot express is a state this
        // fixture cannot write at all, so the seed refuses.
        let word_pos = i16::try_from(compressed >> 8).map_err(|_| {
            HarnessFailed::seeding(SetupError::UnrepresentableBitmapWord {
                tick,
                word_position: i64::from(compressed >> 8),
            })
        })?;
        word_positions.insert(word_pos);
    }
    for word_pos in word_positions {
        slots.push((
            v4_tick_bitmap_word_slot(word_pos, base),
            compute_v4_word_from_raw(&state.tick_data, pool_key.tick_spacing, word_pos),
        ));
    }
    oracle::seed_slots(evm, manager, &slots);
    Ok(())
}

/// ABI-encode the V4 harness `swap(bool,int256,uint160)` call.
pub fn encode_v4_swap_call(
    zero_for_one: bool,
    amount_specified: I256,
    sqrt_price_limit: U160,
) -> Vec<u8> {
    let mut data = oracle::selector("swap(bool,int256,uint160)").to_vec();
    let mut buf = vec![0u8; 32];
    buf[31] = u8::from(zero_for_one);
    data.extend_from_slice(&buf);
    data.extend_from_slice(&amount_specified.into_raw().to_be_bytes::<32>());
    // uint160: pad the low 20 bytes.
    let mut lim = [0u8; 32];
    lim[12..32].copy_from_slice(&sqrt_price_limit.to_be_bytes::<20>());
    data.extend_from_slice(&lim);
    data
}

/// A V4 `PoolManager` `BalanceDelta` in the caller's terms.
///
/// The `PoolManager` answers two signed currency legs (amount0 high 128 bits,
/// amount1 low 128 bits), and the sign is from the caller's perspective: a
/// negative leg is paid into the pool, a positive leg is received. Carrying the
/// raw signs as a named type keeps readers from having to remember that
/// convention: [`Self::paid`] and [`Self::received`] answer the non-negative
/// magnitudes directly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BalanceDelta {
    amount0: I256,
    amount1: I256,
}

impl BalanceDelta {
    /// The two signed currency legs as the `PoolManager` reported them.
    #[must_use]
    pub const fn new(amount0: I256, amount1: I256) -> Self {
        Self { amount0, amount1 }
    }

    /// The signed amount0 leg (negative = paid, positive = received).
    #[must_use]
    pub const fn amount0(self) -> I256 {
        self.amount0
    }

    /// The signed amount1 leg (negative = paid, positive = received).
    #[must_use]
    pub const fn amount1(self) -> I256 {
        self.amount1
    }

    /// The total magnitude the caller paid into the pool (every negative leg).
    #[must_use]
    pub fn paid(self) -> U256 {
        [self.amount0, self.amount1]
            .into_iter()
            .filter(I256::is_negative)
            .fold(U256::ZERO, |total, leg| total + leg.unsigned_abs())
    }

    /// The total magnitude the caller received from the pool (every positive leg).
    #[must_use]
    pub fn received(self) -> U256 {
        [self.amount0, self.amount1]
            .into_iter()
            .filter(|leg| *leg > I256::ZERO)
            .fold(U256::ZERO, |total, leg| total + leg.unsigned_abs())
    }
}

/// Decode the packed `BalanceDelta` (amount0 in the high 128 bits, amount1 in
/// the low 128 bits) into the typed caller-perspective delta, each leg a
/// 128-bit two's-complement word sign-extended into the 256-bit value.
///
/// # Panics
///
/// Panics when `out` is shorter than the 32-byte packed answer.
#[must_use]
pub fn decode_balance_delta(out: &[u8]) -> BalanceDelta {
    let mut w32 = [0u8; 32];
    w32.copy_from_slice(&out[0..32]);
    let packed = U256::from_be_bytes(w32);
    let low_mask = U256::from_limbs([u64::MAX, u64::MAX, 0, 0]);
    let hi_u128: u128 = ((packed >> 128u32) & low_mask).to::<u128>();
    let lo_u128: u128 = (packed & low_mask).to::<u128>();
    // Rebuild a 256-bit two's-complement word from a 128-bit int
    // (sign-extend the 16-byte representation).
    let i128_to_u256 = |v: i128| -> U256 {
        let be = v.to_be_bytes(); // [u8; 16]
        let mut arr = [0u8; 32];
        arr[0..16].fill(if v < 0 { 0xFF } else { 0x00 });
        arr[16..32].copy_from_slice(&be);
        U256::from_be_bytes(arr)
    };
    BalanceDelta::new(
        I256::from_raw(i128_to_u256(hi_u128 as i128)),
        I256::from_raw(i128_to_u256(lo_u128 as i128)),
    )
}

/// Result of driving a swap through the real seeded PoolManager.
pub struct V4RealSwap {
    pub verdict: Verdict,
    /// The typed `BalanceDelta` the `PoolManager` answered, absent unless
    /// the swap was accepted: a reverted or halted swap moved nothing, and a
    /// zero delta reports it as a swap that settled at zero.
    ///
    /// A broken fixture has no entry here at all — the deploy and seed steps
    /// report a [`HarnessFailed`] instead of a swap result.
    pub delta: Option<BalanceDelta>,
    pub gas_used: u64,
}

/// Gas the harness creation is driven with — a fixture-scale budget, not a
/// production one.
const HARNESS_DEPLOY_GAS: u64 = 16_000_000;

/// Gas a required getter call is driven with.
const GETTER_GAS: u64 = 2_000_000;

/// Deploy the `V4SwapOracleHarness` creation code (its constructor installs the
/// canonical `PoolManager`) and return the harness address.
///
/// The deploy is the fixture's setup boundary: a creation the EVM refuses leaves
/// no harness to drive, so it reports a [`HarnessFailed`] and never a verdict
/// about a swap that never ran.
///
/// # Errors
///
/// The deploy's own [`HarnessFailed`]: a rejected envelope, a reverted or
/// halted constructor, or a creation with no address.
pub fn deploy_harness(
    evm: &mut oracle::FixtureEvm,
    init_code: Bytes,
) -> Result<Address, HarnessFailed> {
    oracle::deploy(evm, init_code, HARNESS_DEPLOY_GAS)
}

/// The addresses a deployed `V4SwapOracleHarness` reports: its two currencies and
/// the `PoolManager` it constructed.
#[derive(Debug)]
struct HarnessAddresses {
    currency0: Address,
    currency1: Address,
    manager: Address,
}

/// Read the addresses the deployed harness reports.
///
/// Every read here is REQUIRED — a harness whose getters cannot answer leaves no
/// pool to seed, so no swap could run against it — and each takes the deploy's
/// own error path, [`HarnessFailed`], rather than stopping the process.
///
/// # Errors
///
/// The getter's own [`HarnessFailed`]: a reverted or halted call, a refused
/// envelope, or an answer too short to name an address.
fn harness_addresses(
    evm: &mut oracle::FixtureEvm,
    harness: Address,
) -> Result<HarnessAddresses, HarnessFailed> {
    let getter = |evm: &mut oracle::FixtureEvm, signature: &str| {
        oracle::read_address(
            evm,
            harness,
            Bytes::from(oracle::selector(signature).to_vec()),
            GETTER_GAS,
        )
    };
    Ok(HarnessAddresses {
        currency0: getter(evm, "currency0()")?,
        currency1: getter(evm, "currency1()")?,
        manager: getter(evm, "manager()")?,
    })
}

/// Deploy the real v4-core `PoolManager` via the `V4SwapOracleHarness`, seed
/// `state` slot-for-slot, and drive an exact-in swap at `amount_specified`
/// (NEGATIVE for V4 exact-in) with the given price limit and gas budget.
///
/// # Errors
///
/// A [`HarnessFailed`] when the fixture cannot be set up — the harness deploy,
/// the `PoolManager` it constructs, or a state whose tick names a bitmap word
/// the pool cannot hold. A swap the EVM refuses is a [`Verdict`], not an error.
pub fn drive_real_v4_swap(
    state: &V4PoolState,
    fee: u32,
    tick_spacing: i32,
    zero_for_one: bool,
    amount_specified: I256,
    sqrt_price_limit: U160,
    gas: u64,
) -> Result<V4RealSwap, HarnessFailed> {
    let mut evm = oracle::new_fixture_evm();
    oracle::set_disable_nonce_check(&mut evm, true);
    oracle::set_code_size_limits(&mut evm, None);
    oracle::set_block_gas_limit(&mut evm, std::cmp::max(gas, 30_000_000));
    oracle::set_tx_gas_limit_cap(&mut evm, u64::MAX);

    // Deploy V4SwapOracleHarness (constructs the canonical PoolManager).
    let mut init_code =
        load_creation_bytecode("V4SwapOracleHarness.sol", "V4SwapOracleHarness").to_vec();
    init_code.extend_from_slice(&harness_constructor_args(fee, tick_spacing));
    let harness = deploy_harness(&mut evm, Bytes::from(init_code))?;
    let HarnessAddresses {
        currency0: cur0,
        currency1: cur1,
        manager,
    } = harness_addresses(&mut evm, harness)?;

    let pool_key = V4PoolKey {
        currency0: cur0,
        currency1: cur1,
        fee,
        tick_spacing,
        hooks: Address::ZERO,
    };
    seed_v4_pool_storage(&mut evm, manager, &pool_key, state, fee)?;

    // Drive the swap at the given gas budget.
    let data = Bytes::from(encode_v4_swap_call(
        zero_for_one,
        amount_specified,
        sqrt_price_limit,
    ));
    let (verdict, gas_used) = oracle::transact_with_gas(
        &mut evm,
        TxSpec::Call {
            to: harness,
            data,
            gas,
        },
    )?;

    // Every verdict named: a refused swap has no delta to decode, and an added
    // or renamed variant breaks this match rather than falling into a wildcard
    // that reports the new outcome as an absent delta.
    let delta = match &verdict {
        Verdict::Accepted {
            output: oracle::Output::Call(b),
            ..
        } => Some(decode_balance_delta(b.as_ref())),
        Verdict::Accepted { .. } | Verdict::Reverted(_) | Verdict::Halted(_) => None,
    };
    Ok(V4RealSwap {
        verdict,
        delta,
        gas_used,
    })
}

#[cfg(test)]
mod tests {
    use super::{decode_balance_delta, deploy_harness, harness_addresses, seed_v4_pool_storage};
    use crate::oracle;
    use alloy::primitives::{
        aliases::{I256, U128},
        Address, Bytes, U256,
    };
    use degenbot_pools::{
        v4_pool_id, v4_pool_state_base_slot, v4_slot0_slot, RegisterV4PoolParams, TickInfo,
        V4PoolKey, V4PoolState,
    };

    /// Pack a `(amount0, amount1)` pair the way a `PoolManager` returns it: each
    /// amount a 128-bit two's-complement word, amount0 in the high half.
    fn packed(amount0: i128, amount1: i128) -> [u8; 32] {
        let mut word = [0u8; 32];
        word[0..16].copy_from_slice(&amount0.to_be_bytes());
        word[16..32].copy_from_slice(&amount1.to_be_bytes());
        word
    }

    /// The typed delta separates the paid and received sides from the signed
    /// legs, so a caller never has to remember which sign names which side.
    #[test]
    fn balance_delta_accessors_name_the_paid_and_received_legs() {
        let delta = decode_balance_delta(&packed(1_000, -950));
        assert_eq!(
            delta.amount0(),
            I256::try_from(1_000i64).expect("positive leg fits i256")
        );
        assert_eq!(
            delta.amount1(),
            I256::try_from(-950i64).expect("negative leg fits i256")
        );
        assert_eq!(delta.received(), U256::from(1_000u64));
        assert_eq!(delta.paid(), U256::from(950u64));

        // The mirror swap pays currency0 and receives currency1: the accessors
        // keep that polarity instead of reporting the same magnitude-only pair.
        let mirror = decode_balance_delta(&packed(-950, 1_000));
        assert!(mirror.amount0().is_negative());
        assert!(!mirror.amount1().is_negative());
        assert_eq!(mirror.paid(), U256::from(950u64));
        assert_eq!(mirror.received(), U256::from(1_000u64));
        assert_eq!(mirror.paid(), delta.paid());
        assert_eq!(mirror.received(), delta.received());

        // The 128-bit amount sign-extends into the 256-bit word.
        let minus_one = decode_balance_delta(&packed(-1, 0));
        assert!(minus_one.amount0().is_negative());
        assert_eq!(minus_one.paid(), U256::from(1u64));
        assert_eq!(minus_one.received(), U256::ZERO);
        assert_eq!(minus_one.amount1(), I256::ZERO);
    }

    /// A harness deploy the EVM refuses is a setup failure, not a verdict: the
    /// caller receives [`HarnessFailed`] naming the refusal, and there is no
    /// [`Verdict`](crate::oracle::Verdict) to read as a halted swap.
    #[test]
    fn a_broken_harness_deploy_is_a_setup_failure_not_a_verdict() {
        // `PUSH1 0 PUSH1 0 REVERT`: a constructor that refuses to construct.
        const REVERTING: &[u8] = &[0x60, 0x00, 0x60, 0x00, 0xfd];
        // `INVALID`: a constructor that halts on the designated invalid opcode.
        const HALTING: &[u8] = &[0xfe];

        let mut evm = oracle::new_fixture_evm();
        oracle::set_disable_nonce_check(&mut evm, true);

        let reverted = deploy_harness(&mut evm, Bytes::from_static(REVERTING))
            .expect_err("a reverting constructor installs no harness");
        assert_eq!(
            reverted.step,
            oracle::SetupStep::Deploy,
            "the refusal names the deploy step: {reverted:?}"
        );
        assert!(
            matches!(reverted.cause, oracle::SetupError::Reverted(_)),
            "the refusal carries the constructor's revert: {reverted:?}"
        );

        let halted = deploy_harness(&mut evm, Bytes::from_static(HALTING))
            .expect_err("an invalid opcode installs no harness");
        assert_eq!(halted.step, oracle::SetupStep::Deploy);
        assert!(
            matches!(halted.cause, oracle::SetupError::Halted(_)),
            "the refusal carries the engine's stop code: {halted:?}"
        );
    }

    /// A required getter the fixture cannot answer is a setup failure, never a
    /// panic: the seam `drive_real_v4_swap` reads its currencies and manager
    /// through reports [`HarnessFailed`] naming the call.
    #[test]
    fn a_failing_required_getter_is_a_setup_failure_not_a_panic() {
        // A contract whose every call reverts: it deploys, and no getter
        // answers. `PUSH1 len; PUSH1 offset; PUSH1 0; CODECOPY; PUSH1 len;
        // PUSH1 0; RETURN` followed by the runtime a constructor returns.
        const REVERTING_HARNESS: &[u8] = &[
            0x60, 0x05, 0x60, 0x0c, 0x60, 0x00, 0x39, 0x60, 0x05, 0x60, 0x00, 0xf3, // init
            0x60, 0x00, 0x60, 0x00, 0xfd, // runtime: PUSH1 0 PUSH1 0 REVERT
        ];

        let mut evm = oracle::new_fixture_evm();
        oracle::set_disable_nonce_check(&mut evm, true);
        let harness = deploy_harness(&mut evm, Bytes::from_static(REVERTING_HARNESS))
            .expect("a contract that only reverts still deploys");

        let reverted = harness_addresses(&mut evm, harness)
            .expect_err("a getter that reverts leaves no address to read");
        assert_eq!(
            reverted.step,
            oracle::SetupStep::Call {
                selector: oracle::selector("currency0()"),
            },
            "the refusal names the call that had to succeed: {reverted:?}"
        );
        assert!(
            matches!(reverted.cause, oracle::SetupError::Reverted(_)),
            "the refusal carries the getter's revert: {reverted:?}"
        );

        // The short-answer path: an account with no code behind it answers
        // nothing, which names the unusable word rather than inventing an
        // address.
        let empty = harness_addresses(&mut evm, Address::repeat_byte(0x99))
            .expect_err("a getter with no contract behind it answers nothing");
        assert_eq!(
            empty.step,
            oracle::SetupStep::Call {
                selector: oracle::selector("currency0()"),
            }
        );
        assert!(
            matches!(empty.cause, oracle::SetupError::ShortAnswer { len: 0 }),
            "an empty answer names its short word: {empty:?}"
        );
    }

    /// The seed's bitmap-word step REFUSES a tick whose compressed word position
    /// does not fit the pool's `int16` word index: a state the fixture cannot
    /// express is a setup refusal, not a panic and not a substitute word (the
    /// fabricated-word-zero arm this replaced).
    #[test]
    fn an_out_of_range_v4_bitmap_word_is_refused_not_panicked() {
        // Spacing 10, so word = (tick.div_euclid(10)) >> 8: this tick names a
        // word position far outside `i16`'s range.
        const OUT_OF_DOMAIN_TICK: i32 = i32::MAX;

        let pool_key = V4PoolKey {
            currency0: Address::repeat_byte(0x11),
            currency1: Address::repeat_byte(0x22),
            fee: 3_000,
            tick_spacing: 10,
            hooks: Address::ZERO,
        };
        let manager = Address::repeat_byte(0x33);
        let (_identity, mut state) = V4PoolState::from_params(
            RegisterV4PoolParams {
                pool_manager: manager,
                pool_key: pool_key.clone(),
                pool_id: [0u8; 32],
                state_view: alloy::primitives::Address::ZERO,
                protocol_fee: 0,
                sqrt_price_x96: alloy::primitives::U256::from(1u128) << 96,
                liquidity: 0,
                tick: 0,
                tick_data: hashbrown::HashMap::new(),
                update_block: 0,
                tick_data_block: None,
                coverage: degenbot_pools::PoolTickCoverage::Sparse,
                fetcher: None,
                known_bitmap_words: Vec::new(),
            },
            8,
        );
        state.tick_data.insert(
            OUT_OF_DOMAIN_TICK,
            TickInfo {
                liquidity_gross: U128::from(1_000u64),
                liquidity_net: 1_000,
                block: 0,
            },
        );

        let compressed = OUT_OF_DOMAIN_TICK.div_euclid(pool_key.tick_spacing);
        let mut evm = oracle::new_fixture_evm();
        let refused = seed_v4_pool_storage(&mut evm, manager, &pool_key, &state, 3_000)
            .expect_err("an out-of-i16 word position is a state the seed cannot express");
        assert_eq!(
            refused.step,
            oracle::SetupStep::Seed,
            "the refusal names the seed step: {refused:?}"
        );
        assert_eq!(
            refused.cause,
            oracle::SetupError::UnrepresentableBitmapWord {
                tick: OUT_OF_DOMAIN_TICK,
                word_position: i64::from(compressed >> 8),
            },
            "the refusal names the offending tick and the word it wanted: {refused:?}"
        );

        // A refused seed writes nothing: the pool's slot0 stays unset rather
        // than the fixture annotating a word the pool never had.
        let slot0 = v4_slot0_slot(v4_pool_state_base_slot(v4_pool_id(&pool_key)));
        assert_eq!(
            oracle::storage_word(&evm, manager, slot0),
            U256::ZERO,
            "a refused seed writes no slot"
        );

        // Not vacuous: the same seam seeds a well-formed state of the same pool.
        let (_identity, in_domain) = V4PoolState::from_params(
            RegisterV4PoolParams {
                pool_manager: manager,
                pool_key: pool_key.clone(),
                pool_id: [0u8; 32],
                state_view: alloy::primitives::Address::ZERO,
                protocol_fee: 0,
                sqrt_price_x96: alloy::primitives::U256::from(1u128) << 96,
                liquidity: 0,
                tick: 0,
                tick_data: hashbrown::HashMap::new(),
                update_block: 0,
                tick_data_block: None,
                coverage: degenbot_pools::PoolTickCoverage::Sparse,
                fetcher: None,
                known_bitmap_words: Vec::new(),
            },
            8,
        );
        let mut healthy = oracle::new_fixture_evm();
        seed_v4_pool_storage(&mut healthy, manager, &pool_key, &in_domain, 3_000)
            .expect("an in-domain state seeds");
        assert_ne!(
            oracle::storage_word(&healthy, manager, slot0),
            U256::ZERO,
            "the accepted seed writes the pool's slot0"
        );
    }
}
