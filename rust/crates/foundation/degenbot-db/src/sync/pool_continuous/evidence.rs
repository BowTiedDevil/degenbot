//! The pool family's follow-phase evidence: what a chunk above the finalized
//! watermark retains, and what a rewind restores (ADR-111 D2/D5/D6, Q11).
//!
//! Three relations, the pool analogue of the Aave market's continuous evidence:
//! a FRAME per followed block (its terminal and parent anchors), the frame's
//! canonical DELTAS, and periodic CHECKPOINTS. The pool family's delta encoding is
//! its own: a delta is one pool's ABSOLUTE post-state at the frame's block — the
//! tick rows and the last-event stamp the chunk's apply wrote — so a rewind
//! reconstructs a pool from the newest retained frame that named it, and no
//! inverse protocol arithmetic exists anywhere in the recovery (ADR-105 D9, D11).
//!
//! Every value here is typed. A stored payload is decoded through its stated
//! version, and a version this binary does not know refuses instead of being read
//! under assumptions it cannot prove.

use std::collections::BTreeMap;

use alloy::primitives::Address;
use degenbot_core::canonical_head::ChainAnchor;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// The delta encoding this family writes: one pool's absolute post-state.
pub const POOL_DELTA_ENCODING_VERSION: &str = "pool.canonical-delta/v1";

/// The checkpoint encoding this family writes: every pool of one exchange at one
/// block, through the same snapshot encoding the deltas use.
pub const POOL_CHECKPOINT_ENCODING_VERSION: &str = "pool.checkpoint/v1";

/// One pool a chunk touched, named by the identity its own family is keyed by.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum TouchedPool {
    /// A `pools` row, by the address the chunk's own upserts and events used.
    Pool {
        /// The pool address the chunk names.
        address: Address,
    },
    /// A `managed_pools` row, by the `PoolManager`-scoped pool hash.
    ManagedPool {
        /// The pool hash the chunk names.
        pool_hash: String,
    },
}

/// The evidence one follow-phase chunk commits beside its relational apply.
///
/// The anchor is the chunk's terminal block: the frame's identity. The touched set
/// names every pool whose state the chunk's events moved, so the frame's deltas are
/// exactly those pools' post-states.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolFollowEvidence {
    exchange_id: i64,
    anchor: ChainAnchor,
    touched: Vec<TouchedPool>,
}

impl PoolFollowEvidence {
    /// The evidence one exchange's chunk states: its terminal anchor and the pools
    /// it moved.
    #[must_use]
    pub const fn new(exchange_id: i64, anchor: ChainAnchor, touched: Vec<TouchedPool>) -> Self {
        Self {
            exchange_id,
            anchor,
            touched,
        }
    }

    /// The `exchanges.id` the frame belongs to.
    #[must_use]
    pub const fn exchange_id(&self) -> i64 {
        self.exchange_id
    }

    /// The chunk's terminal block, hash, and parent.
    #[must_use]
    pub const fn anchor(&self) -> ChainAnchor {
        self.anchor
    }

    /// The pools the chunk moved.
    #[must_use]
    pub fn touched(&self) -> &[TouchedPool] {
        &self.touched
    }
}

/// One pool's durable identity inside the evidence relations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PoolSubject {
    /// A `pools` row (`liquidity_positions` holds its map).
    Pool {
        /// The `pools.id`.
        id: i64,
    },
    /// A `managed_pools` row (`managed_pool_liquidity_positions` holds its map).
    ManagedPool {
        /// The `managed_pools.id`.
        id: i64,
    },
}

impl PoolSubject {
    /// The subject's own id.
    #[must_use]
    pub const fn id(self) -> i64 {
        match self {
            Self::Pool { id } | Self::ManagedPool { id } => id,
        }
    }
}

/// One tick row of a pool's map, in the column types the schema stores.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoolTickRow {
    tick: i64,
    liquidity_net: String,
    liquidity_gross: String,
}

impl PoolTickRow {
    /// The row `liquidity_positions` (or its managed twin) holds.
    #[must_use]
    pub fn new(tick: i64, liquidity_net: String, liquidity_gross: String) -> Self {
        Self {
            tick,
            liquidity_net,
            liquidity_gross,
        }
    }

    /// The tick the row sits at.
    #[must_use]
    pub const fn tick(&self) -> i64 {
        self.tick
    }

    /// The row's net liquidity, as stored.
    #[must_use]
    pub fn liquidity_net(&self) -> &str {
        &self.liquidity_net
    }

    /// The row's gross liquidity, as stored.
    #[must_use]
    pub fn liquidity_gross(&self) -> &str {
        &self.liquidity_gross
    }
}

/// The last-event stamp a family table carries: last-event state, never a resume
/// cursor (ADR-111 D3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoolStamp {
    block: i64,
    log_index: Option<i64>,
}

impl PoolStamp {
    /// The stamp `block`/`log_index` states.
    #[must_use]
    pub const fn new(block: i64, log_index: Option<i64>) -> Self {
        Self { block, log_index }
    }

    /// The block the stamp names.
    #[must_use]
    pub const fn block(self) -> i64 {
        self.block
    }

    /// The log index the stamp names, when the table held one.
    #[must_use]
    pub const fn log_index(self) -> Option<i64> {
        self.log_index
    }
}

/// One pool's absolute post-state at a frame's block: what a chunk's delta states
/// and what a rewind restores.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoolStateSnapshot {
    subject: PoolSubject,
    stamp: Option<PoolStamp>,
    ticks: Vec<PoolTickRow>,
}

impl PoolStateSnapshot {
    /// The state `subject` held at the block the frame names.
    #[must_use]
    pub const fn new(
        subject: PoolSubject,
        stamp: Option<PoolStamp>,
        ticks: Vec<PoolTickRow>,
    ) -> Self {
        Self {
            subject,
            stamp,
            ticks,
        }
    }

    /// The pool this state belongs to.
    #[must_use]
    pub const fn subject(&self) -> PoolSubject {
        self.subject
    }

    /// The last-event stamp the state was captured under.
    #[must_use]
    pub const fn stamp(&self) -> Option<PoolStamp> {
        self.stamp
    }

    /// The pool's tick rows, in tick order.
    #[must_use]
    pub fn ticks(&self) -> &[PoolTickRow] {
        &self.ticks
    }
}

/// Why a stored payload cannot be read as this family's evidence.
#[derive(Debug, Error)]
pub enum PoolEvidenceError {
    /// The encoding is not one this binary writes or reads.
    #[error("pool evidence encoding {version} is not supported")]
    UnknownVersion {
        /// The version the stored row states.
        version: String,
    },
    /// The payload does not decode as its stated version.
    #[error("pool evidence payload: {0}")]
    Decode(#[from] serde_json::Error),
}

/// The one snapshot set a rewind builds: the newest state per subject.
pub type PoolStateSet = BTreeMap<PoolSubject, PoolStateSnapshot>;

/// One frame's delta encoding: the pool's absolute post-state.
#[must_use]
pub fn encode_snapshot(snapshot: &PoolStateSnapshot) -> String {
    serde_json::to_string(snapshot).unwrap_or_default()
}

/// The delta a frame's row states.
///
/// # Errors
///
/// [`PoolEvidenceError::UnknownVersion`] for a version this binary does not read,
/// and [`PoolEvidenceError::Decode`] for a payload its version cannot parse.
pub fn decode_snapshot(
    version: &str,
    payload: &str,
) -> Result<PoolStateSnapshot, PoolEvidenceError> {
    if version != POOL_DELTA_ENCODING_VERSION {
        return Err(PoolEvidenceError::UnknownVersion {
            version: version.to_string(),
        });
    }
    Ok(serde_json::from_str(payload)?)
}

/// One checkpoint's payload: every pool of the exchange, in subject order.
#[must_use]
pub fn encode_checkpoint(state: &[PoolStateSnapshot]) -> String {
    serde_json::to_string(state).unwrap_or_default()
}

/// The state a checkpoint's row restores.
///
/// # Errors
///
/// [`PoolEvidenceError::UnknownVersion`] for a version this binary does not read,
/// and [`PoolEvidenceError::Decode`] for a payload its version cannot parse.
pub fn decode_checkpoint(
    version: &str,
    payload: &str,
) -> Result<Vec<PoolStateSnapshot>, PoolEvidenceError> {
    if version != POOL_CHECKPOINT_ENCODING_VERSION {
        return Err(PoolEvidenceError::UnknownVersion {
            version: version.to_string(),
        });
    }
    Ok(serde_json::from_str(payload)?)
}

/// The delta encoding this family writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PoolDeltaEncoding;

impl PoolDeltaEncoding {
    /// The version every delta this binary writes states.
    pub const VERSION: &'static str = POOL_DELTA_ENCODING_VERSION;
}

/// The checkpoint encoding this family writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PoolCheckpointEncoding;

impl PoolCheckpointEncoding {
    /// The version every checkpoint this binary writes states.
    pub const VERSION: &'static str = POOL_CHECKPOINT_ENCODING_VERSION;
}
