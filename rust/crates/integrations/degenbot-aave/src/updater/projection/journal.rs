//! A canonical delta's journaled evidence: the exact chain position it was emitted
//! at, the generation relationship its reduction consumed, and its versioned
//! encoding (ADR-105 D7).
//!
//! The delta vocabulary owns meaning, encoding, and this vocabulary's shapes. The
//! position is stated flat ([`LogCoordinate`]) rather than as a [`LogRef`] because
//! it is the journal's identity unit: two entries at one position differ only by
//! their ordinal, and a same-height peer block is a different position because its
//! block hash is part of the identity (ADR-105 D1). Moving between the two is
//! lossless in both directions.

use alloy::primitives::B256;
use degenbot_core::canonical_head::ChainAnchor;
use degenbot_core::canonical_head::LogRef;

use super::{CanonicalDelta, GenerationActivation, GenerationRef};

/// The encoding version every journaled delta states. A vocabulary change that
/// alters what [`CanonicalDelta::encode`] emits advances this tag, so a reader
/// can tell two encodings apart without guessing (ADR-105 D7).
///
/// v2 is the identity-evidence cut-over (card LPRXIO, ADR-111 D12): the same
/// text, now over non-reusable surrogate identities whose creations the frame
/// carries. A v1 subject names an id a deletion and a recreation could have
/// made ambiguous, so a v1 row is refused at decode — never replayed under
/// assumptions its ids cannot prove.
pub const DELTA_ENCODING_VERSION: &str = "aave.canonical-delta/v2";

/// One exact chain position: the block identity, the transaction identity, and
/// the block-wide log index.
///
/// A position is the journal's identity unit: two entries at one position differ
/// only by their [`DeltaJournalEntry`] ordinal (one log can carry more than one
/// delta), and a same-height peer block is a different position because its
/// block hash is part of the identity (ADR-105 D1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LogCoordinate {
    anchor: ChainAnchor,
    tx_hash: B256,
    tx_index: u64,
    log_index: u64,
}

impl LogCoordinate {
    /// The position of `log_index` in transaction `tx_hash` (at `tx_index`)
    /// inside `anchor`'s block.
    #[must_use]
    pub const fn new(anchor: ChainAnchor, tx_hash: B256, tx_index: u64, log_index: u64) -> Self {
        Self {
            anchor,
            tx_hash,
            tx_index,
            log_index,
        }
    }

    /// The exact block identity this position sits in.
    #[must_use]
    pub const fn anchor(&self) -> ChainAnchor {
        self.anchor
    }

    /// The transaction's own hash.
    #[must_use]
    pub const fn tx_hash(&self) -> B256 {
        self.tx_hash
    }

    /// The transaction's index within its block.
    #[must_use]
    pub const fn tx_index(&self) -> u64 {
        self.tx_index
    }

    /// The log's block-wide index.
    #[must_use]
    pub const fn log_index(&self) -> u64 {
        self.log_index
    }
}

impl From<LogRef> for LogCoordinate {
    fn from(at: LogRef) -> Self {
        let tx = at.tx();
        Self::new(*tx.anchor(), tx.hash(), tx.index(), at.index())
    }
}

impl TryFrom<LogCoordinate> for LogRef {
    type Error = super::ProjectionError;

    fn try_from(at: LogCoordinate) -> Result<Self, Self::Error> {
        let tx =
            degenbot_core::canonical_head::TxRef::new(at.anchor(), at.tx_hash(), at.tx_index())
                .map_err(|error| super::ProjectionError::EntityKey {
                    key: error.to_string(),
                })?;
        Ok(Self::new(tx, at.log_index()))
    }
}

/// One generation-qualified relationship a delta was reduced under.
///
/// Identity is the entity key plus the activation (ADR-105 D6): a same-height
/// replacement activates a different generation rather than mutating one, and a
/// role or link entity with no revision contract carries `revision: None`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GenerationRecord {
    /// The stable logical entity key (`"scaled-token{asset=2,leg=collateral}"`).
    pub entity: String,
    /// Where the generation came into being.
    pub activation: GenerationActivation,
    /// The entity's revision fact, where it has one.
    pub revision: Option<u32>,
}

/// One canonical delta's journaled evidence: the exact position it was emitted
/// at, the generation it was reduced under, and its versioned encoding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeltaJournalEntry {
    /// The delta's exact chain position.
    pub position: LogCoordinate,
    /// The generation relationship, when the delta consumed one.
    pub generation: Option<GenerationRecord>,
    /// The delta's canonical encoding (owned by the delta's vocabulary).
    pub encoding: String,
}

fn generation_record(generation: GenerationRef) -> GenerationRecord {
    GenerationRecord {
        entity: generation.entity().encode(),
        activation: generation.activation(),
        revision: generation.revision(),
    }
}

/// One delta's journal entry: its exact position, its generation relationship,
/// and its canonical encoding.
#[must_use]
pub fn journal_entry(delta: &CanonicalDelta) -> DeltaJournalEntry {
    DeltaJournalEntry {
        position: LogCoordinate::from(delta.source()),
        generation: delta.generation().map(generation_record),
        encoding: delta.encode(),
    }
}

/// A chunk's deltas in emission order, as the journal entries it persists.
#[must_use]
pub fn journal_entries(deltas: &[CanonicalDelta]) -> Vec<DeltaJournalEntry> {
    deltas.iter().map(journal_entry).collect()
}

#[cfg(test)]
#[expect(clippy::unwrap_used)]
mod tests {
    use super::*;
    use degenbot_core::canonical_head::{ChainAnchor, TxRef};
    use degenbot_db::ScaledTokenPosition;

    use crate::projection::{DeltaEffect, GenerationEntity, PositionSubject};

    fn source() -> LogRef {
        let anchor = ChainAnchor::new(
            1,
            26_130_441,
            B256::repeat_byte(0xaa),
            B256::repeat_byte(0x99),
        )
        .unwrap();
        let tx = TxRef::new(anchor, B256::repeat_byte(0xbb), 3).unwrap();
        LogRef::new(tx, 7)
    }

    #[test]
    fn a_delta_maps_to_its_exact_position_encoding_and_generation() {
        let delta = CanonicalDelta::new(
            source(),
            Some(GenerationRef::new(
                GenerationEntity::ScaledToken {
                    asset_id: 2,
                    position: ScaledTokenPosition::Collateral,
                },
                1,
            )),
            DeltaEffect::ScaledBalance {
                subject: PositionSubject {
                    position: ScaledTokenPosition::Collateral,
                    position_id: 9,
                },
                balance_delta: alloy::primitives::I256::try_from(5_i64).unwrap(),
                index: alloy::primitives::U256::from(7_u64),
            },
        );
        let entry = journal_entry(&delta);
        assert_eq!(entry.position.anchor(), *source().tx().anchor());
        assert_eq!(entry.position.tx_hash(), source().tx().hash());
        assert_eq!(entry.position.tx_index(), 3);
        assert_eq!(entry.position.log_index(), 7);
        assert_eq!(entry.encoding, delta.encode());
        let record = entry.generation.unwrap();
        assert_eq!(record.entity, "scaled-token{asset=2,leg=collateral}");
        assert_eq!(record.activation, GenerationActivation::Seed);
        assert_eq!(record.revision, Some(1));
    }

    #[test]
    fn an_event_activated_generation_carries_its_activation_position() {
        let at = source();
        let delta = CanonicalDelta::new(
            at,
            Some(GenerationRef::activated_at(
                GenerationEntity::Contract {
                    market_id: 1,
                    role: crate::projection::ContractRole::Pool,
                },
                Some(2),
                at,
            )),
            DeltaEffect::GhoRefreshDiscount { position_id: 4 },
        );
        let record = journal_entry(&delta).generation.unwrap();
        assert_eq!(record.entity, "contract{market=1,role=pool}");
        assert_eq!(record.revision, Some(2));
        assert_eq!(record.activation, GenerationActivation::Event(at));
    }

    #[test]
    fn a_generation_free_delta_journals_no_relationship() {
        let delta = CanonicalDelta::new(
            source(),
            None,
            DeltaEffect::GhoRefreshDiscount { position_id: 1 },
        );
        assert_eq!(journal_entry(&delta).generation, None);
        assert_eq!(journal_entries(std::slice::from_ref(&delta)).len(), 1);
    }

    #[test]
    fn a_coordinate_round_trips_through_its_exact_position() {
        let at = source();
        let coordinate = LogCoordinate::from(at);
        assert_eq!(LogRef::try_from(coordinate).unwrap(), at);
    }
}
