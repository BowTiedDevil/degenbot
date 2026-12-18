//! Regression tests for the Curve dy calculator layer.
//!
//! The expected constants below are fixed behavior pins recorded from the
//! retired Python calculator reference that the Rust ports replaced. The
//! shared invariant primitives (`stableswap_get_y`, `newton_y`,
//! `reduction_coefficient`) are cross-checked against the regenerable frozen
//! oracle (`tests/oracle_crosscheck_curve.rs`); the calculator's wrapper logic
//! (axes, dynamic fee, crypto fee, metapool conversion) has no in-tree
//! generator, so these constants are not regenerable oracle output.

use alloy::primitives::{address, Address, U256};

use super::*;
use crate::curve::stableswap::{DVariant, YVariant};

fn one() -> U256 {
    U256::from(crate::curve::X_PRECISION)
}

fn fee_den() -> U256 {
    U256::from(crate::curve::FEE_DENOMINATOR)
}
const AMP: U256 = U256::from_limbs([10_000, 0, 0, 0]); // a_coefficient=100 * a_precision=100
const A_PREC: U256 = U256::from_limbs([100, 0, 0, 0]);
const TOK: Address = address!("0x1111111111111111111111111111111111111111");

/// `v * 10**21` — the reserve magnitude used by the recorded fixtures.
fn e21(v: u64) -> U256 {
    U256::from(v) * U256::from(10u64).pow(U256::from(21u64))
}

/// Build a default 2-coin inputs snapshot; tests overwrite the slices they
/// exercise. `n_coins` defaults to 2.
fn inputs() -> DyCalculationInputs {
    DyCalculationInputs {
        precision: one(),
        fee_denominator: fee_den(),
        fee: U256::from(500_000u64),
        n_coins: 2,
        balances: vec![e21(3), e21(6)],
        rate_multipliers: vec![one(), one()],
        precision_multipliers: vec![U256::from(1u8), U256::from(1u8)],
        offpeg_fee_multiplier: U256::from(400_000_000_000u64),
        fee_gamma: U256::from(500_000_000_000_000u64),
        mid_fee: U256::from(30_000_000u64),
        out_fee: U256::from(450_000_000u64),
        address: TOK,
        resolved_rates: vec![one(), one()],
        xp: vec![U256::from(3u64) * one(), U256::from(6u64) * one()],
        block_number: 18_000_000,
        block_timestamp: 1_700_000_000,
        amp: AMP,
        d_variant: DVariant::Standard,
        y_variant: YVariant::Standard,
        a_precision: A_PREC,
        swap_style: SwapStyle::Standard,
        metapool: false,
        metapool_rate_style: MetapoolRateStyle::Standard,
        metapool_underlying_style: MetapoolUnderlyingStyle::Standard,
        d: None,
        gamma: None,
        price_scale: None,
        live_balances: None,
        admin_balances: None,
        effective_balances: None,
        virtual_price: None,
        scaled_redemption_price: None,
    }
}

#[test]
fn standard_axes_refuses_styles_with_their_own_calculators() {
    for style in [
        SwapStyle::Standard,
        SwapStyle::RateAdjusted,
        SwapStyle::RawBalance,
        SwapStyle::LiveAdmin,
        SwapStyle::LiveAdminOracle,
        SwapStyle::NoOneFeeRate,
        SwapStyle::CyToken,
        SwapStyle::RateAdjustedNoOne,
    ] {
        assert!(standard_axes(style).is_ok(), "{style:?} has standard axes");
    }
    for style in [
        SwapStyle::Crypto,
        SwapStyle::LiveAdminDynamic,
        SwapStyle::LiveAdminDynamicPrecision,
    ] {
        assert!(
            matches!(
                standard_axes(style),
                Err(CurveSwapError::UnsupportedStyle(rejected)) if rejected == style
            ),
            "{style:?} has its own calculator and must not price with standard axes"
        );
    }
}

// ──────────────────────────────────────────────────────────────────────────
// StandardDyCalculator axes
// ──────────────────────────────────────────────────────────────────────────

/// Discriminating fixture: 50% fee + `resolved_rates[1] = 1.5e18` so the
/// balance-source and rate-source axes yield distinct results. `xp` is the
/// rate-adjusted balances `[3e21, 9e21]`.
fn swap_fixture() -> DyCalculationInputs {
    let mut i = inputs();
    i.fee = U256::from(5_000_000_000u64); // 50 %
    i.resolved_rates = vec![
        one(),
        U256::from(15u64) * U256::from(10u64).pow(U256::from(17u64)),
    ];
    i.xp = vec![e21(3), e21(9)];
    i
}

#[test]
fn standard_style_matches_oracle() {
    let mut i = swap_fixture();
    i.swap_style = SwapStyle::Standard; // STANDARD
    assert_eq!(
        calculate_dy(0, 1, one(), &i).unwrap(),
        U256::from(339_176_146_955_799_262u64)
    );
}

#[test]
fn rate_adjusted_equals_standard_fee_ordering() {
    // Fee-then-rate and rate-then-fee are mathematically equivalent; they
    // differ only by integer-floor rounding residue, and here they coincide.
    let mut i = swap_fixture();
    i.swap_style = SwapStyle::RateAdjusted; // RATE_ADJUSTED (RATE_THEN_FEE)
    assert_eq!(
        calculate_dy(0, 1, one(), &i).unwrap(),
        U256::from(339_176_146_955_799_262u64)
    );
}

#[test]
fn raw_balance_style_differs_from_rate_adjusted() {
    // RAW_BALANCE uses the raw reserves with identity rates + fee-only.
    let mut i = swap_fixture();
    i.swap_style = SwapStyle::RawBalance; // RAW_BALANCE
    assert_eq!(
        calculate_dy(0, 1, one(), &i).unwrap(),
        U256::from(504_173_682_256_068_734u64)
    );
}

#[test]
fn live_admin_uses_rate_multipliers_source() {
    let mut i = swap_fixture();
    i.swap_style = SwapStyle::LiveAdmin; // LIVE_ADMIN (rate_source = RATE_MULTIPLIERS)
    assert_eq!(
        calculate_dy(0, 1, one(), &i).unwrap(),
        U256::from(508_764_220_433_698_893u64)
    );
}

#[test]
fn no_one_fee_rate_skips_subtract_one() {
    // Plain fixture (rate = 1e18) so the -1 survives; NO_ONE adds it back.
    let mut i = inputs();
    i.swap_style = SwapStyle::Standard; // STANDARD
    let standard = calculate_dy(0, 1, one(), &i).unwrap();
    i.swap_style = SwapStyle::NoOneFeeRate; // NO_ONE_FEE_RATE
    assert_eq!(
        calculate_dy(0, 1, one(), &i).unwrap(),
        standard + U256::from(1u8)
    );
}

#[test]
fn cytoken_equals_standard() {
    let mut i = swap_fixture();
    i.swap_style = SwapStyle::CyToken; // CYTOKEN — identical arithmetic to STANDARD
    assert_eq!(
        calculate_dy(0, 1, one(), &i).unwrap(),
        U256::from(339_176_146_955_799_262u64)
    );
}

// ──────────────────────────────────────────────────────────────────────────
// LiveAdminDynamicDyCalculator
// ──────────────────────────────────────────────────────────────────────────

#[test]
fn live_dynamic_none_offpeg_fee() {
    let mut i = inputs();
    i.swap_style = SwapStyle::LiveAdminDynamic; // LIVE_ADMIN_DYNAMIC (precision_mode NONE)
    i.effective_balances = Some(vec![
        U256::from(2_999u64) * one(),
        U256::from(5_998u64) * one(),
    ]);
    assert_eq!(
        calculate_dy(0, 1, one(), &i).unwrap(),
        U256::from(1_008_290_824_882_167_556u64)
    );
}

#[test]
fn live_dynamic_precision_multipliers() {
    let mut i = inputs();
    i.swap_style = SwapStyle::LiveAdminDynamicPrecision; // LIVE_ADMIN_DYNAMIC_PRECISION
    i.balances = vec![U256::from(3_000_000u64), U256::from(6_000_000u64)];
    i.effective_balances = Some(vec![U256::from(3_000_000u64), U256::from(6_000_000u64)]);
    i.precision_multipliers = vec![
        U256::from(10u64).pow(U256::from(12u64)),
        U256::from(10u64).pow(U256::from(12u64)),
    ];
    assert_eq!(
        calculate_dy(0, 1, U256::from(1_000_000u64), &i).unwrap(),
        U256::from(1_004_955u64)
    );
}

// ──────────────────────────────────────────────────────────────────────────
// CryptoDyCalculator
// ──────────────────────────────────────────────────────────────────────────

/// Internally-consistent 3-coin tricrypto fixture (d computed on the
/// price-scale-adjusted xp `[1e24, 1e24, 1e24]`).
fn crypto_fixture() -> DyCalculationInputs {
    let mut i = inputs();
    i.n_coins = 3;
    i.swap_style = SwapStyle::Crypto; // CRYPTO
    i.fee = U256::ZERO;
    i.balances = vec![
        U256::from(10u64).pow(U256::from(12u64)),
        U256::from(10u64).pow(U256::from(20u64)),
        U256::from(10u64).pow(U256::from(30u64)),
    ];
    i.rate_multipliers = vec![one(), one(), one()];
    i.precision_multipliers = vec![U256::from(1u8), U256::from(1u8), U256::from(1u8)];
    i.resolved_rates = vec![one(), one(), one()];
    i.gamma = Some(U256::from(145_000_000_000_000u64));
    i.price_scale = Some(vec![
        U256::from(10u64).pow(U256::from(12u64)),
        U256::from(10u64).pow(U256::from(12u64)),
    ]);
    i.d = Some(U256::from(3u64) * U256::from(10u64).pow(U256::from(24u64)));
    i
}

#[test]
fn crypto_dy_into_second_coin() {
    let i = crypto_fixture();
    assert_eq!(
        calculate_dy(0, 1, U256::from(1_000_000u64), &i).unwrap(),
        U256::from(99_699_997_096_060u64)
    );
}

#[test]
fn crypto_dy_into_third_coin() {
    let i = crypto_fixture();
    assert_eq!(
        calculate_dy(0, 2, U256::from(1_000_000u64), &i).unwrap(),
        "996999970960597536436000".parse::<U256>().unwrap()
    );
}

#[test]
fn crypto_rejects_zero_dx() {
    let i = crypto_fixture();
    assert_eq!(
        calculate_dy(0, 1, U256::ZERO, &i).unwrap_err(),
        CurveSwapError::ZeroInput
    );
}

// ──────────────────────────────────────────────────────────────────────────
// MetapoolDyCalculator
// ──────────────────────────────────────────────────────────────────────────

fn metapool_fixture() -> DyCalculationInputs {
    let mut i = inputs();
    i.balances = vec![e21(1), e21(2)];
    i.precision_multipliers = vec![U256::from(10u64).pow(U256::from(12u64)), U256::from(1u8)];
    i.virtual_price = Some(U256::from(1_050_000_000_000_000_000u64));
    i.scaled_redemption_price = Some(U256::from(1_010_000_000_000_000_000u64));
    i
}

#[test]
fn metapool_standard_rate_style() {
    let mut i = metapool_fixture();
    i.metapool = true;
    i.metapool_rate_style = MetapoolRateStyle::Standard; // STANDARD
    assert_eq!(
        calculate_dy(0, 1, one(), &i).unwrap(),
        U256::from(961_074_000_134_304_340u64)
    );
}

#[test]
fn metapool_precision_vp_rate_style() {
    // PRECISION_VP uses (PRECISION, virtual_price); rate_multipliers[0] is 1e18
    // here so it coincides with STANDARD.
    let mut i = metapool_fixture();
    i.metapool = true;
    i.metapool_rate_style = MetapoolRateStyle::PrecisionVp; // PRECISION_VP
    assert_eq!(
        calculate_dy(0, 1, one(), &i).unwrap(),
        U256::from(961_074_000_134_304_340u64)
    );
}

#[test]
fn metapool_redemption_vp_rate_style() {
    let mut i = metapool_fixture();
    i.metapool = true;
    i.metapool_rate_style = MetapoolRateStyle::RedemptionVp; // REDEMPTION_VP
    assert_eq!(
        calculate_dy(0, 1, one(), &i).unwrap(),
        U256::from(970_515_793_492_844_491u64)
    );
}

// ──────────────────────────────────────────────────────────────────────────
// MetapoolUnderlyingDyCalculator — base-pool delegation branch
// ──────────────────────────────────────────────────────────────────────────

/// A canned base pool whose delegated ops return configured constants, so the
/// calculator's index-mapping + delegation (not the base pool's own math) is
/// exercised.
struct StubBasePool;

impl CurveBasePoolPort for StubBasePool {
    fn token_count(&self) -> Result<usize, CurveSwapError> {
        Ok(2)
    }
    fn fee(&self) -> Result<U256, CurveSwapError> {
        Ok(fee_den() / U256::from(20u8)) // 5 %
    }
    fn calc_token_amount(&self, _amounts: &[U256], _block: u64) -> Result<U256, CurveSwapError> {
        Ok(U256::from(1_234_567_890u64))
    }
    fn get_dy(&self, _i: usize, _j: usize, _dx: U256, _block: u64) -> Result<U256, CurveSwapError> {
        Ok(U256::from(987_654_321u64))
    }
    fn calc_withdraw_one_coin(
        &self,
        _token_amount: U256,
        _i: usize,
        _block: u64,
    ) -> Result<U256, CurveSwapError> {
        Ok(U256::from(123_456_789u64))
    }
}

#[test]
fn underlying_delegates_when_both_coins_are_base_pool_coins() {
    // i=1, j=2 (max_coin=1) → both are base coins (base_i=0, base_j=1); the
    // calculator returns the base pool's get_dy verbatim.
    let mut i = metapool_fixture();
    i.n_coins = 2;
    i.metapool_underlying_style = MetapoolUnderlyingStyle::Standard; // STANDARD
    assert_eq!(
        calculate_dy_underlying(1, 2, one(), &i, &StubBasePool).unwrap(),
        U256::from(987_654_321u64)
    );
}

// ──────────────────────────────────────────────────────────────────────────
// A-ramping resolution
// ──────────────────────────────────────────────────────────────────────────

#[test]
fn ramping_a_interpolates_between_endpoints() {
    // Ramp from 100 → 300 over t0=1000 → t1=2000; at t=1500 →
    // 100 + (300-100)*(1500-1000)//(2000-1000) = 100 + 100 = 200.
    let p = ARampingParams {
        a_coefficient: 100,
        initial_a_coefficient: Some(100),
        future_a_coefficient: Some(300),
        initial_a_coefficient_time: Some(1_000),
        future_a_coefficient_time: Some(2_000),
        create_timestamp: Some(0),
        a_precision: 100,
    };
    assert_eq!(resolve_ramping_a(p, 1_500).unwrap(), U256::from(200u64));
}

#[test]
fn ramping_a_finished_returns_future() {
    let p = ARampingParams {
        a_coefficient: 100,
        initial_a_coefficient: Some(100),
        future_a_coefficient: Some(300),
        initial_a_coefficient_time: Some(1_000),
        future_a_coefficient_time: Some(2_000),
        create_timestamp: Some(0),
        a_precision: 100,
    };
    // create_timestamp(0) < future_a_time(2000), but block timestamp past the
    // end → returns future_a.
    assert_eq!(resolve_ramping_a(p, 3_000).unwrap(), U256::from(300u64));
    // create_timestamp past future_a_time.
    let p2 = ARampingParams {
        create_timestamp: Some(2_500),
        ..p
    };
    assert_eq!(resolve_ramping_a(p2, 1_500).unwrap(), U256::from(300u64));
}

#[test]
fn ramping_a_fixed_without_endpoints() {
    let p = ARampingParams {
        a_coefficient: 200,
        initial_a_coefficient: None,
        future_a_coefficient: None,
        initial_a_coefficient_time: None,
        future_a_coefficient_time: None,
        create_timestamp: None,
        a_precision: 100,
    };
    assert_eq!(resolve_ramping_a(p, 1_500).unwrap(), U256::from(20_000u64));
}

#[test]
fn amp_resolves_variant0_divisor() {
    // The A_PRECISION amp divisor applies ONLY to `VARIANT_0` (mirrors the
    // companion `_resolve_calculation_inputs_via_io`: `amp = raw_a //
    // A_PRECISION if y_variant == VARIANT_0 else raw_a`). `VARIANT_1` does
    // NOT divide — this is distinct from `omits_a_precision()` (used inside
    // stableswap_get_y's c/b formulas, where Variant1 also omits). A real
    // VARIANT_1 pool (Curve 3pool) exposed the bug: under-amplifying by
    // A_PRECISION mispriced every swap vs the on-chain oracle.
    assert_eq!(
        resolve_amp(U256::from(20_000u64), A_PREC, YVariant::Standard),
        U256::from(20_000u64)
    );
    assert_eq!(
        resolve_amp(U256::from(20_000u64), A_PREC, YVariant::Variant0),
        U256::from(200u64)
    );
    // VARIANT_1 keeps the full raw amp (no A_PRECISION divisor).
    assert_eq!(
        resolve_amp(U256::from(20_000u64), A_PREC, YVariant::Variant1),
        U256::from(20_000u64)
    );
}

/// Every axis byte is decoded ONCE, at the boundary that receives it (the
/// `PyO3` registration door / the `curve_dy` setter), so the calculator's
/// dispatch is exhaustive over the enums and an unmapped byte is refused where
/// it arrives instead of reaching a style arm.
#[test]
fn style_discriminants_round_trip_through_the_stored_byte() {
    for style in [
        SwapStyle::Standard,
        SwapStyle::RateAdjusted,
        SwapStyle::RawBalance,
        SwapStyle::Crypto,
        SwapStyle::LiveAdmin,
        SwapStyle::LiveAdminDynamic,
        SwapStyle::LiveAdminDynamicPrecision,
        SwapStyle::LiveAdminOracle,
        SwapStyle::NoOneFeeRate,
        SwapStyle::CyToken,
        SwapStyle::RateAdjustedNoOne,
    ] {
        assert_eq!(
            SwapStyle::try_from_u8(style as u8),
            Some(style),
            "{style:?}"
        );
    }
    for lending in [
        LendingRateStyle::None,
        LendingRateStyle::Ctoken,
        LendingRateStyle::Ytoken,
        LendingRateStyle::CyToken,
        LendingRateStyle::Aeth,
        LendingRateStyle::Reth,
        LendingRateStyle::Oracle,
    ] {
        assert_eq!(
            LendingRateStyle::try_from_u8(lending as u8),
            Some(lending),
            "{lending:?}"
        );
    }
    for rate in [
        MetapoolRateStyle::Standard,
        MetapoolRateStyle::PrecisionVp,
        MetapoolRateStyle::RedemptionVp,
    ] {
        assert_eq!(
            MetapoolRateStyle::try_from_u8(rate as u8),
            Some(rate),
            "{rate:?}"
        );
    }
    for underlying in [
        MetapoolUnderlyingStyle::Standard,
        MetapoolUnderlyingStyle::Redemption,
        MetapoolUnderlyingStyle::PrecisionVp,
    ] {
        assert_eq!(
            MetapoolUnderlyingStyle::try_from_u8(underlying as u8),
            Some(underlying),
            "{underlying:?}"
        );
    }

    // Out of range: the Python `auto()` enums are 1-based, so 0 is not a style,
    // and a byte past the declaration names nothing.
    assert_eq!(SwapStyle::try_from_u8(0), None);
    assert_eq!(SwapStyle::try_from_u8(12), None);
    assert_eq!(LendingRateStyle::try_from_u8(0), None);
    assert_eq!(LendingRateStyle::try_from_u8(8), None);
    assert_eq!(MetapoolRateStyle::try_from_u8(0), None);
    assert_eq!(MetapoolRateStyle::try_from_u8(4), None);
    assert_eq!(MetapoolUnderlyingStyle::try_from_u8(0), None);
    assert_eq!(MetapoolUnderlyingStyle::try_from_u8(4), None);
}

#[test]
fn i_equals_j_rejected() {
    let i = inputs();
    assert_eq!(
        calculate_dy(0, 0, one(), &i).unwrap_err(),
        CurveSwapError::IndexOutOfBounds
    );
}

// ──────────────────────────────────────────────────────────────────────────
// GUSD/3Crv metapool rate-source pin (block 26_204_126)
//
// The contract's `_vp_rate()` prices off the metapool's cached
// `base_virtual_price()` while the base cache is fresh (600 s) and off the
// base pool's live `get_virtual_price()` after expiry — a 21_035 wei rate
// difference that moves a 260_189 GUSD swap by 50_528_091 wei of dy. Both
// expected values below are recorded contract/Rust outputs for the same
// otherwise-identical state, pinning the metapool math to the input it must
// receive; which value the I/O layer resolves is
// `curve_dy_io::resolve_metapool_base_rate`'s rule.
// ──────────────────────────────────────────────────────────────────────────

/// The observed GUSD/3Crv metapool state at block 26_204_126, with `vp` as the
/// only substitution point (the cached vs live base virtual price).
fn gusd_3crv_inputs(vp: U256) -> DyCalculationInputs {
    let mut i = inputs();
    i.balances = vec![
        U256::from(26_018_948_u64),
        U256::from(777_378_229_033_900_005_289_262_u128),
    ];
    i.rate_multipliers = vec![U256::from(10u64).pow(U256::from(34u64)), one()];
    i.precision_multipliers = vec![U256::from(10u64).pow(U256::from(16u64)), U256::from(1u8)];
    i.fee = U256::from(4_000_000_u64);
    i.amp = U256::from(100_000_u64); // a_coefficient 1000 x a_precision 100
    i.a_precision = A_PREC;
    i.metapool = true;
    i.metapool_rate_style = MetapoolRateStyle::Standard; // STANDARD: rates = [rate_multipliers[0], vp]
    i.virtual_price = Some(vp);
    i.scaled_redemption_price = None;
    i
}

#[test]
fn gusd_3crv_swap_pins_the_cached_base_virtual_price_result() {
    // The metapool's cached base vp — the value the contract prices with.
    let dy = calculate_dy(
        0,
        1,
        U256::from(260_189_u64),
        &gusd_3crv_inputs(U256::from(1_039_823_717_425_653_995_u128)),
    )
    .unwrap();
    assert_eq!(dy, U256::from(2_505_906_561_443_977_164_727_u128));
}

#[test]
fn gusd_3crv_swap_pins_the_live_base_virtual_price_result() {
    // The base pool's live vp — the value a live read produces, 21_035 wei
    // higher and 50_528_091 wei lower in dy.
    let dy = calculate_dy(
        0,
        1,
        U256::from(260_189_u64),
        &gusd_3crv_inputs(U256::from(1_039_823_717_425_675_030_u128)),
    )
    .unwrap();
    assert_eq!(dy, U256::from(2_505_906_561_443_926_636_636_u128));
}
