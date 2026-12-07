//! The typed continuous-recovery evidence identities (ADR-111 D5/D6).
//!
//! Each value names one row's structural facts and refuses a fact it cannot
//! prove: a chain height is a nonnegative `SQLite` INTEGER, a frame's parent
//! height is exactly its terminal height minus one, a delta sequence is
//! nonnegative, and an encoding or a checkpoint payload is nonempty. Relational
//! coverage, linked-chain reachability, and commit atomicity are not these
//! values' work — they belong to the continuous chunk commit and the reaper.
//!
//! A block identity is [`ChainAnchor`]; nothing here restates a chain, a height,
//! a block hash, and a parent hash as a second type. The block-height lookups the
//! recovery base and the reaper issue are served by the market-leading uniqueness
//! constraints the schema declares, so no separate index duplicates them.

use std::str::FromStr;

use alloy::primitives::B256;
use degenbot_core::canonical_head::{ChainAnchor, ChainAnchorError};
use thiserror::Error;

use crate::read_session::Observation;

#[cfg(test)]
mod tests;

/// Why a typed evidence value could not be constructed.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum EvidenceError {
    /// A stored column value is negative, which no height or sequence admits.
    #[error("the {field} {value} is not a nonnegative column value")]
    NegativeColumn {
        /// The value's name in the schema.
        field: &'static str,
        /// The stored column value.
        value: i64,
    },
    /// A height or sequence no `SQLite` INTEGER column can hold.
    #[error("the {field} {value} does not fit a SQLite INTEGER column")]
    UnstorableColumn {
        /// The value's name in the schema.
        field: &'static str,
        /// The value the caller offered.
        value: u64,
    },
    /// A terminal block at height zero has no parent height to name.
    #[error("the frame's terminal block {terminal} has no parent height")]
    ParentHeight {
        /// The terminal height.
        terminal: u64,
    },
    /// The stored parent height is not exactly the terminal height minus one.
    #[error("the frame names parent height {parent}, not terminal height {terminal} minus one")]
    ParentMismatch {
        /// The terminal height.
        terminal: u64,
        /// The stored parent height.
        parent: u64,
    },
    /// A versioned encoding or checkpoint payload is empty.
    #[error("{field} is empty")]
    EmptyEncoding {
        /// The value's name in the schema.
        field: &'static str,
    },
    /// A stored hash is not one `0x`-prefixed 32-byte value.
    #[error("{field} is not one 0x-prefixed 32-byte hash: {value:?}")]
    Hash {
        /// The value's name in the schema.
        field: &'static str,
        /// The stored text.
        value: String,
    },
    /// The block identity a row states is missing a required member.
    #[error(transparent)]
    Anchor(#[from] ChainAnchorError),
    /// The frame a chunk appends does not extend the branch cursor the chunk was
    /// prepared against, so the evidence names two positions rather than one.
    #[error(
        "the frame extends parent {parent_height} {parent_hash}, not the observed cursor {observed_height} {observed_hash}"
    )]
    ParentDisagreement {
        /// The height the chunk observed.
        observed_height: u64,
        /// The hash the chunk observed.
        observed_hash: B256,
        /// The height the frame states as its parent.
        parent_height: u64,
        /// The hash the frame states as its parent.
        parent_hash: B256,
    },
    /// A checkpoint captures one block, so its anchor is the frame's terminal
    /// block and nothing else.
    #[error(
        "the checkpoint sits at {checkpoint_height} {checkpoint_hash}, not the frame terminal {terminal_height} {terminal_hash}"
    )]
    CheckpointDisagreement {
        /// The checkpoint's baseline height.
        checkpoint_height: u64,
        /// The checkpoint's baseline hash.
        checkpoint_hash: B256,
        /// The frame's terminal height.
        terminal_height: u64,
        /// The frame's terminal hash.
        terminal_hash: B256,
    },
    /// One chunk's evidence is one market's: a frame, its checkpoint, and the
    /// cursor it extends never name two markets.
    #[error("the evidence names market {stated}, not the frame's market {market}")]
    MarketDisagreement {
        /// The market the frame names.
        market: i64,
        /// The market another part of the evidence names.
        stated: i64,
    },
    /// A chunk's commit records continuous eligibility with the finalized
    /// watermark it observed, so an observation that carries none cannot be a
    /// chunk's evidence.
    #[error("the observation carries no finalized watermark")]
    NotFinalized,
}

/// The chain height a stored `INTEGER` column states.
fn height_from_column(field: &'static str, value: i64) -> Result<u64, EvidenceError> {
    u64::try_from(value).map_err(|_| EvidenceError::NegativeColumn { field, value })
}

/// The stored `INTEGER` column value a chain height or sequence occupies.
fn stored_column(field: &'static str, value: u64) -> Result<i64, EvidenceError> {
    crate::integer_column::integer_column(value)
        .map_err(|_| EvidenceError::UnstorableColumn { field, value })
}

/// One stored `0x`-prefixed 32-byte hash.
pub(super) fn parse_hash(field: &'static str, value: &str) -> Result<B256, EvidenceError> {
    if value.len() != 66 || !value.starts_with("0x") {
        return Err(EvidenceError::Hash {
            field,
            value: value.to_string(),
        });
    }
    B256::from_str(value).map_err(|_| EvidenceError::Hash {
        field,
        value: value.to_string(),
    })
}

fn encode_hash(value: B256) -> String {
    alloy::hex::encode_prefixed(value)
}

fn require_nonempty(field: &'static str, value: String) -> Result<String, EvidenceError> {
    if value.is_empty() {
        return Err(EvidenceError::EmptyEncoding { field });
    }
    Ok(value)
}

/// One market's exact terminal branch position: the continuous sync cursor's
/// `(block_number, block_hash)` pair (ADR-111 D5/D7).
///
/// The cursor names an anchor, not a frame: a baseline checkpoint and a frame's
/// terminal block are both admissible positions, so no frame identity is implied.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct BranchCursor {
    market_id: i64,
    height: i64,
    hash: B256,
}

impl BranchCursor {
    /// The cursor at `height` with terminal `hash` on one market.
    ///
    /// # Errors
    ///
    /// [`EvidenceError::UnstorableColumn`] when the height does not fit the
    /// stored `INTEGER` column.
    pub fn new(market_id: i64, height: u64, hash: B256) -> Result<Self, EvidenceError> {
        Ok(Self {
            market_id,
            height: stored_column("block height", height)?,
            hash,
        })
    }

    /// The cursor one stored row states.
    ///
    /// # Errors
    ///
    /// [`EvidenceError::NegativeColumn`] for a negative height and
    /// [`EvidenceError::Hash`] for anything but one `0x` 32-byte hash.
    pub fn from_columns(market_id: i64, height: i64, hash: &str) -> Result<Self, EvidenceError> {
        height_from_column("block height", height)?;
        Ok(Self {
            market_id,
            height,
            hash: parse_hash("block hash", hash)?,
        })
    }

    /// The market the cursor belongs to.
    #[must_use]
    pub const fn market_id(&self) -> i64 {
        self.market_id
    }

    /// The cursor's chain height.
    #[must_use]
    pub const fn height(&self) -> u64 {
        self.height.cast_unsigned()
    }

    /// The cursor's terminal block hash.
    #[must_use]
    pub const fn hash(&self) -> B256 {
        self.hash
    }

    /// This cursor's `(market_id, block_number, block_hash)` columns.
    #[must_use]
    pub fn to_columns(&self) -> (i64, i64, String) {
        (self.market_id, self.height, encode_hash(self.hash))
    }
}

/// A delta's position inside the frame that owns it: the `delta_sequence`
/// column, nonnegative and contiguous per frame by the commit's construction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DeltaSequence(i64);

impl DeltaSequence {
    /// The sequence numbered `value`.
    ///
    /// # Errors
    ///
    /// [`EvidenceError::UnstorableColumn`] when the sequence does not fit the
    /// stored `INTEGER` column.
    pub fn new(value: u64) -> Result<Self, EvidenceError> {
        Ok(Self(stored_column("delta sequence", value)?))
    }

    /// The sequence one stored row states.
    ///
    /// # Errors
    ///
    /// [`EvidenceError::NegativeColumn`] for a negative sequence.
    pub fn from_column(value: i64) -> Result<Self, EvidenceError> {
        height_from_column("delta sequence", value).map(|_| Self(value))
    }

    /// The sequence as a number.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0.cast_unsigned()
    }

    /// The sequence's stored `INTEGER` column value.
    #[must_use]
    pub const fn column(self) -> i64 {
        self.0
    }
}

/// One market-scoped block frame: its terminal [`ChainAnchor`] and, derived
/// from that anchor, its parent identity (ADR-111 D5).
///
/// The parent identity is inline rather than a frame reference: a retained
/// branch's first frame parents a baseline checkpoint, which is not a frame.
/// The anchor's own `parent_hash` is the parent identity's hash, so no second
/// block identity is stated here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct BlockFrame {
    market_id: i64,
    terminal: ChainAnchor,
}

impl BlockFrame {
    /// The frame whose terminal block is `terminal` on one market.
    ///
    /// # Errors
    ///
    /// [`EvidenceError::UnstorableColumn`] when the terminal height does not fit
    /// the stored `INTEGER` column, and [`EvidenceError::ParentHeight`] when the
    /// terminal block has no parent height.
    pub fn new(market_id: i64, terminal: ChainAnchor) -> Result<Self, EvidenceError> {
        stored_column("block height", terminal.number())?;
        if terminal.number().checked_sub(1).is_none() {
            return Err(EvidenceError::ParentHeight {
                terminal: terminal.number(),
            });
        }
        Ok(Self {
            market_id,
            terminal,
        })
    }

    /// The frame one stored row states; `chain_id` is the market's own chain.
    ///
    /// # Errors
    ///
    /// [`EvidenceError::NegativeColumn`] for a negative stored height,
    /// [`EvidenceError::Hash`] for a malformed identity hash,
    /// [`EvidenceError::ParentMismatch`] when the stored parent height is not the
    /// terminal height minus one, and [`EvidenceError::Anchor`] when the stated
    /// block identity is missing a member.
    pub fn from_columns(
        chain_id: u64,
        market_id: i64,
        block_number: i64,
        block_hash: &str,
        parent_block_number: i64,
        parent_block_hash: &str,
    ) -> Result<Self, EvidenceError> {
        let number = height_from_column("block height", block_number)?;
        let parent = height_from_column("parent block height", parent_block_number)?;
        if parent.checked_add(1) != Some(number) {
            return Err(EvidenceError::ParentMismatch {
                terminal: number,
                parent,
            });
        }
        let terminal = ChainAnchor::new(
            chain_id,
            number,
            parse_hash("block hash", block_hash)?,
            parse_hash("parent block hash", parent_block_hash)?,
        )?;
        Self::new(market_id, terminal)
    }

    /// The market the frame belongs to.
    #[must_use]
    pub const fn market_id(&self) -> i64 {
        self.market_id
    }

    /// The frame's terminal block identity.
    #[must_use]
    pub const fn terminal(&self) -> ChainAnchor {
        self.terminal
    }

    /// The parent height every frame states: exactly the terminal height minus
    /// one.
    #[must_use]
    pub fn parent_height(&self) -> u64 {
        self.terminal.number() - 1
    }

    /// The parent identity's hash, which is the terminal anchor's own parent
    /// hash.
    #[must_use]
    pub const fn parent_hash(&self) -> B256 {
        self.terminal.parent_hash()
    }

    /// This frame's stored
    /// `(market_id, block_number, block_hash, parent_block_number,
    /// parent_block_hash)` columns.
    ///
    /// Two rows share the terminal height's `INTEGER` bound, so the parent
    /// height is storability-checked through it.
    ///
    /// # Errors
    ///
    /// [`EvidenceError::UnstorableColumn`] when the terminal height does not fit
    /// the stored `INTEGER` column.
    pub fn to_columns(&self) -> Result<(i64, i64, String, i64, String), EvidenceError> {
        let number = stored_column("block height", self.terminal.number())?;
        Ok((
            self.market_id,
            number,
            encode_hash(self.terminal.hash()),
            number - 1,
            encode_hash(self.terminal.parent_hash()),
        ))
    }
}

/// The opaque versioned encoding of one canonical delta (ADR-105 D7, ADR-111
/// D5): the `encoding_version` and `delta_encoding` columns, both nonempty.
///
/// The canonical payload itself stays in the protocol crate; this value carries
/// it as stored text and validates only that the two parts are stated.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CanonicalDeltaEncoding {
    encoding_version: String,
    delta_encoding: String,
}

impl CanonicalDeltaEncoding {
    /// The encoding a frame's delta row states.
    ///
    /// # Errors
    ///
    /// [`EvidenceError::EmptyEncoding`] for an empty version or encoding.
    pub fn new(
        encoding_version: impl Into<String>,
        delta_encoding: impl Into<String>,
    ) -> Result<Self, EvidenceError> {
        Ok(Self {
            encoding_version: require_nonempty("encoding_version", encoding_version.into())?,
            delta_encoding: require_nonempty("delta_encoding", delta_encoding.into())?,
        })
    }

    /// The encoding's version.
    #[must_use]
    pub fn encoding_version(&self) -> &str {
        &self.encoding_version
    }

    /// The canonical delta's encoded payload.
    #[must_use]
    pub fn delta_encoding(&self) -> &str {
        &self.delta_encoding
    }
}

/// One market-scoped baseline checkpoint's exact anchor and encoding version
/// (ADR-111 D5/D6).
///
/// A checkpoint's recovery base is selected by this anchor, so the value states
/// the same exact `(block_number, block_hash)` pair a branch cursor does.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CheckpointMetadata {
    market_id: i64,
    height: i64,
    hash: B256,
    encoding_version: String,
}

impl CheckpointMetadata {
    /// The checkpoint metadata for `height`/`hash` under `encoding_version`.
    ///
    /// # Errors
    ///
    /// [`EvidenceError::UnstorableColumn`] when the height does not fit the
    /// stored `INTEGER` column and [`EvidenceError::EmptyEncoding`] for an empty
    /// version.
    pub fn new(
        market_id: i64,
        height: u64,
        hash: B256,
        encoding_version: impl Into<String>,
    ) -> Result<Self, EvidenceError> {
        Ok(Self {
            market_id,
            height: stored_column("block height", height)?,
            hash,
            encoding_version: require_nonempty("encoding_version", encoding_version.into())?,
        })
    }

    /// The metadata one stored row states.
    ///
    /// # Errors
    ///
    /// As [`Self::new`] plus [`EvidenceError::NegativeColumn`] for a negative
    /// height and [`EvidenceError::Hash`] for a malformed anchor hash.
    pub fn from_columns(
        market_id: i64,
        height: i64,
        hash: &str,
        encoding_version: &str,
    ) -> Result<Self, EvidenceError> {
        height_from_column("block height", height)?;
        Ok(Self {
            market_id,
            height,
            hash: parse_hash("block hash", hash)?,
            encoding_version: require_nonempty("encoding_version", encoding_version.to_string())?,
        })
    }

    /// The market the checkpoint belongs to.
    #[must_use]
    pub const fn market_id(&self) -> i64 {
        self.market_id
    }

    /// The checkpoint's baseline height.
    #[must_use]
    pub const fn height(&self) -> u64 {
        self.height.cast_unsigned()
    }

    /// The checkpoint's baseline block hash.
    #[must_use]
    pub const fn hash(&self) -> B256 {
        self.hash
    }

    /// The checkpoint payload's encoding version.
    #[must_use]
    pub fn encoding_version(&self) -> &str {
        &self.encoding_version
    }
}

/// One baseline checkpoint row: its [`CheckpointMetadata`] and its versioned
/// payload (ADR-111 D5).
///
/// Metadata and payload share one row. The payload's bytes are the checkpoint
/// codec's (`sync::continuous::checkpoint`): the relational snapshot a recovery
/// base restores from, not an identity this value parses.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CheckpointRecord {
    metadata: CheckpointMetadata,
    payload: String,
}

impl CheckpointRecord {
    /// The checkpoint row these facts state.
    ///
    /// # Errors
    ///
    /// [`EvidenceError::EmptyEncoding`] for an empty payload.
    pub fn new(
        metadata: CheckpointMetadata,
        payload: impl Into<String>,
    ) -> Result<Self, EvidenceError> {
        Ok(Self {
            metadata,
            payload: require_nonempty("checkpoint_payload", payload.into())?,
        })
    }

    /// The checkpoint one stored row states.
    ///
    /// # Errors
    ///
    /// As [`CheckpointMetadata::from_columns`], plus
    /// [`EvidenceError::EmptyEncoding`] for an empty payload.
    pub fn from_columns(
        market_id: i64,
        height: i64,
        hash: &str,
        encoding_version: &str,
        payload: &str,
    ) -> Result<Self, EvidenceError> {
        Self::new(
            CheckpointMetadata::from_columns(market_id, height, hash, encoding_version)?,
            payload,
        )
    }

    /// The checkpoint's anchor and encoding version.
    #[must_use]
    pub const fn metadata(&self) -> &CheckpointMetadata {
        &self.metadata
    }

    /// The checkpoint's encoded payload.
    #[must_use]
    pub fn payload(&self) -> &str {
        &self.payload
    }

    /// This checkpoint's stored
    /// `(market_id, block_number, block_hash, encoding_version,
    /// checkpoint_payload)` columns.
    #[must_use]
    pub fn to_columns(&self) -> (i64, i64, String, String, String) {
        (
            self.metadata.market_id,
            self.metadata.height,
            encode_hash(self.metadata.hash),
            self.metadata.encoding_version.clone(),
            self.payload.clone(),
        )
    }
}

/// One continuous chunk's evidence: the frame it appends, its canonical deltas in
/// caller order, the optional baseline checkpoint it captures, and the canonical
/// observation its run status records (ADR-111 D5, ADR-112 D7).
///
/// The value refuses its own disagreements: the frame extends the branch cursor
/// the chunk observed, a checkpoint sits at the frame's terminal block, and no
/// part names another market. Whether that position still is the market's is the
/// commit's question, not this value's: it reads the branch cursor and the
/// numeric mirror inside the transaction that writes this evidence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContinuousChunkEvidence {
    observed: BranchCursor,
    frame: BlockFrame,
    deltas: Vec<CanonicalDeltaEncoding>,
    checkpoint: Option<CheckpointRecord>,
    observation: Observation,
}

impl ContinuousChunkEvidence {
    /// The evidence for one block, prepared against the branch cursor the chunk
    /// observed.
    ///
    /// The deltas keep the caller's order: the commit is what numbers them, so a
    /// gap is not a state a caller can ask for.
    ///
    /// # Errors
    ///
    /// [`EvidenceError::NotFinalized`] when the observation carries no finalized
    /// watermark, [`EvidenceError::MarketDisagreement`] when the frame, the
    /// cursor, or the checkpoint names another market,
    /// [`EvidenceError::ParentDisagreement`] when the frame does not extend the
    /// observed cursor, and [`EvidenceError::CheckpointDisagreement`] when the
    /// checkpoint is not the frame's terminal block.
    pub fn new(
        observed: BranchCursor,
        frame: BlockFrame,
        deltas: Vec<CanonicalDeltaEncoding>,
        checkpoint: Option<CheckpointRecord>,
        observation: Observation,
    ) -> Result<Self, EvidenceError> {
        if observation.finalized().is_none() {
            return Err(EvidenceError::NotFinalized);
        }
        let market = frame.market_id();
        if observed.market_id() != market {
            return Err(EvidenceError::MarketDisagreement {
                market,
                stated: observed.market_id(),
            });
        }
        if frame.parent_height() != observed.height() || frame.parent_hash() != observed.hash() {
            return Err(EvidenceError::ParentDisagreement {
                observed_height: observed.height(),
                observed_hash: observed.hash(),
                parent_height: frame.parent_height(),
                parent_hash: frame.parent_hash(),
            });
        }
        if let Some(record) = checkpoint.as_ref() {
            let metadata = record.metadata();
            if metadata.market_id() != market {
                return Err(EvidenceError::MarketDisagreement {
                    market,
                    stated: metadata.market_id(),
                });
            }
            if metadata.height() != frame.terminal().number()
                || metadata.hash() != frame.terminal().hash()
            {
                return Err(EvidenceError::CheckpointDisagreement {
                    checkpoint_height: metadata.height(),
                    checkpoint_hash: metadata.hash(),
                    terminal_height: frame.terminal().number(),
                    terminal_hash: frame.terminal().hash(),
                });
            }
        }
        Ok(Self {
            observed,
            frame,
            deltas,
            checkpoint,
            observation,
        })
    }

    /// The branch cursor the chunk was prepared against.
    #[must_use]
    pub const fn observed(&self) -> BranchCursor {
        self.observed
    }

    /// The one frame this chunk appends.
    #[must_use]
    pub const fn frame(&self) -> BlockFrame {
        self.frame
    }

    /// The chunk's canonical deltas, in caller order.
    #[must_use]
    pub fn deltas(&self) -> &[CanonicalDeltaEncoding] {
        &self.deltas
    }

    /// The optional baseline checkpoint captured at this frame's terminal block.
    #[must_use]
    pub const fn checkpoint(&self) -> Option<&CheckpointRecord> {
        self.checkpoint.as_ref()
    }

    /// The canonical observation the run status records.
    #[must_use]
    pub const fn observation(&self) -> Observation {
        self.observation
    }
}
