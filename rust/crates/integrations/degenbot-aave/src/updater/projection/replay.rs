//! The continuous-recovery decoder: one complete canonical delta reconstructed
//! from the evidence a retained frame carries (ADR-105 D7, ADR-111 D5/D6).
//!
//! A continuous journal row stores a delta's versioned encoding under the frame
//! whose terminal block emitted it. The encoding states the delta's full chain
//! position and its generation relationship; the two facts it elides are
//! properties of the row — the exact block identity (the frame's anchor,
//! including the parent hash) and the market whose journal holds the row.
//!
//! `CanonicalDelta::decode` is the journal decoder: it is handed the position and
//! the generation relationship as separate values because a journal entry states
//! them separately. Continuous recovery has only the encoding and the frame, so
//! this decoder parses both from the text, proves the text's block is the frame's
//! block, reconstructs every generation activation inside that block, and
//! requires the reconstruction to re-encode byte-for-byte. Nothing is defaulted:
//! a malformed position, generation, market, or version is a refusal before any
//! relational write.
//!
//! # The same-block activation invariant
//!
//! A generation activation in the encoding is necessarily inside the delta's own
//! frame, and that is the continuous per-block reseed invariant rather than a
//! decoder limitation. Every continuous chunk is exactly one block, and
//! resolution starts each block from a freshly seeded projection view built from
//! committed relational state (the chunk substrate's seed-generation projection).
//! A generation activated by an earlier block is therefore read by a later
//! block's reduction as a `Seed` generation, and the encoding that block writes
//! states `activated=seed`; only an activation performed by an event inside the
//! same block is reduced under [`GenerationActivation::Event`], at a position the
//! retained frame carries. An encoding naming another block as its activation
//! could only come from a multi-block chunk journal, whose activation block's
//! parent identity this single retained frame does not carry, so the decoder
//! refuses (`DeltaGeneration`) rather than fabricating one. The two-block
//! production test in `run::recovery` proves the invariant through the real
//! commit and reseed path.

use degenbot_core::canonical_head::ChainAnchor;

use super::configuration::ConfigurationEffect;
use super::decode::{decode_effect, parse_generation, parse_position, split_delta_encoding};
use super::{CanonicalDelta, DeltaEffect, ProjectionError};

/// One retained delta row: the market whose journal holds it, the exact frame
/// block it was stored under, and the versioned encoding.
#[derive(Debug, Clone, Copy)]
pub struct ContinuousDeltaRow<'a> {
    /// The market whose journal holds the row.
    pub market_id: i64,
    /// The anchor of the frame the row is stored under.
    pub frame: ChainAnchor,
    /// The encoding version the row states.
    pub encoding_version: &'a str,
    /// The delta's canonical encoding.
    pub encoding: &'a str,
}

impl CanonicalDelta {
    /// Reconstruct the complete delta a retained continuous row states.
    ///
    /// # Errors
    ///
    /// `ProjectionError::DeltaEncodingVersion` for an encoding version the
    /// vocabulary does not decode; `ProjectionError::DeltaSource` when the
    /// encoding's block is not the retained frame's block; `ProjectionError::
    /// DeltaGeneration` when a generation activation outside the retained frame
    /// would have to be guessed; `ProjectionError::DeltaMarket` when an effect
    /// names another market than the row's; and `ProjectionError::DeltaEncoding`
    /// when the text is malformed or does not re-encode to the bytes it came from.
    pub fn decode_continuous(row: &ContinuousDeltaRow<'_>) -> Result<Self, ProjectionError> {
        if row.encoding_version != super::DELTA_ENCODING_VERSION {
            return Err(ProjectionError::DeltaEncodingVersion {
                version: row.encoding_version.to_string(),
            });
        }
        let encoding = row.encoding;
        let bad = || ProjectionError::DeltaEncoding {
            encoding: encoding.to_string(),
        };
        let (position, generation_text, effect_text) = split_delta_encoding(encoding)?;
        let source = parse_position(position, encoding)?.into_log_ref(row.frame, encoding)?;
        let generation = parse_generation(generation_text, row.frame, encoding)?;
        let effect = decode_effect(effect_text, source, row.market_id)?;
        require_market(&effect, row.market_id)?;
        let delta = Self::new(source, generation, effect);
        if delta.encode() != encoding {
            return Err(bad());
        }
        Ok(delta)
    }
}

/// Whether an effect body states a market id, and which one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EffectMarket {
    /// The effect body names the market it belongs to.
    Stated(i64),
    /// The effect vocabulary has no market field for this variant; the
    /// journal's market is the only scope it can be filed under.
    NotApplicable,
}

/// The market an effect body states, classified exhaustively so a new effect
/// variant must decide whether it carries a market id.
fn effect_market(effect: &DeltaEffect) -> EffectMarket {
    match effect {
        DeltaEffect::Configuration(config) => match config {
            ConfigurationEffect::EModeCategoryAdded { market_id, .. }
            | ConfigurationEffect::PriceOracleUpdated { market_id, .. }
            | ConfigurationEffect::ReserveInitialized { market_id, .. }
            | ConfigurationEffect::ContractRevisionUpdated { market_id, .. }
            | ConfigurationEffect::PoolDataProviderUpdated { market_id, .. }
            | ConfigurationEffect::ContractInserted { market_id, .. }
            | ConfigurationEffect::ContractAddressChanged { market_id, .. }
            | ConfigurationEffect::Upgraded { market_id, .. } => EffectMarket::Stated(*market_id),
            ConfigurationEffect::CollateralConfigurationChanged { .. }
            | ConfigurationEffect::EModeAssetCategoryChanged { .. }
            | ConfigurationEffect::AssetCollateralInEModeChanged { .. }
            | ConfigurationEffect::ReserveUsedAsCollateral { .. }
            | ConfigurationEffect::UserEModeSet { .. }
            | ConfigurationEffect::AssetSourceUpdated { .. }
            | ConfigurationEffect::ReserveDataUpdated { .. }
            | ConfigurationEffect::GhoDiscountPercentUpdated { .. }
            | ConfigurationEffect::GhoDiscountRateStrategyUpdated { .. }
            | ConfigurationEffect::GhoDiscountTokenUpdated { .. }
            | ConfigurationEffect::StkAaveTransfer { .. }
            | ConfigurationEffect::RewardsClaimed { .. } => EffectMarket::NotApplicable,
        },
        DeltaEffect::ScaledBalance { .. }
        | DeltaEffect::ScaledTransfer { .. }
        | DeltaEffect::DebtPositionReset { .. }
        | DeltaEffect::GhoRefreshDiscount { .. }
        | DeltaEffect::StkAaveBalanceObserved { .. }
        | DeltaEffect::GhoDiscountRefreshed { .. } => EffectMarket::NotApplicable,
    }
}

fn require_market(effect: &DeltaEffect, market_id: i64) -> Result<(), ProjectionError> {
    match effect_market(effect) {
        EffectMarket::Stated(stated) if stated != market_id => Err(ProjectionError::DeltaMarket {
            market: market_id,
            stated,
        }),
        EffectMarket::Stated(_) | EffectMarket::NotApplicable => Ok(()),
    }
}

#[cfg(test)]
mod tests;
