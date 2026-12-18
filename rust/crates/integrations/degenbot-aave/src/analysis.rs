//! Aave V3 position analysis — pure math for liquidation-risk assessment.
//!
//! No I/O, no `pyo3`: a pure projection from the decoded records to the risk
//! verdict the CLI renders.
//! Consumes the record structs [`degenbot_db::aave`] already produces
//! ([`AaveUserRecord`], [`AaveCollateralPositionRecord`],
//! [`AaveDebtPositionRecord`]) + builds the derived [`CollateralPositionData`]
//! / [`DebtPositionData`] / [`UserPositionSummary`] the CLI risk display
//! reads. The scaled→actual balance math routes through
//! [`crate::wad_ray_math`] (`ray_mul_floor` for collateral,
//! `ray_mul_ceil` for debt) — the parity-gate byte-identical Rust oracle.
//!
//! # Float discipline
//!
//! Index arithmetic is integer-exact (`U256`), and so is the health factor a
//! caller acts on: [`calculate_health_factor_value`] divides the weighted
//! collateral by the debt in integers and scales the quotient by `1e18`, so
//! the ratio it carries is a `U256` no float ever rounded. The `f64` beside
//! it is the rendered form — a lossy limb sum (`u256_to_f64`, exact up to
//! `2^53` and within ~`2^-53` relative above it) for threshold comparison and
//! display, never a value a caller re-derives fixed point from. The max-LTV
//! ratio is `f64` only.
//!
//! `clippy::arithmetic_side_effects` is denied in non-test builds so an
//! unchecked integer operator cannot enter this valuation path; overflow must
//! travel as [`AnalysisError::WadRay`].

#![cfg_attr(not(test), deny(clippy::arithmetic_side_effects))]

use std::collections::HashMap;

use crate::{ray_mul_ceil, ray_mul_floor, WadRayError, WAD};
use alloy::primitives::U256;
use degenbot_db::aave::{AaveCollateralPositionRecord, AaveDebtPositionRecord, AaveUserRecord};
use thiserror::Error;

/// A position whose asset the oracle could not price.
///
/// The health factor, the totals and every other decision-facing value refuse
/// on this: pricing an absent oracle entry at 1 reads a liquidatable account as
/// safe, and no value is better than a false "safe".
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("no oracle price for {asset}")]
pub struct UnpricedAsset {
    /// The unpriced underlying's address.
    pub asset: String,
}

impl UnpricedAsset {
    fn of(asset: &str) -> Self {
        Self {
            asset: asset.to_string(),
        }
    }
}

/// Why a position analysis could not answer.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum AnalysisError {
    /// A scaled-balance computation overflowed.
    #[error(transparent)]
    WadRay(#[from] WadRayError),
    /// A position carrying value holds an asset with no oracle price.
    #[error(transparent)]
    Unpriced(#[from] UnpricedAsset),
    /// A collateral position names an asset with no
    /// `aave_v3_collateral_config` row, so whether it counts as collateral
    /// is unknown rather than enabled.
    #[error("no collateral configuration for asset id={asset_id} ({asset_address})")]
    MissingCollateralConfig {
        /// The `aave_v3_assets.id` the position names.
        asset_id: i64,
        /// The stored underlying address, for the operator.
        asset_address: String,
    },
}

/// Basis points: `10_000` = 100%.
pub const BASIS_POINTS: i64 = 10_000;

/// A position is "at risk" when its health factor drops below this buffer.
pub const HEALTH_FACTOR_AT_RISK_THRESHOLD: f64 = 1.1;

/// A position is liquidatable when its health factor drops below 1.0.
pub const HEALTH_FACTOR_LIQUIDATABLE_THRESHOLD: f64 = 1.0;

// =========================================================================
// Derived position data (built from the flat records)
// =========================================================================

/// Collateral position with calculated values for risk analysis.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CollateralPositionData {
    pub asset_address: String,
    pub asset_symbol: Option<String>,
    pub scaled_balance: U256,
    pub actual_balance: U256,
    pub liquidation_threshold: i64,
    pub ltv: i64,
    pub is_enabled_as_collateral: bool,
    pub in_emode: bool,
    pub emode_category_id: Option<i64>,
    pub price: Option<U256>,
}

impl CollateralPositionData {
    /// Liquidation threshold used for health-factor calculation.
    /// Returns `0` if collateral is disabled by user preference.
    #[must_use]
    pub fn effective_liquidation_threshold(&self) -> i64 {
        if self.is_enabled_as_collateral {
            self.liquidation_threshold
        } else {
            0
        }
    }

    /// Balance adjusted by price, in oracle base currency units:
    /// `actual_balance * price`, or `None` when the asset has no oracle
    /// price. An unpriced asset has no value to report — the caller refuses
    /// rather than pricing it at 1.
    ///
    /// # Errors
    ///
    /// [`WadRayError::Overflow`] when the product exceeds `MAX_UINT256`.
    pub fn price_adjusted_balance(&self) -> Result<Option<U256>, WadRayError> {
        self.price
            .map(|price| {
                self.actual_balance
                    .checked_mul(price)
                    .ok_or(WadRayError::Overflow)
            })
            .transpose()
    }
}

/// Debt position with calculated values for risk analysis.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DebtPositionData {
    pub asset_address: String,
    pub asset_symbol: Option<String>,
    pub scaled_balance: U256,
    pub actual_balance: U256,
    pub in_emode: bool,
    pub emode_category_id: Option<i64>,
    pub price: Option<U256>,
}

impl DebtPositionData {
    /// Balance adjusted by price, in oracle base currency units:
    /// `actual_balance * price`, or `None` when the asset has no oracle
    /// price. An unpriced asset has no value to report — the caller refuses
    /// rather than pricing it at 1.
    ///
    /// # Errors
    ///
    /// [`WadRayError::Overflow`] when the product exceeds `MAX_UINT256`.
    pub fn price_adjusted_balance(&self) -> Result<Option<U256>, WadRayError> {
        self.price
            .map(|price| {
                self.actual_balance
                    .checked_mul(price)
                    .ok_or(WadRayError::Overflow)
            })
            .transpose()
    }
}

/// Summary of a user's Aave V3 position for liquidation risk assessment.
///
/// `total_collateral_value` / `total_debt_value` are the (integer) sums of
/// `price_adjusted_balance`; `U256` keeps the sums byte-exact (a float-typed
/// field would round the intermediate).
#[derive(Debug, Clone, PartialEq)]
pub struct UserPositionSummary {
    pub user_address: String,
    pub market_id: i64,
    pub emode_category_id: Option<i64>,
    pub is_isolation_mode: bool,
    /// The market's isolation-mode debt has crossed the isolated asset's debt
    /// ceiling: the cap the ceiling enforces on that asset's market-wide borrow
    /// is already breached. A caveat on the reading — the ceiling never reduces
    /// an account's debt, so it must never raise its ratio.
    pub isolation_debt_ceiling_exceeded: bool,
    pub collateral_positions: Vec<CollateralPositionData>,
    pub debt_positions: Vec<DebtPositionData>,
    pub total_collateral_value: U256,
    pub total_debt_value: U256,
    /// The exact health factor in wad (`1e18` is the liquidation threshold),
    /// computed in integers by [`calculate_health_factor_value`]. The analysis's
    /// own risk decisions compare the rendered `health_factor` float; this
    /// exact value is available to callers that carry it (for example the
    /// persisted position summary) instead of re-deriving it from the float.
    pub health_factor_ratio: Option<U256>,
    /// The same ratio rendered as a float, for threshold comparison and
    /// display.
    pub health_factor: Option<f64>,
    pub max_ltv_ratio: Option<f64>,
}

impl UserPositionSummary {
    /// `True` if position is near liquidation (HF < at-risk threshold).
    #[must_use]
    pub fn is_at_risk(&self) -> bool {
        match self.health_factor {
            Some(hf) => hf < HEALTH_FACTOR_AT_RISK_THRESHOLD,
            None => false,
        }
    }

    /// `True` if position can be liquidated (HF < 1).
    #[must_use]
    pub fn is_liquidatable(&self) -> bool {
        match self.health_factor {
            Some(hf) => hf < HEALTH_FACTOR_LIQUIDATABLE_THRESHOLD,
            None => false,
        }
    }

    /// `True` if the user has any debt positions.
    #[must_use]
    pub fn has_debt(&self) -> bool {
        !self.debt_positions.is_empty()
    }
}

/// Result of analyzing positions for liquidation risk.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PositionAnalysisResult {
    pub safe_users: Vec<UserPositionSummary>,
    pub at_risk_users: Vec<UserPositionSummary>,
    pub liquidatable_users: Vec<UserPositionSummary>,
}

impl PositionAnalysisResult {
    /// Total users across all buckets.
    #[must_use]
    pub fn total_users(&self) -> usize {
        [
            self.safe_users.len(),
            self.at_risk_users.len(),
            self.liquidatable_users.len(),
        ]
        .into_iter()
        .sum()
    }

    /// At-risk count.
    #[must_use]
    pub fn at_risk_count(&self) -> usize {
        self.at_risk_users.len()
    }

    /// Liquidatable count.
    #[must_use]
    pub fn liquidatable_count(&self) -> usize {
        self.liquidatable_users.len()
    }

    /// Categorize a user summary by health factor.
    ///
    /// The bucket comes from the summary's own risk predicates, so a summary
    /// cannot be filed at risk while its own `is_at_risk()` answers false.
    pub fn categorize(&mut self, summary: UserPositionSummary) {
        if summary.is_liquidatable() {
            self.liquidatable_users.push(summary);
        } else if summary.is_at_risk() {
            self.at_risk_users.push(summary);
        } else {
            self.safe_users.push(summary);
        }
    }

    /// Sort at-risk + liquidatable users by health factor (lowest first).
    ///
    /// A present health factor sorts ascending, so `Some(0.0)` — the
    /// maximally liquidatable account — ranks first. An absent health factor
    /// (`None`, no debt) ranks last.
    pub fn sort_by_risk(&mut self) {
        self.at_risk_users.sort_by(compare_risk);
        self.liquidatable_users.sort_by(compare_risk);
    }
}

// =========================================================================
// Pure calculation functions
// =========================================================================

/// Calculate actual collateral balance from a scaled balance.
///
/// Uses floor rounding (`ray_mul_floor`) to match Aave V3 behavior — the
/// collateral balance is not over-accounted.
///
/// # Errors
///
/// Returns [`WadRayError`] on `ray_mul_floor` overflow.
pub fn calculate_actual_collateral_balance(
    scaled_balance: U256,
    liquidity_index: U256,
) -> Result<U256, WadRayError> {
    ray_mul_floor(scaled_balance, liquidity_index)
}

/// Calculate actual debt balance from a scaled balance.
///
/// Uses ceil rounding (`ray_mul_ceil`) to match Aave V3 behavior — the debt
/// is not under-accounted.
///
/// # Errors
///
/// Returns [`WadRayError`] on `ray_mul_ceil` overflow.
pub fn calculate_actual_debt_balance(
    scaled_balance: U256,
    borrow_index: U256,
) -> Result<U256, WadRayError> {
    ray_mul_ceil(scaled_balance, borrow_index)
}

/// Whether an asset shares the user's active eMode category. The one
/// eMode-match predicate: the threshold/LTV selectors and the position rows
/// all read this same rule.
#[must_use]
pub fn in_user_emode(user_emode: i64, asset_emode_category_id: Option<i64>) -> bool {
    user_emode > 0 && asset_emode_category_id == Some(user_emode)
}

/// Get the effective liquidation threshold for a collateral position.
///
/// If the user is in eMode and the asset is in the same eMode category, use
/// the eMode liquidation threshold; otherwise the standard threshold.
#[must_use]
pub fn get_liquidation_threshold(
    asset_lt: i64,
    emode_lt: Option<i64>,
    user_emode: i64,
    asset_emode_category_id: Option<i64>,
) -> i64 {
    if in_user_emode(user_emode, asset_emode_category_id) {
        if let Some(lt) = emode_lt {
            return lt;
        }
    }
    asset_lt
}

/// Get the effective LTV for a collateral position.
///
/// If the user is in eMode and the asset is in the same eMode category, use
/// the eMode LTV; otherwise the standard LTV.
#[must_use]
pub fn get_ltv(
    asset_ltv: i64,
    emode_ltv: Option<i64>,
    user_emode: i64,
    asset_emode_category_id: Option<i64>,
) -> i64 {
    if in_user_emode(user_emode, asset_emode_category_id) {
        if let Some(ltv) = emode_ltv {
            return ltv;
        }
    }
    asset_ltv
}

/// Build [`CollateralPositionData`] from a flat record.
///
/// # Errors
///
/// Returns [`WadRayError`] if the scaled-balance computation overflows.
pub fn build_collateral_position_data(
    record: &AaveCollateralPositionRecord,
    user_emode: i64,
    collateral_enabled: bool,
    price: Option<U256>,
) -> Result<CollateralPositionData, WadRayError> {
    let actual_balance =
        calculate_actual_collateral_balance(record.balance, record.liquidity_index)?;
    let lt = get_liquidation_threshold(
        record.asset_lt,
        record.emode_lt,
        user_emode,
        record.e_mode_category_id,
    );
    let ltv = get_ltv(
        record.asset_ltv,
        record.emode_ltv,
        user_emode,
        record.e_mode_category_id,
    );
    let in_emode = in_user_emode(user_emode, record.e_mode_category_id);
    Ok(CollateralPositionData {
        asset_address: record.underlying_address.clone(),
        asset_symbol: record.underlying_symbol.clone(),
        scaled_balance: record.balance,
        actual_balance,
        liquidation_threshold: lt,
        ltv,
        is_enabled_as_collateral: collateral_enabled,
        in_emode,
        emode_category_id: record.e_mode_category_id,
        price,
    })
}

/// Build [`DebtPositionData`] from a flat record.
///
/// # Errors
///
/// Returns [`WadRayError`] if the scaled-balance computation overflows.
pub fn build_debt_position_data(
    record: &AaveDebtPositionRecord,
    user_emode: i64,
    price: Option<U256>,
) -> Result<DebtPositionData, WadRayError> {
    let actual_balance = calculate_actual_debt_balance(record.balance, record.borrow_index)?;
    let in_emode = in_user_emode(user_emode, record.e_mode_category_id);
    Ok(DebtPositionData {
        asset_address: record.underlying_address.clone(),
        asset_symbol: record.underlying_symbol.clone(),
        scaled_balance: record.balance,
        actual_balance,
        in_emode,
        emode_category_id: record.e_mode_category_id,
        price,
    })
}

/// One health factor in both forms a caller needs, from one integer
/// computation: the exact wad ratio a decision acts on, and the float a display
/// renders.
///
/// The rendered form is a projection of the exact one rather than a second
/// estimation of the position, so the two can only differ by the float's own
/// rounding.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HealthFactorValue {
    /// `HF · 1e18` floored to an integer: the value a caller compares against
    /// the liquidation threshold, and the one a fixed-point consumer carries.
    pub ratio: U256,
    /// The same ratio as a float, for threshold comparison and rendering.
    pub rendered: f64,
}

/// Calculate the health factor for a user position, in both forms.
///
/// `HF = Σ(collateral · price · LT) · 1e18 / (Σ(debt · price) · BASIS_POINTS)`
///
/// Prices are in 8-decimal oracle format. Ok(None) when there is no debt (or
/// the effective debt is zero). Integer division floors the ratio, so the
/// carried one is never above the true one: a ratio rounded up could report an
/// account as safer than it is.
///
/// The isolation-mode debt ceiling is deliberately not a term here. It is a
/// market-level cap on the isolated asset's total borrow, denominated in that
/// asset's own two-decimal token units, while this ratio's denominators are
/// base-currency values: clamping one with the other compares two different
/// quantities and can only shrink the denominator, which reports an account as
/// SAFER than the debt it owes. Whatever the ceiling means for an account, it
/// is a caveat on the reading (see
/// [`UserPositionSummary::isolation_debt_ceiling_exceeded`]), never a discount
/// on debt.
///
/// # Errors
///
/// [`UnpricedAsset`] when a position carrying value holds an asset with no
/// oracle price. The factor refuses: an unpriced leg priced at 1 would report a
/// fabricated ratio.
pub fn calculate_health_factor_value(
    collateral_positions: &[CollateralPositionData],
    debt_positions: &[DebtPositionData],
) -> Result<Option<HealthFactorValue>, AnalysisError> {
    let Some((weighted_collateral, denominator)) =
        health_factor_terms(collateral_positions, debt_positions)?
    else {
        return Ok(None);
    };
    let numerator = weighted_collateral
        .checked_mul(WAD)
        .ok_or(WadRayError::Overflow)?;
    let ratio = numerator
        .checked_div(denominator)
        .ok_or(WadRayError::ZeroDivision)?;
    Ok(Some(HealthFactorValue {
        ratio,
        rendered: u256_to_f64(weighted_collateral) / u256_to_f64(denominator),
    }))
}

/// [`calculate_health_factor_value`]'s exact ratio alone: the fixed-point
/// health factor a decision carries, at the `1e18` wad scale.
///
/// # Errors
///
/// [`UnpricedAsset`] when a position carrying value holds an asset with no
/// oracle price.
pub fn calculate_health_factor_ratio(
    collateral_positions: &[CollateralPositionData],
    debt_positions: &[DebtPositionData],
) -> Result<Option<U256>, AnalysisError> {
    Ok(
        calculate_health_factor_value(collateral_positions, debt_positions)?
            .map(|value| value.ratio),
    )
}

/// [`calculate_health_factor_value`]'s rendered ratio alone: the float the
/// risk report buckets and displays.
///
/// # Errors
///
/// [`UnpricedAsset`] when a position carrying value holds an asset with no
/// oracle price.
pub fn calculate_health_factor(
    collateral_positions: &[CollateralPositionData],
    debt_positions: &[DebtPositionData],
) -> Result<Option<f64>, AnalysisError> {
    Ok(
        calculate_health_factor_value(collateral_positions, debt_positions)?
            .map(|value| value.rendered),
    )
}

/// The two integer terms the health factor is a quotient of: the
/// liquidation-threshold weighted collateral, and the debt scaled by
/// [`BASIS_POINTS`]. `None` when the account owes nothing.
///
/// Both terms are in oracle base-currency units, so their quotient needs no
/// unit correction beyond the two scales they already carry.
///
/// # Errors
///
/// [`UnpricedAsset`] when a position carrying value holds an asset with no
/// oracle price.
#[expect(clippy::cast_sign_loss)]
fn health_factor_terms(
    collateral_positions: &[CollateralPositionData],
    debt_positions: &[DebtPositionData],
) -> Result<Option<(U256, U256)>, AnalysisError> {
    let mut weighted_collateral = U256::ZERO;
    for collateral_pos in collateral_positions {
        if !collateral_pos.is_enabled_as_collateral || collateral_pos.actual_balance == U256::ZERO {
            continue;
        }
        let priced = collateral_pos
            .price_adjusted_balance()?
            .ok_or_else(|| UnpricedAsset::of(&collateral_pos.asset_address))?;
        let weighted = priced
            .checked_mul(U256::from(
                collateral_pos.effective_liquidation_threshold().max(0) as u64,
            ))
            .ok_or(WadRayError::Overflow)?;
        weighted_collateral = weighted_collateral
            .checked_add(weighted)
            .ok_or(WadRayError::Overflow)?;
    }

    let mut total_debt = U256::ZERO;
    for debt_pos in debt_positions {
        if debt_pos.actual_balance == U256::ZERO {
            continue;
        }
        let value = debt_pos
            .price_adjusted_balance()?
            .ok_or_else(|| UnpricedAsset::of(&debt_pos.asset_address))?;
        total_debt = total_debt.checked_add(value).ok_or(WadRayError::Overflow)?;
    }

    if total_debt == U256::ZERO {
        return Ok(None);
    }

    let basis_points = U256::from(BASIS_POINTS as u64);
    let denominator = total_debt
        .checked_mul(basis_points)
        .ok_or(WadRayError::Overflow)?;
    Ok(Some((weighted_collateral, denominator)))
}

/// Analyze a single user's position for liquidation risk.
///
/// # Errors
///
/// [`AnalysisError::WadRay`] if any scaled-balance computation overflows, and
/// [`AnalysisError::Unpriced`] when a position carrying value holds an asset
/// the price map does not cover. A partial price map is not a cheaper
/// analysis: the summary refuses rather than valuing the missing leg at 1.
#[expect(clippy::cast_sign_loss, clippy::implicit_hasher)]
pub fn analyze_user_position(
    user: &AaveUserRecord,
    collateral_positions: &[AaveCollateralPositionRecord],
    debt_positions: &[AaveDebtPositionRecord],
    collateral_config_map: &HashMap<i64, bool>,
    price_map: Option<&HashMap<String, U256>>,
) -> Result<UserPositionSummary, AnalysisError> {
    let user_emode = user.e_mode;
    let price_for = |address: &str| price_map.and_then(|prices| prices.get(address)).copied();

    let mut collateral_data = Vec::with_capacity(collateral_positions.len());
    for pos in collateral_positions {
        let collateral_enabled = *collateral_config_map.get(&pos.asset_id).ok_or_else(|| {
            AnalysisError::MissingCollateralConfig {
                asset_id: pos.asset_id,
                asset_address: pos.underlying_address.clone(),
            }
        })?;
        let price = price_for(&pos.underlying_address);
        collateral_data.push(build_collateral_position_data(
            pos,
            user_emode,
            collateral_enabled,
            price,
        )?);
    }

    let mut debt_data = Vec::with_capacity(debt_positions.len());
    for pos in debt_positions {
        let price = price_for(&pos.underlying_address);
        debt_data.push(build_debt_position_data(pos, user_emode, price)?);
    }

    let isolation_debt_ceiling_exceeded = user.is_isolation_mode
        && user
            .isolation_debt_ceiling
            .is_some_and(|ceiling| user.isolation_mode_debt > ceiling);

    let health_factor = calculate_health_factor_value(&collateral_data, &debt_data)?;

    let mut total_collateral_value = U256::ZERO;
    let mut max_ltv_capacity = U256::ZERO;
    for position in collateral_data
        .iter()
        .filter(|p| p.is_enabled_as_collateral && p.actual_balance > U256::ZERO)
    {
        let position_value = position
            .price_adjusted_balance()?
            .ok_or_else(|| UnpricedAsset::of(&position.asset_address))?;
        total_collateral_value = total_collateral_value
            .checked_add(position_value)
            .ok_or(WadRayError::Overflow)?;
        let ltv_capacity = position_value
            .checked_mul(U256::from(position.ltv.max(0) as u64))
            .ok_or(WadRayError::Overflow)?;
        max_ltv_capacity = max_ltv_capacity
            .checked_add(ltv_capacity)
            .ok_or(WadRayError::Overflow)?;
    }

    let mut total_debt_value = U256::ZERO;
    for position in debt_data.iter().filter(|p| p.actual_balance > U256::ZERO) {
        let value = position
            .price_adjusted_balance()?
            .ok_or_else(|| UnpricedAsset::of(&position.asset_address))?;
        total_debt_value = total_debt_value
            .checked_add(value)
            .ok_or(WadRayError::Overflow)?;
    }
    let total_debt_raw = total_debt_value;

    let max_ltv_ratio = if total_debt_raw > U256::ZERO && max_ltv_capacity > U256::ZERO {
        let numer = total_debt_raw
            .checked_mul(U256::from(BASIS_POINTS as u64))
            .ok_or(WadRayError::Overflow)?;
        Some(u256_to_f64(numer) / u256_to_f64(max_ltv_capacity))
    } else {
        None
    };

    Ok(UserPositionSummary {
        user_address: user.address.clone(),
        market_id: user.market_id,
        emode_category_id: if user_emode > 0 {
            Some(user_emode)
        } else {
            None
        },
        is_isolation_mode: user.is_isolation_mode,
        isolation_debt_ceiling_exceeded,
        collateral_positions: collateral_data,
        debt_positions: debt_data,
        total_collateral_value,
        total_debt_value,
        health_factor_ratio: health_factor.map(|value| value.ratio),
        health_factor: health_factor.map(|value| value.rendered),
        max_ltv_ratio,
    })
}

// =========================================================================
// Internal helpers
// =========================================================================

/// Risk order for two position summaries: present health factors ascending,
/// then absent (`None`).
fn compare_risk(a: &UserPositionSummary, b: &UserPositionSummary) -> std::cmp::Ordering {
    match (a.health_factor, b.health_factor) {
        (Some(a), Some(b)) => a.total_cmp(&b),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    }
}

/// Convert a `U256` to `f64` via a lossy limb sum: exact for values ≤ `2^53`,
/// within ~`2^-53` relative above it.
#[expect(clippy::cast_precision_loss)]
fn u256_to_f64(v: U256) -> f64 {
    let limbs = v.into_limbs();
    (limbs[0] as f64)
        + (limbs[1] as f64) * 2f64.powi(64)
        + (limbs[2] as f64) * 2f64.powi(128)
        + (limbs[3] as f64) * 2f64.powi(192)
}

#[expect(clippy::unwrap_used)]
#[cfg(test)]
mod tests {
    //! The analysis spec: inputs and expected results for the Aave position
    //! analysis.

    use super::*;
    use alloy::primitives::U256;
    use std::collections::HashMap;

    const ZERO_ADDR_HEX: &str = "0x0000000000000000000000000000000000000000";

    fn addr(n: u8) -> String {
        // A 40-hex-char address with `n` as the last hex digit. Kept as a
        // `String` (the analysis records key on address strings) — the value
        // itself is not checksum-validated.
        format!("0x{zero39}{n:x}", zero39 = "0".repeat(39))
    }

    #[expect(clippy::too_many_arguments)]
    fn make_collateral_position_data(
        asset_address: &str,
        asset_symbol: &str,
        scaled_balance: u128,
        actual_balance: u128,
        liquidation_threshold: i64,
        ltv: i64,
        is_enabled_as_collateral: bool,
        in_emode: bool,
        price: Option<u128>,
    ) -> CollateralPositionData {
        CollateralPositionData {
            asset_address: asset_address.to_string(),
            asset_symbol: Some(asset_symbol.to_string()),
            scaled_balance: U256::from(scaled_balance),
            actual_balance: U256::from(actual_balance),
            liquidation_threshold,
            ltv,
            is_enabled_as_collateral,
            in_emode,
            emode_category_id: None,
            price: price.map(U256::from),
        }
    }

    fn make_debt_position_data(
        asset_address: &str,
        asset_symbol: &str,
        scaled_balance: u128,
        actual_balance: u128,
        price: Option<u128>,
    ) -> DebtPositionData {
        DebtPositionData {
            asset_address: asset_address.to_string(),
            asset_symbol: Some(asset_symbol.to_string()),
            scaled_balance: U256::from(scaled_balance),
            actual_balance: U256::from(actual_balance),
            in_emode: false,
            emode_category_id: None,
            price: price.map(U256::from),
        }
    }

    const UNIT_PRICE: u128 = 1_000_000;

    /// The pure factor over fully priced fixtures.
    #[expect(
        clippy::expect_used,
        reason = "every fixture in this module prices its positions; a refusal here is the fixture's own bug"
    )]
    fn factor(collateral: &[CollateralPositionData], debt: &[DebtPositionData]) -> Option<f64> {
        calculate_health_factor(collateral, debt).expect("every fixture here prices its positions")
    }

    // ── health-factor composition ─────────────────────────────────────────

    #[test]
    fn no_debt_returns_none() {
        let collateral = make_collateral_position_data(
            ZERO_ADDR_HEX,
            "WETH",
            1000,
            1000,
            8000,
            7500,
            true,
            false,
            Some(UNIT_PRICE),
        );
        let result = factor(&[collateral], &[]);
        assert!(result.is_none());
    }

    #[test]
    fn safe_position() {
        let collateral = make_collateral_position_data(
            ZERO_ADDR_HEX,
            "WETH",
            1000,
            1000,
            8000,
            7500,
            true,
            false,
            Some(UNIT_PRICE),
        );
        let debt = make_debt_position_data(&addr(1), "USDC", 500, 500, Some(UNIT_PRICE));
        let result = factor(&[collateral], &[debt]);
        assert!(result.is_some());
        assert!(result.unwrap() > 1.0);
    }

    #[test]
    fn liquidatable_position() {
        let collateral = make_collateral_position_data(
            ZERO_ADDR_HEX,
            "WETH",
            100,
            100,
            8000,
            7500,
            true,
            false,
            Some(UNIT_PRICE),
        );
        let debt = make_debt_position_data(&addr(1), "USDC", 100, 100, Some(UNIT_PRICE));
        let result = factor(&[collateral], &[debt]);
        assert!(result.is_some());
        assert!(result.unwrap() < 1.0);
    }

    #[test]
    fn disabled_collateral_zero_weight() {
        let collateral = make_collateral_position_data(
            ZERO_ADDR_HEX,
            "WETH",
            1000,
            1000,
            8000,
            7500,
            false,
            false,
            Some(UNIT_PRICE),
        );
        let debt = make_debt_position_data(&addr(1), "USDC", 500, 500, Some(UNIT_PRICE));
        let result = factor(&[collateral], &[debt]);
        assert!(result.is_some());
        assert!((result.unwrap() - 0.0).abs() < 1e-9);
    }

    #[test]
    fn multiple_collateral_and_debt() {
        let collateral_a = make_collateral_position_data(
            &addr(1),
            "WETH",
            1000,
            1000,
            8000,
            7500,
            true,
            false,
            Some(UNIT_PRICE),
        );
        let collateral_b = make_collateral_position_data(
            &addr(2),
            "WBTC",
            2000,
            2000,
            7000,
            6500,
            true,
            false,
            Some(UNIT_PRICE),
        );
        let debt_a = make_debt_position_data(&addr(3), "USDC", 1000, 1000, Some(UNIT_PRICE));
        let debt_b = make_debt_position_data(&addr(4), "DAI", 500, 500, Some(UNIT_PRICE));
        let result = factor(&[collateral_a, collateral_b], &[debt_a, debt_b]);
        // Weighted collateral: (1000*8000) + (2000*7000) = 8M + 14M = 22M
        // Total debt: 1000 + 500 = 1500
        // HF = 22_000_000 / (1500 * 10000) = 22M / 15M ≈ 1.4667
        assert!(result.is_some());
        let got = result.unwrap();
        let want = 22_000_000.0 / 15_000_000.0;
        assert!((got - want).abs() <= want.abs() * 1e-6);
    }

    #[test]
    fn price_adjusted_collateral() {
        let collateral = make_collateral_position_data(
            ZERO_ADDR_HEX,
            "WETH",
            1,
            1,
            8000,
            7500,
            true,
            false,
            Some(2_000_000_000), // $2000 in 8 decimals
        );
        let debt = make_debt_position_data(&addr(1), "USDC", 1, 1, Some(1_000_000));
        let result = factor(&[collateral], &[debt]);
        assert!(result.is_some());
        let got = result.unwrap();
        assert!((got - 1600.0).abs() <= 1600.0 * 1e-6);
    }

    /// The ceiling a market sets on its isolated asset's total borrow is a
    /// market fact about that asset's token units. The account's ratio is the
    /// account's own debt in base currency, so no ceiling can appear in it —
    /// and no ceiling can be the reason a ratio moves.
    #[test]
    fn isolation_mode_ceiling_is_not_a_term_in_the_ratio() {
        let collateral = make_collateral_position_data(
            ZERO_ADDR_HEX,
            "WETH",
            10_000,
            10_000,
            8000,
            7500,
            true,
            false,
            Some(UNIT_PRICE),
        );
        let debt = make_debt_position_data(&addr(1), "USDC", 5_000, 5_000, Some(UNIT_PRICE));
        let result = factor(
            std::slice::from_ref(&collateral),
            std::slice::from_ref(&debt),
        );
        assert!(result.is_some());
        let got = result.unwrap();
        let want = (10_000.0 * 1_000_000.0 * 8000.0) / (5_000.0 * 1_000_000.0 * 10_000.0);
        assert!((got - want).abs() <= want.abs() * 1e-9);
    }

    #[test]
    fn zero_balance_collateral_ignored() {
        let collateral = make_collateral_position_data(
            ZERO_ADDR_HEX,
            "WETH",
            0,
            0,
            8000,
            7500,
            true,
            false,
            Some(UNIT_PRICE),
        );
        let debt = make_debt_position_data(&addr(1), "USDC", 100, 100, Some(UNIT_PRICE));
        let result = factor(&[collateral], &[debt]);
        assert!(result.is_some());
        assert!((result.unwrap() - 0.0).abs() < 1e-9);
    }

    // ── collateral position data ──────────────────────────────────────────

    fn base_collateral_data() -> CollateralPositionData {
        make_collateral_position_data(ZERO_ADDR_HEX, "TEST", 0, 0, 8000, 7500, true, false, None)
    }

    #[test]
    fn effective_lt_enabled() {
        let pos = base_collateral_data();
        assert_eq!(pos.effective_liquidation_threshold(), 8000);
    }

    #[test]
    fn effective_lt_disabled() {
        let mut pos = base_collateral_data();
        pos.is_enabled_as_collateral = false;
        assert_eq!(pos.effective_liquidation_threshold(), 0);
    }

    #[test]
    fn price_adjusted_balance_with_price() {
        let pos = make_collateral_position_data(
            ZERO_ADDR_HEX,
            "TEST",
            0,
            100,
            8000,
            7500,
            true,
            false,
            Some(2_000_000_000),
        );
        assert_eq!(
            pos.price_adjusted_balance(),
            Ok(Some(U256::from(100u64) * U256::from(2_000_000_000u64)))
        );
    }

    /// A balance * price past `MAX_UINT256` is an overflow refusal, never a
    /// wrapped small valuation.
    #[test]
    fn price_adjusted_balance_refuses_overflow() {
        let mut pos = make_collateral_position_data(
            ZERO_ADDR_HEX,
            "TEST",
            0,
            100,
            8000,
            7500,
            true,
            false,
            Some(2),
        );
        pos.actual_balance = U256::MAX;
        assert_eq!(
            pos.price_adjusted_balance(),
            Err(WadRayError::Overflow),
            "a wrapping product must not reach the health factor"
        );
    }

    /// An asset the oracle never priced has no priced balance: the answer is
    /// absence, never the raw balance pretending to be a value in base units.
    #[test]
    fn price_adjusted_balance_without_price_is_absent() {
        let pos = base_collateral_data_with_balance(100);
        assert_eq!(pos.price_adjusted_balance(), Ok(None));
    }

    fn base_collateral_data_with_balance(actual_balance: u128) -> CollateralPositionData {
        make_collateral_position_data(
            ZERO_ADDR_HEX,
            "TEST",
            0,
            actual_balance,
            8000,
            7500,
            true,
            false,
            None,
        )
    }

    // ── TestDebtPositionDataProperties ────────────────────────────────────

    #[test]
    fn debt_price_adjusted_balance_with_price() {
        let pos = make_debt_position_data(ZERO_ADDR_HEX, "USDC", 0, 500, Some(1_000_000));
        assert_eq!(
            pos.price_adjusted_balance(),
            Ok(Some(U256::from(500u64) * U256::from(1_000_000u64)))
        );
    }

    /// An unpriced debt asset has no priced balance either: the leg is absent,
    /// not worth its raw token count.
    #[test]
    fn debt_price_adjusted_balance_without_price_is_absent() {
        let pos = make_debt_position_data(ZERO_ADDR_HEX, "USDC", 0, 500, None);
        assert_eq!(pos.price_adjusted_balance(), Ok(None));
    }

    /// A debt balance * price past `MAX_UINT256` refuses too; the debt leg does
    /// not wrap into a small obligation the health factor under-counts.
    #[test]
    fn debt_price_adjusted_balance_refuses_overflow() {
        let mut pos = make_debt_position_data(ZERO_ADDR_HEX, "USDC", 0, 1, Some(2));
        pos.actual_balance = U256::MAX;
        assert_eq!(
            pos.price_adjusted_balance(),
            Err(WadRayError::Overflow),
            "a wrapping debt product must not shrink the denominator"
        );
    }

    /// A contributing position whose asset the oracle never priced refuses the
    /// factor: pricing the leg at 1 would report a fabricated ratio, and a
    /// liquidatable account can then read safe.
    #[test]
    fn health_factor_refuses_an_unpriced_position() {
        let collateral = make_collateral_position_data(
            ZERO_ADDR_HEX,
            "WETH",
            1000,
            1000,
            8000,
            7500,
            true,
            false,
            Some(UNIT_PRICE),
        );
        let debt = make_debt_position_data(&addr(1), "USDC", 500, 500, None);
        assert_eq!(
            calculate_health_factor(&[collateral], &[debt]),
            Err(AnalysisError::Unpriced(UnpricedAsset { asset: addr(1) })),
            "the unpriced debt leg is named, never unit-priced"
        );
    }

    /// The mirror leg: an unpriced collateral position that carries balance
    /// refuses too, in the same words.
    #[test]
    fn health_factor_refuses_an_unpriced_collateral() {
        let collateral = make_collateral_position_data(
            ZERO_ADDR_HEX,
            "WETH",
            1000,
            1000,
            8000,
            7500,
            true,
            false,
            None,
        );
        let debt = make_debt_position_data(&addr(1), "USDC", 500, 500, Some(UNIT_PRICE));
        assert_eq!(
            calculate_health_factor(&[collateral], &[debt]),
            Err(AnalysisError::Unpriced(UnpricedAsset {
                asset: ZERO_ADDR_HEX.to_string(),
            })),
        );
    }

    /// The carried ratio is the integer quotient, and the rendered float is a
    /// projection of that one computation: for a position whose quotient is not
    /// representable as an `f64`, rendering the float back into fixed point
    /// lands on a different number of wei, so a carried value that matched it
    /// would have come from that round-trip instead of from the position.
    #[test]
    fn the_carried_ratio_is_the_integer_quotient_not_a_rendered_float() {
        let collateral = make_collateral_position_data(
            ZERO_ADDR_HEX,
            "WETH",
            3,
            3,
            8500,
            7500,
            true,
            false,
            Some(1),
        );
        let debt = make_debt_position_data(&addr(1), "USDC", 7, 7, Some(1));
        let weighted = U256::from(3u64) * U256::from(8_500u64);
        let denominator = U256::from(7u64) * U256::from(10_000u64);
        let exact = weighted * WAD / denominator;

        assert_eq!(
            calculate_health_factor_ratio(
                std::slice::from_ref(&collateral),
                std::slice::from_ref(&debt)
            ),
            Ok(Some(exact)),
        );
        let Some(value) = calculate_health_factor_value(&[collateral], &[debt])
            .ok()
            .flatten()
        else {
            unreachable!("both legs are priced and the account owes a debt")
        };
        assert_eq!(value.ratio, exact);
        #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let round_tripped = U256::from((value.rendered * 1e18).round() as u128);
        assert_ne!(
            value.ratio, round_tripped,
            "an f64 round-trip loses wei the exact quotient keeps"
        );
    }

    // ── TestUserPositionSummaryProperties ─────────────────────────────────

    fn make_summary(health_factor: Option<f64>) -> UserPositionSummary {
        UserPositionSummary {
            user_address: ZERO_ADDR_HEX.to_string(),
            market_id: 1,
            emode_category_id: None,
            is_isolation_mode: false,
            isolation_debt_ceiling_exceeded: false,
            collateral_positions: Vec::new(),
            debt_positions: Vec::new(),
            total_collateral_value: U256::ZERO,
            total_debt_value: U256::ZERO,
            health_factor_ratio: health_factor.map(wad_of),
            health_factor,
            max_ltv_ratio: None,
        }
    }

    /// The wad scale of a threshold fixture's ratio, for the properties that
    /// read the carried form. These fixtures state a decimal and no decision
    /// reads it back, so the scale is the fixture's own.
    #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    fn wad_of(rendered: f64) -> U256 {
        U256::from((rendered * 1e18).round() as u128)
    }

    #[test]
    fn at_risk_below_threshold() {
        assert!(make_summary(Some(1.05)).is_at_risk());
    }

    #[test]
    fn at_risk_above_threshold() {
        assert!(!make_summary(Some(1.5)).is_at_risk());
    }

    #[test]
    fn liquidatable_below_one() {
        assert!(make_summary(Some(0.95)).is_liquidatable());
    }

    #[test]
    fn not_liquidatable_above_one() {
        assert!(!make_summary(Some(1.05)).is_liquidatable());
    }

    #[test]
    fn none_health_factor_is_safe() {
        let summary = make_summary(None);
        assert!(!summary.is_at_risk());
        assert!(!summary.is_liquidatable());
        assert!(!summary.has_debt());
    }

    #[test]
    fn has_debt() {
        let summary = UserPositionSummary {
            user_address: ZERO_ADDR_HEX.to_string(),
            market_id: 1,
            emode_category_id: None,
            is_isolation_mode: false,
            isolation_debt_ceiling_exceeded: false,
            collateral_positions: Vec::new(),
            debt_positions: vec![make_debt_position_data(
                ZERO_ADDR_HEX,
                "USDC",
                100,
                100,
                None,
            )],
            total_collateral_value: U256::ZERO,
            total_debt_value: U256::ZERO,
            health_factor_ratio: None,
            health_factor: None,
            max_ltv_ratio: None,
        };
        assert!(summary.has_debt());
    }

    // ── TestBuildCollateralPositionData ──────────────────────────────────

    #[expect(clippy::too_many_arguments)]
    fn make_collateral_record(
        asset_id: i64,
        balance: u128,
        underlying_address: &str,
        underlying_symbol: &str,
        e_mode_category_id: Option<i64>,
        asset_lt: i64,
        asset_ltv: i64,
        emode_lt: Option<i64>,
        emode_ltv: Option<i64>,
    ) -> AaveCollateralPositionRecord {
        AaveCollateralPositionRecord {
            asset_id,
            balance: U256::from(balance),
            underlying_address: underlying_address.to_string(),
            underlying_symbol: Some(underlying_symbol.to_string()),
            liquidity_index: U256::from(10u128).pow(U256::from(27u64)), // 1e27 (RAY)
            e_mode_category_id,
            asset_lt,
            asset_ltv,
            emode_lt,
            emode_ltv,
        }
    }

    #[test]
    fn build_collateral_from_record() {
        let record =
            make_collateral_record(1, 1000, &addr(1), "WETH", None, 8000, 7500, None, None);
        let result = build_collateral_position_data(&record, 0, true, None).unwrap();
        assert_eq!(result.asset_address, addr(1));
        assert_eq!(result.asset_symbol.as_deref(), Some("WETH"));
        assert_eq!(result.scaled_balance, U256::from(1000u64));
        assert!(result.is_enabled_as_collateral);
        assert_eq!(result.liquidation_threshold, 8000);
        assert_eq!(result.ltv, 7500);
    }

    #[test]
    fn build_collateral_with_emode() {
        let record = make_collateral_record(
            1,
            1000,
            &addr(1),
            "WETH",
            Some(1),
            8000,
            7500,
            Some(9500),
            Some(9000),
        );
        let result = build_collateral_position_data(&record, 1, true, None).unwrap();
        assert_eq!(result.liquidation_threshold, 9500); // eMode override
        assert_eq!(result.ltv, 9000);
        assert!(result.in_emode);
    }

    #[test]
    fn build_collateral_with_different_emode() {
        let record = make_collateral_record(
            1,
            1000,
            &addr(1),
            "WETH",
            Some(1),
            8000,
            7500,
            Some(9500),
            Some(9000),
        );
        let result = build_collateral_position_data(&record, 2, true, None).unwrap();
        assert_eq!(result.liquidation_threshold, 8000); // standard, not eMode
        assert_eq!(result.ltv, 7500);
        assert!(!result.in_emode);
    }

    #[test]
    fn build_collateral_disabled() {
        let record =
            make_collateral_record(1, 1000, &addr(1), "WETH", None, 8000, 7500, None, None);
        let result = build_collateral_position_data(&record, 0, false, None).unwrap();
        assert_eq!(result.effective_liquidation_threshold(), 0);
    }

    #[test]
    fn build_collateral_with_price() {
        let record = make_collateral_record(1, 1, &addr(1), "WETH", None, 8000, 7500, None, None);
        let result =
            build_collateral_position_data(&record, 0, true, Some(U256::from(2_000_000_000u64)))
                .unwrap();
        assert_eq!(result.price, Some(U256::from(2_000_000_000u64)));
    }

    // ── TestBuildDebtPositionData ────────────────────────────────────────

    fn make_debt_record(
        asset_id: i64,
        balance: u128,
        underlying_address: &str,
        underlying_symbol: &str,
        e_mode_category_id: Option<i64>,
    ) -> AaveDebtPositionRecord {
        AaveDebtPositionRecord {
            asset_id,
            balance: U256::from(balance),
            underlying_address: underlying_address.to_string(),
            underlying_symbol: Some(underlying_symbol.to_string()),
            borrow_index: U256::from(10u128).pow(U256::from(27u64)), // 1e27 (RAY)
            e_mode_category_id,
        }
    }

    #[test]
    fn build_debt_from_record() {
        let record = make_debt_record(1, 500, &addr(1), "USDC", None);
        let result = build_debt_position_data(&record, 0, None).unwrap();
        assert_eq!(result.asset_address, addr(1));
        assert_eq!(result.asset_symbol.as_deref(), Some("USDC"));
        assert_eq!(result.scaled_balance, U256::from(500u64));
        assert!(!result.in_emode);
    }

    #[test]
    fn build_debt_with_emode() {
        let record = make_debt_record(1, 500, &addr(1), "USDC", Some(1));
        let result = build_debt_position_data(&record, 1, None).unwrap();
        assert!(result.in_emode);
    }

    // ── TestAnalyzeUserPosition ──────────────────────────────────────────

    /// The price map the analysis seam consumes: every named underlying at the
    /// unit price.
    fn price_map(assets: &[&str]) -> HashMap<String, U256> {
        assets
            .iter()
            .map(|asset| ((*asset).to_string(), U256::from(UNIT_PRICE)))
            .collect()
    }

    fn make_user(
        id: i64,
        address: &str,
        market_id: i64,
        e_mode: i64,
        is_isolation_mode: bool,
        isolation_mode_debt: u128,
        isolation_debt_ceiling: Option<u128>,
    ) -> AaveUserRecord {
        AaveUserRecord {
            id,
            address: address.to_string(),
            market_id,
            e_mode,
            is_isolation_mode,
            isolation_mode_debt: U256::from(isolation_mode_debt),
            isolation_debt_ceiling: isolation_debt_ceiling.map(U256::from),
        }
    }

    #[test]
    fn analyze_no_debt_no_health_factor() {
        let user = make_user(1, &addr(99), 1, 0, false, 0, None);
        let collateral = vec![make_collateral_record(
            1,
            1000,
            &addr(1),
            "WETH",
            None,
            8000,
            7500,
            None,
            None,
        )];
        let prices = price_map(&[&addr(1)]);
        let mut cfg = HashMap::new();
        cfg.insert(1i64, true);
        let result = analyze_user_position(&user, &collateral, &[], &cfg, Some(&prices)).unwrap();
        assert!(result.health_factor.is_none());
    }

    #[test]
    fn analyze_safe_position() {
        let user = make_user(1, &addr(99), 1, 0, false, 0, None);
        let collateral = vec![make_collateral_record(
            1,
            1000,
            &addr(1),
            "WETH",
            None,
            8000,
            7500,
            None,
            None,
        )];
        let debt = vec![make_debt_record(2, 500, &addr(2), "USDC", None)];
        let mut cfg = HashMap::new();
        cfg.insert(1i64, true);
        let prices = price_map(&[&addr(1), &addr(2)]);
        let result = analyze_user_position(&user, &collateral, &debt, &cfg, Some(&prices)).unwrap();
        assert!(result.health_factor.is_some());
        assert!(result.health_factor.unwrap() > 1.0);
    }

    #[test]
    fn analyze_disabled_collateral_zero_hf() {
        let user = make_user(1, &addr(99), 1, 0, false, 0, None);
        let collateral = vec![make_collateral_record(
            1,
            1000,
            &addr(1),
            "WETH",
            None,
            8000,
            7500,
            None,
            None,
        )];
        let debt = vec![make_debt_record(2, 500, &addr(2), "USDC", None)];
        let mut cfg = HashMap::new();
        cfg.insert(1i64, false); // disabled
        let prices = price_map(&[&addr(1), &addr(2)]);
        let result = analyze_user_position(&user, &collateral, &debt, &cfg, Some(&prices)).unwrap();
        assert!(result.health_factor.is_some());
        assert!((result.health_factor.unwrap() - 0.0).abs() < 1e-9);
    }

    #[test]
    fn analyze_isolation_mode() {
        let user = make_user(1, &addr(99), 1, 0, true, 5000, Some(1000));
        let collateral = vec![make_collateral_record(
            1,
            1000,
            &addr(1),
            "WETH",
            None,
            8000,
            7500,
            None,
            None,
        )];
        let debt = vec![make_debt_record(2, 500, &addr(2), "USDC", None)];
        let prices = price_map(&[&addr(1), &addr(2)]);
        let mut cfg = HashMap::new();
        cfg.insert(1i64, true);
        let result = analyze_user_position(&user, &collateral, &debt, &cfg, Some(&prices)).unwrap();
        assert!(result.is_isolation_mode);
        assert!(result.health_factor.is_some());
    }

    /// The isolation-mode debt ceiling is a market-level cap on the isolated
    /// asset's total borrow, denominated in that asset's own two-decimal token
    /// units. It is not a term in this account's ratio: clamping a
    /// base-currency debt total with it compares two different quantities and
    /// only ever shrinks the health-factor DENOMINATOR, so an isolatable
    /// account reads SAFER than the debt it owes.
    #[test]
    #[expect(
        clippy::expect_used,
        reason = "the fixture prices every leg and carries debt, so the analysis reports a ratio"
    )]
    fn an_isolatable_account_is_not_read_safer() {
        let collateral = vec![make_collateral_record(
            1,
            1000,
            &addr(1),
            "WETH",
            None,
            8000,
            7500,
            None,
            None,
        )];
        let debt = vec![make_debt_record(2, 500, &addr(2), "USDC", None)];
        let mut cfg = HashMap::new();
        cfg.insert(1i64, true);
        let prices = price_map(&[&addr(1), &addr(2)]);

        let plain = make_user(1, &addr(99), 1, 0, false, 0, None);
        let plain = analyze_user_position(&plain, &collateral, &debt, &cfg, Some(&prices)).unwrap();
        let plain_hf = plain
            .health_factor
            .expect("a borrowed position has a ratio");

        let crossed = make_user(1, &addr(99), 1, 0, true, 5000, Some(1000));
        let crossed =
            analyze_user_position(&crossed, &collateral, &debt, &cfg, Some(&prices)).unwrap();
        let crossed_hf = crossed
            .health_factor
            .expect("isolation mode does not erase the ratio");
        assert_eq!(
            crossed_hf, plain_hf,
            "the market's isolation debt ceiling is not a term in this account's ratio"
        );
        assert!(
            crossed.is_isolation_mode && crossed.isolation_debt_ceiling_exceeded,
            "a market past its ceiling is a caveat on the reading, never a discount on debt"
        );

        let within = make_user(1, &addr(99), 1, 0, true, 500, Some(1000));
        let within =
            analyze_user_position(&within, &collateral, &debt, &cfg, Some(&prices)).unwrap();
        assert!(!within.isolation_debt_ceiling_exceeded);
        assert_eq!(
            within.health_factor, crossed.health_factor,
            "a market's own headroom under the ceiling does not change this account's ratio"
        );
        assert!(!plain.isolation_debt_ceiling_exceeded);
    }

    /// An absent price map is not an empty price map priced at zero or one:
    /// every contributing leg refuses as unpriced.
    #[test]
    fn analyze_refuses_a_missing_price_map() {
        let user = make_user(1, &addr(99), 1, 0, false, 0, None);
        let collateral = vec![make_collateral_record(
            1,
            1000,
            &addr(1),
            "WETH",
            None,
            8000,
            7500,
            None,
            None,
        )];
        let mut cfg = HashMap::new();
        cfg.insert(1i64, true);
        assert_eq!(
            analyze_user_position(&user, &collateral, &[], &cfg, None),
            Err(AnalysisError::Unpriced(UnpricedAsset { asset: addr(1) }))
        );
    }

    /// A partial price map is not a cheaper analysis: the missing leg refuses the
    /// whole summary, so no consumer can read a fabricated ratio off it.
    #[test]
    fn analyze_refuses_a_partial_price_map() {
        let user = make_user(1, &addr(99), 1, 0, false, 0, None);
        let collateral = vec![make_collateral_record(
            1,
            1000,
            &addr(1),
            "WETH",
            None,
            8000,
            7500,
            None,
            None,
        )];
        let debt = vec![make_debt_record(2, 500, &addr(2), "USDC", None)];
        let mut cfg = HashMap::new();
        cfg.insert(1i64, true);
        let prices = price_map(&[&addr(1)]);
        assert_eq!(
            analyze_user_position(&user, &collateral, &debt, &cfg, Some(&prices)),
            Err(AnalysisError::Unpriced(UnpricedAsset { asset: addr(2) })),
            "the unpriced debt leg refuses the summary"
        );
    }

    /// A collateral asset with no configuration row is unknown collateral
    /// state: enabling it by default would raise weighted collateral and read
    /// the account safer than its debt.
    #[test]
    fn analyze_refuses_a_missing_collateral_config() {
        let user = make_user(1, &addr(99), 1, 0, false, 0, None);
        let collateral = vec![make_collateral_record(
            1,
            1000,
            &addr(1),
            "WETH",
            None,
            8000,
            7500,
            None,
            None,
        )];
        let prices = price_map(&[&addr(1)]);
        assert_eq!(
            analyze_user_position(&user, &collateral, &[], &HashMap::new(), Some(&prices)),
            Err(AnalysisError::MissingCollateralConfig {
                asset_id: 1,
                asset_address: addr(1),
            }),
            "an absent collateral config row refuses instead of enabling"
        );
    }

    /// The WAD numerator multiplication refuses instead of wrapping the exact
    /// health factor into a small ratio.
    #[test]
    fn health_factor_refuses_numerator_overflow() {
        let mut collateral = make_collateral_position_data(
            ZERO_ADDR_HEX,
            "WETH",
            1,
            1,
            8000,
            7500,
            true,
            false,
            Some(1),
        );
        collateral.price = Some(U256::MAX / U256::from(8000u64));
        let debt = make_debt_position_data(&addr(1), "USDC", 1, 1, Some(1));
        assert_eq!(
            calculate_health_factor(&[collateral], &[debt]),
            Err(AnalysisError::WadRay(WadRayError::Overflow)),
            "a wrapped numerator must not become a small health factor"
        );
    }

    /// Debt accumulation past `MAX_UINT256` refuses instead of wrapping the
    /// denominator down and reading the account safer.
    #[test]
    fn health_factor_refuses_total_debt_overflow() {
        let mut debt_a = make_debt_position_data(&addr(1), "USDC", 1, 1, Some(1));
        debt_a.actual_balance = U256::from(1u64);
        debt_a.price = Some(U256::MAX);
        let mut debt_b = make_debt_position_data(&addr(2), "DAI", 1, 1, Some(1));
        debt_b.actual_balance = U256::from(1u64);
        debt_b.price = Some(U256::MAX);
        assert_eq!(
            calculate_health_factor(&[], &[debt_a, debt_b]),
            Err(AnalysisError::WadRay(WadRayError::Overflow)),
            "a wrapped debt total must not shrink the denominator"
        );
    }

    /// Collateral value accumulation past `MAX_UINT256` refuses instead of
    /// wrapping the reported total collateral value.
    #[test]
    fn analyze_refuses_total_collateral_overflow() {
        let user = make_user(1, &addr(99), 1, 0, false, 0, None);
        let collateral = vec![
            make_collateral_record(1, 1, &addr(1), "WETH", None, 0, 0, None, None),
            make_collateral_record(2, 1, &addr(2), "WBTC", None, 0, 0, None, None),
        ];
        let mut cfg = HashMap::new();
        cfg.insert(1i64, true);
        cfg.insert(2i64, true);
        let half_plus_one = U256::MAX / U256::from(2u64) + U256::from(1u64);
        let mut prices = HashMap::new();
        prices.insert(addr(1), half_plus_one);
        prices.insert(addr(2), half_plus_one);
        assert_eq!(
            analyze_user_position(&user, &collateral, &[], &cfg, Some(&prices)),
            Err(AnalysisError::WadRay(WadRayError::Overflow)),
            "a wrapped collateral total must not become the reported value"
        );
    }

    /// LTV capacity multiplication past `MAX_UINT256` refuses instead of wrapping
    /// the borrowed-capacity figure.
    #[test]
    fn analyze_refuses_ltv_capacity_overflow() {
        let user = make_user(1, &addr(99), 1, 0, false, 0, None);
        let collateral = vec![make_collateral_record(
            1,
            1,
            &addr(1),
            "WETH",
            None,
            8000,
            7500,
            None,
            None,
        )];
        let mut cfg = HashMap::new();
        cfg.insert(1i64, true);
        let mut prices = HashMap::new();
        prices.insert(addr(1), U256::MAX);
        assert_eq!(
            analyze_user_position(&user, &collateral, &[], &cfg, Some(&prices)),
            Err(AnalysisError::WadRay(WadRayError::Overflow)),
            "a wrapped LTV capacity must not become a borrowing allowance"
        );
    }

    /// Weighted collateral accumulation past `MAX_UINT256` refuses rather
    /// than wrapping the risk-weighted value down.
    #[test]
    fn health_factor_refuses_weighted_collateral_overflow() {
        let mut collateral = make_collateral_position_data(
            ZERO_ADDR_HEX,
            "WETH",
            1,
            1,
            8000,
            7500,
            true,
            false,
            Some(1),
        );
        collateral.actual_balance = U256::from(2u64);
        collateral.price = Some(U256::MAX);
        let debt = make_debt_position_data(&addr(1), "USDC", 1, 1, Some(UNIT_PRICE));
        assert_eq!(
            calculate_health_factor(&[collateral], &[debt]),
            Err(AnalysisError::WadRay(WadRayError::Overflow)),
            "a wrapped weighted collateral must not become a confident ratio"
        );
    }

    #[test]
    fn analyze_user_metadata_preserved() {
        let user = make_user(1, &addr(42), 7, 0, false, 0, None);
        let result = analyze_user_position(&user, &[], &[], &HashMap::new(), None).unwrap();
        assert_eq!(result.user_address, addr(42));
        assert_eq!(result.market_id, 7);
        assert_eq!(result.emode_category_id, None);
    }

    // ── PositionAnalysisResult categorize / sort ─────────────────────────

    #[test]
    fn categorize_liquidatable() {
        let mut result = PositionAnalysisResult::default();
        result.categorize(make_summary(Some(0.5)));
        assert_eq!(result.liquidatable_count(), 1);
        assert_eq!(result.at_risk_count(), 0);
        assert_eq!(result.total_users(), 1);
    }

    #[test]
    fn categorize_at_risk() {
        let mut result = PositionAnalysisResult::default();
        let summary = make_summary(Some(1.05));
        assert!(summary.is_at_risk());
        result.categorize(summary);
        assert_eq!(result.liquidatable_count(), 0);
        assert_eq!(
            result.at_risk_count(),
            1,
            "categorize agrees with is_at_risk"
        );
    }

    #[test]
    fn categorize_safe() {
        let mut result = PositionAnalysisResult::default();
        result.categorize(make_summary(Some(1.5)));
        assert_eq!(result.safe_users.len(), 1);
    }

    #[test]
    fn categorize_none_hf_is_safe() {
        let mut result = PositionAnalysisResult::default();
        result.categorize(make_summary(None));
        assert_eq!(result.safe_users.len(), 1);
    }

    #[test]
    fn sort_by_risk_orders_lowest_first() {
        let mut result = PositionAnalysisResult::default();
        // Insert out of order; after sort, lower HF comes first.
        result.at_risk_users.push(make_summary(Some(1.08)));
        result.at_risk_users.push(make_summary(Some(1.02)));
        result.at_risk_users.push(make_summary(Some(1.05)));
        result.sort_by_risk();
        let hfs: Vec<Option<f64>> = result
            .at_risk_users
            .iter()
            .map(|s| s.health_factor)
            .collect();
        assert_eq!(hfs, vec![Some(1.02), Some(1.05), Some(1.08)]);
    }

    #[test]
    fn sort_by_risk_ranks_zero_first_and_absent_last() {
        let mut result = PositionAnalysisResult::default();
        for hf in [Some(1.0), None, Some(0.0)] {
            result.at_risk_users.push(make_summary(hf));
        }
        for hf in [None, Some(1.0), Some(0.0)] {
            result.liquidatable_users.push(make_summary(hf));
        }

        result.sort_by_risk();

        let at_risk: Vec<Option<f64>> = result
            .at_risk_users
            .iter()
            .map(|s| s.health_factor)
            .collect();
        let liquidatable: Vec<Option<f64>> = result
            .liquidatable_users
            .iter()
            .map(|s| s.health_factor)
            .collect();
        assert_eq!(at_risk, vec![Some(0.0), Some(1.0), None]);
        assert_eq!(liquidatable, vec![Some(0.0), Some(1.0), None]);
    }
}
