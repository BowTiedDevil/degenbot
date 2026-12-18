//! Curve `get_dy` I/O orchestration.
//!
//! The Rust counterpart of the Curve input resolution (including the
//! metapool resolver). Given a pool's immutable `CurvePoolIdentity`, its
//! current balances, and the stored I/O provider, it pre-resolves a
//! [`DyCalculationInputs`] snapshot so the pure `degenbot_math::curve::calculate_dy`
//! (which does no I/O) can run. This is what lets a swap path run with **no
//! Python provider / cache / calculator in the graph**.
//!
//! The provider is `Option`: plain pools with no lending/metapool/crypto /
//! live-admin need no I/O beyond balances, so a `None` provider still yields a
//! valid standard snapshot. Styles that require a provider (`lending_rates` /
//! crypto / live-admin / metapool) return `CurveInputsError::NoProvider` when
//! absent, mirroring the Python `MissingCurveData` guard.

use alloy::primitives::U256;
use degenbot_math::curve::{
    resolve_amp, resolve_ramping_a, ARampingParams, CurveSwapError, DyCalculationInputs,
    LendingRateStyle, SwapStyle,
};

use crate::sim::curve_data_provider::{CurveDataProvider, CurveDataProviderError};
use crate::state::curve_state::CurvePoolIdentity;

/// The pool `PRECISION` (18 decimals).
const PRECISION: U256 = U256::from_limbs([1_000_000_000_000_000_000, 0, 0, 0]);
/// The swap-fee denominator (1e10).
const FEE_DENOMINATOR: U256 = U256::from_limbs([10_000_000_000, 0, 0, 0]);

/// The metapool base-virtual-price cache lifetime (600 s), mirroring the
/// contract's `base_cache_updated + BASE_CACHE_EXPIRES` freshness test. This is
/// the rule's single home — no consumer keeps its own copy of the window.
const BASE_CACHE_EXPIRES: u64 = 10 * 60;

/// Errors from resolving the dy-calculation inputs.
#[derive(Debug)]
pub enum CurveInputsError {
    /// A swap style / metapool needs provider I/O but no provider is stored.
    NoProvider(&'static str),
    /// A provider fetch failed (RPC / length / unsupported).
    Provider(CurveDataProviderError),
    /// A swap-math (A-ramping) error.
    Swap(degenbot_math::curve::CurveSwapError),
    /// A length mismatch in zipped rate/balance/coin arrays.
    LengthMismatch(&'static str),
    /// The provider returned metadata from inconsistent blocks:
    /// `base_cache_updated` is ahead of the block timestamp.
    InconsistentProviderMetadata,
    /// The requested pool isn't a registered Curve pool.
    UnknownPool(u64),
    /// `get_dy_underlying` on a pool with no base pool (a plain pool).
    NotMetapool,
    /// A direct-pool or metapool swap where a balance vector has a zero entry.
    NoLiquidity,
}

impl From<degenbot_math::curve::CurveSwapError> for CurveInputsError {
    fn from(e: degenbot_math::curve::CurveSwapError) -> Self {
        Self::Swap(e)
    }
}

impl From<degenbot_math::curve::CurveMathError> for CurveInputsError {
    fn from(e: degenbot_math::curve::CurveMathError) -> Self {
        Self::Swap(degenbot_math::curve::CurveSwapError::from(e))
    }
}

/// Reject a metapool base swap when either side has a zero balance — the
/// contract's `NoLiquidity` refusal, evaluated where the balance vectors are
/// read (the core-side home the companion's pre-validation used to occupy).
///
/// # Errors
///
/// Returns [`CurveInputsError::NoLiquidity`] when the base pool or the
/// metapool carries a zero balance.
pub fn check_metapool_liquidity(
    meta_balances: &[U256],
    base_balances: &[U256],
) -> Result<(), CurveInputsError> {
    check_pool_liquidity(base_balances)?;
    check_pool_liquidity(meta_balances)
}

/// Reject a direct-pool swap when any balance is zero — the same contract
/// `NoLiquidity` refusal as [`check_metapool_liquidity`], evaluated where the
/// balance vector is read (the core-side home the companion
/// `calculate_tokens_out_from_tokens_in` pre-validation occupied).
///
/// # Errors
///
/// Returns [`CurveInputsError::NoLiquidity`] when any balance is zero.
pub fn check_pool_liquidity(balances: &[U256]) -> Result<(), CurveInputsError> {
    if balances.iter().any(U256::is_zero) {
        return Err(CurveInputsError::NoLiquidity);
    }
    Ok(())
}

/// Compute `xp = rate * balance // PRECISION` (strict-zip, matches the
/// companion `_xp`).
pub(crate) fn xp(rates: &[U256], balances: &[U256]) -> Result<Vec<U256>, CurveInputsError> {
    if rates.len() != balances.len() {
        return Err(CurveInputsError::LengthMismatch("rates/balances"));
    }
    Ok(rates
        .iter()
        .zip(balances)
        .map(|(r, b)| *r * *b / PRECISION)
        .collect())
}

/// Build `ARampingParams` from the identity, refusing an `a_precision` that
/// does not fit the math leaf's `u32` carrier rather than zeroing it.
pub(crate) fn ramping_params(
    identity: &CurvePoolIdentity,
) -> Result<ARampingParams, CurveInputsError> {
    let a_precision = u32::try_from(identity.a_precision)
        .map_err(|_| CurveInputsError::Swap(CurveSwapError::Overflow))?;
    Ok(ARampingParams {
        a_coefficient: identity.a_coefficient,
        initial_a_coefficient: identity.initial_a_coefficient,
        future_a_coefficient: identity.future_a_coefficient,
        initial_a_coefficient_time: identity.initial_a_coefficient_time,
        future_a_coefficient_time: identity.future_a_coefficient_time,
        create_timestamp: identity.create_timestamp,
        a_precision,
    })
}

/// Resolve the style-conditional dynamic-fee parameters. A field the active
/// calculator reads must be present on the identity; the snapshot carriers
/// for fields that calculator never reads are not consumed by the quote path.
fn resolve_fee_inputs(
    identity: &CurvePoolIdentity,
    swap_style: SwapStyle,
    metapool: bool,
) -> Result<(U256, U256, U256, U256), CurveInputsError> {
    let required = |value: Option<u64>, field: &'static str| -> Result<U256, CurveInputsError> {
        value
            .map(U256::from)
            .ok_or(CurveInputsError::Swap(CurveSwapError::MissingValue(field)))
    };
    let carrier = |value: Option<u64>| value.map_or(U256::ZERO, U256::from);
    let mut offpeg_fee_multiplier = carrier(identity.offpeg_fee_multiplier);
    let mut fee_gamma = carrier(identity.fee_gamma);
    let mut mid_fee = carrier(identity.mid_fee);
    let mut out_fee = carrier(identity.out_fee);
    if !metapool {
        match swap_style {
            SwapStyle::Crypto => {
                fee_gamma = required(identity.fee_gamma, "fee_gamma")?;
                mid_fee = required(identity.mid_fee, "mid_fee")?;
                out_fee = required(identity.out_fee, "out_fee")?;
            }
            SwapStyle::LiveAdminDynamic | SwapStyle::LiveAdminDynamicPrecision => {
                offpeg_fee_multiplier =
                    required(identity.offpeg_fee_multiplier, "offpeg_fee_multiplier")?;
            }
            _ => {}
        }
    }
    Ok((offpeg_fee_multiplier, fee_gamma, mid_fee, out_fee))
}

/// Resolve the lending rates: `rate_multipliers` directly for `NONE`, else a
/// `lending_rates(block)` provider fetch (matches the companion
/// `_resolve_rates`).
fn resolve_rates(
    identity: &CurvePoolIdentity,
    provider: Option<&dyn CurveDataProvider>,
    block_number: u64,
) -> Result<Vec<U256>, CurveInputsError> {
    if identity.lending_rate_style == LendingRateStyle::None {
        Ok(identity.rate_multipliers.to_vec())
    } else {
        let p = provider.ok_or(CurveInputsError::NoProvider("lending_rate"))?;
        p.lending_rates(block_number)
            .map_err(CurveInputsError::Provider)
    }
}

/// Resolve the metapool's base rate — the virtual price the metapool prices a
/// base-pool coin with.
///
/// The contract's `_vp_rate_ro()` returns the metapool's **cached**
/// `base_virtual_price()` while the base cache is fresh
/// (`block.timestamp <= base_cache_updated + 600`) and the base pool's **live**
/// `get_virtual_price()` once it has expired. Always reading the live value
/// therefore disagrees with the contract on any fresh cache whose cached vp
/// lags the live one (observed on GUSD/3Crv at block `26_204_126`: `21_035` wei
/// of rate, `50_528_091` wei of dy on a `260_189` GUSD swap).
///
/// A provider that cannot serve the cache metadata (`base_cache_updated` or
/// `block_timestamp` unavailable) has no freshness signal to apply, so it
/// degrades to the live read rather than refusing the swap.
///
/// # Errors
///
/// Returns [`CurveInputsError::Provider`] when the selected virtual-price read
/// fails.
fn resolve_metapool_base_rate(
    p: &dyn CurveDataProvider,
    block_number: u64,
) -> Result<U256, CurveInputsError> {
    let cache_metadata = p
        .base_cache_updated(block_number)
        .ok()
        .zip(p.block_timestamp(block_number).ok());
    match cache_metadata {
        Some((updated, timestamp)) if updated > timestamp => {
            Err(CurveInputsError::InconsistentProviderMetadata)
        }
        // valuation-saturating: a saturated expiry is beyond every u64 timestamp, so the cache is fresh
        Some((updated, timestamp)) if timestamp <= updated.saturating_add(BASE_CACHE_EXPIRES) => p
            .base_virtual_price(block_number)
            .map_err(CurveInputsError::Provider),
        _ => p
            .virtual_price(block_number)
            .map_err(CurveInputsError::Provider),
    }
}

/// Pre-resolve a [`DyCalculationInputs`] snapshot for a Curve pool from its
/// immutable identity + current balances + the stored provider.
///
/// `override_balances` swaps the balance source (the companion's
/// `override_state.balances`); otherwise the pool's current balances are used.
///
/// # Errors
///
/// Returns [`CurveInputsError::NoProvider`] when a style/metapool needs a
/// provider that isn't stored, [`CurveInputsError::Provider`] on a fetch
/// failure, and [`CurveInputsError::LengthMismatch`] on mismatched arrays.
#[expect(clippy::too_many_lines)] // cohesive I/O orchestration ported 1:1 from the companion
pub fn resolve_dy_inputs(
    identity: &CurvePoolIdentity,
    balances: &[U256],
    provider: Option<&dyn CurveDataProvider>,
    block_number: u64,
    override_balances: Option<&[U256]>,
) -> Result<DyCalculationInputs, CurveInputsError> {
    let pool_balances: &[U256] = match override_balances {
        Some(override_balances) => override_balances,
        None => balances,
    };
    if pool_balances.len() != identity.rate_multipliers.len() {
        return Err(CurveInputsError::LengthMismatch(
            "balances/rate_multipliers",
        ));
    }

    let block_timestamp = match provider {
        Some(p) => p
            .block_timestamp(block_number)
            .map_err(CurveInputsError::Provider)?,
        None if identity.future_a_coefficient_time.is_some() => {
            return Err(CurveInputsError::NoProvider("block_timestamp"));
        }
        // A non-ramping pool never reads this timestamp in
        // `resolve_ramping_a`, and the pure calculator has no
        // timestamp-dependent path.
        None => 0,
    };

    // Amplification: ramping A interpolation, then the YVariant0 A_PRECISION
    // divisor (mirrors the companion `_a` + `amp` resolution).
    let raw_amp = resolve_ramping_a(ramping_params(identity)?, block_timestamp)
        .map_err(CurveInputsError::Swap)?;
    let y_variant = identity.y_variant;
    let amp = resolve_amp(raw_amp, U256::from(identity.a_precision), y_variant);

    let resolved_rates = resolve_rates(identity, provider, block_number)?;
    let xp_v = xp(&resolved_rates, pool_balances)?;

    let swap_style = identity.swap_style;
    let metapool = identity.base_pool.is_some();
    let (offpeg_fee_multiplier, fee_gamma, mid_fee, out_fee) =
        resolve_fee_inputs(identity, swap_style, metapool)?;

    let mut inputs = DyCalculationInputs {
        precision: PRECISION,
        fee_denominator: FEE_DENOMINATOR,
        fee: U256::from(identity.fee),
        n_coins: pool_balances.len(),
        balances: pool_balances.to_vec(),
        rate_multipliers: identity.rate_multipliers.to_vec(),
        precision_multipliers: identity.precision_multipliers.to_vec(),
        offpeg_fee_multiplier,
        fee_gamma,
        mid_fee,
        out_fee,
        address: identity.address,
        resolved_rates: resolved_rates.clone(),
        xp: xp_v,
        block_number,
        block_timestamp,
        amp,
        d_variant: identity.d_variant,
        y_variant,
        a_precision: U256::from(identity.a_precision),
        swap_style: identity.swap_style,
        metapool,
        metapool_rate_style: identity.metapool_rate_style,
        metapool_underlying_style: identity.metapool_underlying_style,
        d: None,
        gamma: None,
        price_scale: None,
        live_balances: None,
        admin_balances: None,
        effective_balances: None,
        virtual_price: None,
        scaled_redemption_price: None,
    };

    // Metapool virtual/redemption prices.
    if metapool {
        let p = provider.ok_or(CurveInputsError::NoProvider("metapool virtual_price"))?;
        inputs.virtual_price = Some(resolve_metapool_base_rate(p, block_number)?);
        inputs.scaled_redemption_price = match p.redemption_price(block_number) {
            Ok(price) => Some(price),
            // A provider that does not support the read means "this curve has
            // no redemption price"; a transport/length failure must abort.
            Err(CurveDataProviderError::Unsupported) => None,
            Err(error) => return Err(CurveInputsError::Provider(error)),
        };
    }

    // Crypto d/gamma/price_scale.
    if swap_style == SwapStyle::Crypto {
        let p = provider.ok_or(CurveInputsError::NoProvider("crypto"))?;
        inputs.d = Some(
            p.invariant_d(block_number)
                .map_err(CurveInputsError::Provider)?,
        );
        inputs.gamma = Some(p.gamma(block_number).map_err(CurveInputsError::Provider)?);
        inputs.price_scale = Some(
            p.price_scale(block_number)
                .map_err(CurveInputsError::Provider)?,
        );
    }

    // Live-admin balances -> effective balances (and Oracle rate re-resolve).
    if matches!(
        swap_style,
        SwapStyle::LiveAdmin
            | SwapStyle::LiveAdminDynamic
            | SwapStyle::LiveAdminDynamicPrecision
            | SwapStyle::LiveAdminOracle
    ) {
        let p = provider.ok_or(CurveInputsError::NoProvider("live_admin"))?;
        let n = pool_balances.len();
        let mut live = Vec::with_capacity(n);
        for &tok in &identity.tokens {
            live.push(
                p.token_balance(tok, identity.address, block_number)
                    .map_err(CurveInputsError::Provider)?,
            );
        }
        let admin = p
            .admin_balances(block_number)
            .map_err(CurveInputsError::Provider)?;
        if admin.len() != n {
            return Err(CurveInputsError::LengthMismatch("admin_balances"));
        }
        let mut effective = Vec::with_capacity(n);
        for (l, a) in live.iter().zip(&admin) {
            effective.push(l.checked_sub(*a).ok_or(CurveInputsError::LengthMismatch(
                "admin_balance exceeds live",
            ))?);
        }

        // LIVE_ADMIN_ORACLE re-resolves rates from the pool's rate multipliers;
        // other live-admin styles reuse the already-resolved rates.
        let oracle_rates = if swap_style == SwapStyle::LiveAdminOracle {
            resolve_rates(identity, Some(p), block_number)?
        } else {
            resolved_rates.clone()
        };
        let oracle_xp = xp(&oracle_rates, &effective)?;

        inputs.live_balances = Some(live);
        inputs.admin_balances = Some(admin);
        inputs.effective_balances = Some(effective.clone());
        inputs.balances = effective;
        inputs.resolved_rates = oracle_rates;
        inputs.xp = oracle_xp;
    }

    Ok(inputs)
}

#[cfg(test)]
mod tests;
