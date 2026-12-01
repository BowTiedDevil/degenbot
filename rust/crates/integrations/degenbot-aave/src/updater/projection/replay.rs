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

use alloy::primitives::B256;
use degenbot_core::canonical_head::{ChainAnchor, LogRef, TxRef};

use super::configuration::ConfigurationEffect;
use super::decode::decode_effect;
use super::{
    CanonicalDelta, DeltaEffect, GenerationActivation, GenerationEntity, GenerationRef,
    ProjectionError,
};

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
        let (position, rest) = encoding.split_once(" generation ").ok_or_else(bad)?;
        let source = position_of(position, row.frame, encoding)?;
        let (generation_text, effect_text) = rest.split_once(" effect=").ok_or_else(bad)?;
        let generation = generation_of(generation_text, row.frame, encoding)?;
        let effect = decode_effect(effect_text, source, row.market_id)?;
        require_market(&effect, row.market_id)?;
        let delta = Self::new(source, generation, effect);
        if delta.encode() != encoding {
            return Err(bad());
        }
        Ok(delta)
    }
}

/// The exact position an encoding prefix states, proved against the retained
/// frame's own block identity.
fn position_of(
    position: &str,
    frame: ChainAnchor,
    encoding: &str,
) -> Result<LogRef, ProjectionError> {
    let stated = split_position(position, encoding)?;
    if stated.chain != frame.chain_id()
        || stated.number != frame.number()
        || stated.block_hash != frame.hash()
    {
        return Err(ProjectionError::DeltaSource {
            encoding: encoding.to_string(),
            frame: format!(
                "{}/{}/{}",
                frame.chain_id(),
                frame.number(),
                alloy::hex::encode(frame.hash())
            ),
        });
    }
    let tx = TxRef::new(frame, stated.tx_hash, stated.tx_index).map_err(|_| {
        ProjectionError::DeltaEncoding {
            encoding: encoding.to_string(),
        }
    })?;
    Ok(LogRef::new(tx, stated.log_index))
}

/// The generation relationship an encoding states.
fn generation_of(
    text: &str,
    frame: ChainAnchor,
    encoding: &str,
) -> Result<Option<GenerationRef>, ProjectionError> {
    if text == "none" {
        return Ok(None);
    }
    let bad = || ProjectionError::DeltaEncoding {
        encoding: encoding.to_string(),
    };
    let (entity_text, rest) = text.split_once(" activated=").ok_or_else(bad)?;
    let (activation_text, revision_text) = rest.split_once(" revision=").ok_or_else(bad)?;
    let entity = GenerationEntity::decode(entity_text)?;
    let revision = match revision_text {
        "none" => None,
        value => Some(value.parse::<u32>().map_err(|_| bad())?),
    };
    let activation = match activation_text {
        "seed" => GenerationActivation::Seed,
        position => {
            let stated = split_position(position, encoding)?;
            if stated.chain != frame.chain_id()
                || stated.number != frame.number()
                || stated.block_hash != frame.hash()
            {
                return Err(ProjectionError::DeltaGeneration {
                    generation: text.to_string(),
                    frame: format!(
                        "{}/{}/{}",
                        frame.chain_id(),
                        frame.number(),
                        alloy::hex::encode(frame.hash())
                    ),
                });
            }
            let tx = TxRef::new(frame, stated.tx_hash, stated.tx_index).map_err(|_| {
                ProjectionError::DeltaEncoding {
                    encoding: encoding.to_string(),
                }
            })?;
            GenerationActivation::Event(LogRef::new(tx, stated.log_index))
        }
    };
    Ok(Some(GenerationRef::restored(entity, activation, revision)))
}

/// One position's parsed text: the block identity, the transaction identity,
/// and the block-wide log index.
#[derive(Debug, Clone, Copy)]
struct PositionText {
    chain: u64,
    number: u64,
    block_hash: B256,
    tx_hash: B256,
    tx_index: u64,
    log_index: u64,
}

/// Split `chain/number/block_hash/tx_hash/tx_index/log_index` into its parts,
/// refusing any other shape.
fn split_position(text: &str, encoding: &str) -> Result<PositionText, ProjectionError> {
    let bad = || ProjectionError::DeltaEncoding {
        encoding: encoding.to_string(),
    };
    let mut parts = text.split('/');
    let chain = parse_u64(parts.next().ok_or_else(bad)?).ok_or_else(bad)?;
    let number = parse_u64(parts.next().ok_or_else(bad)?).ok_or_else(bad)?;
    let block_hash = parse_hash(parts.next().ok_or_else(bad)?).ok_or_else(bad)?;
    let tx_hash = parse_hash(parts.next().ok_or_else(bad)?).ok_or_else(bad)?;
    let tx_index = parse_u64(parts.next().ok_or_else(bad)?).ok_or_else(bad)?;
    let log_index = parse_u64(parts.next().ok_or_else(bad)?).ok_or_else(bad)?;
    if parts.next().is_some() {
        return Err(bad());
    }
    Ok(PositionText {
        chain,
        number,
        block_hash,
        tx_hash,
        tx_index,
        log_index,
    })
}

fn parse_u64(text: &str) -> Option<u64> {
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

/// One unprefixed 32-byte hex hash, as the encoding writes hashes.
fn parse_hash(text: &str) -> Option<B256> {
    if text.len() != 64 {
        return None;
    }
    let bytes = alloy::hex::decode(text).ok()?;
    <[u8; 32]>::try_from(bytes.as_slice()).ok().map(B256::from)
}

/// The market an effect body states, when it states one.
fn effect_market(effect: &DeltaEffect) -> Option<i64> {
    match effect {
        DeltaEffect::Configuration(
            ConfigurationEffect::EModeCategoryAdded { market_id, .. }
            | ConfigurationEffect::PriceOracleUpdated { market_id, .. }
            | ConfigurationEffect::ReserveInitialized { market_id, .. }
            | ConfigurationEffect::ContractRevisionUpdated { market_id, .. }
            | ConfigurationEffect::PoolDataProviderUpdated { market_id, .. }
            | ConfigurationEffect::ContractInserted { market_id, .. }
            | ConfigurationEffect::ContractAddressChanged { market_id, .. }
            | ConfigurationEffect::Upgraded { market_id, .. },
        ) => Some(*market_id),
        _ => None,
    }
}

fn require_market(effect: &DeltaEffect, market_id: i64) -> Result<(), ProjectionError> {
    match effect_market(effect) {
        Some(stated) if stated != market_id => Err(ProjectionError::DeltaMarket {
            market: market_id,
            stated,
        }),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests;
