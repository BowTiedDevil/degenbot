//! The pool family's rewind: reconstruct the relational state at a surviving anchor
//! from the retained evidence, drop the abandoned branch, and leave the exchange
//! ready to replay the replacement branch (ADR-111 D2/D6, Q11).
//!
//! Reconstruction is a fold over evidence, never an inverse protocol arithmetic:
//! the baseline checkpoint states every pool of the exchange at or below the anchor,
//! and each retained frame above it states the absolute post-state of the pools its
//! chunk moved, so the newest statement of a pool wins. A pool the reconstruction
//! never names was created on the abandoned branch, and `apply` deletes it rather
//! than leaving a phantom in the map.
//!
//! The plan is typed and answerable before anything is written: a refusal states the
//! reset door, and a plan states exactly which subjects it restores, which it
//! abandons, and how many frames it removes.

use degenbot_core::canonical_head::ChainAnchor;
use rusqlite::Connection;
use thiserror::Error;

use crate::error::DbError;
use crate::sync::lifecycle::{CursorOrigin, StopReason};
use crate::sync::stopping::FinalizedWatermark;

use super::evidence::{PoolStateSet, PoolStateSnapshot, PoolSubject};
use super::store::{self, ExchangeAnchor};

/// The deepest retained anchor the chain still serves: the position a rewind
/// restores, resolved by the caller's own canonical comparison.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SurvivingAnchor(ChainAnchor);

impl SurvivingAnchor {
    /// The anchor the caller proved still canonical.
    #[must_use]
    pub const fn new(anchor: ChainAnchor) -> Self {
        Self(anchor)
    }

    /// The exact anchor.
    #[must_use]
    pub const fn anchor(self) -> ChainAnchor {
        self.0
    }
}

/// Why an exchange's retained evidence cannot restore a common ancestor.
#[derive(Debug, Error)]
pub enum PoolRecoveryRefusal {
    /// The exchange holds no hash-bearing continuous anchor. Nothing here can prove
    /// lineage from a numeric marker alone, so the rewind refuses before any write; the
    /// stop reason such an origin records is decided by
    /// [`Self::stop_reason`], because a `Forward` claim is adopted at startup and never
    /// by a reset.
    #[error("the exchange holds no continuous anchor (origin {origin:?})")]
    NoAnchor {
        /// The origin the exchange row holds.
        origin: CursorOrigin,
    },
    /// The surviving anchor sits above the exchange's own cursor.
    #[error("anchor {anchor} sits above the cursor at {cursor}")]
    AboveCursor {
        /// The anchor the caller named.
        anchor: u64,
        /// The exchange's committed height.
        cursor: u64,
    },
    /// The anchor belongs to another chain than the exchange's.
    #[error("anchor chain {anchor_chain} is not the exchange's chain {exchange_chain}")]
    WrongChain {
        /// The chain the anchor names.
        anchor_chain: u64,
        /// The chain the exchange trades on.
        exchange_chain: i64,
    },
    /// The anchor sits below the finalized watermark: a branch change that deep has
    /// no bounded recovery and belongs to the reset door (ADR-111 D6).
    #[error("anchor {anchor} sits below the finalized watermark {watermark}")]
    BelowWatermark {
        /// The anchor the caller named.
        anchor: u64,
        /// The observed finalized watermark.
        watermark: u64,
    },
    /// No retained checkpoint sits at or below the anchor, so there is no baseline
    /// to fold the retained frames onto.
    #[error("no retained checkpoint sits at or below anchor {anchor}")]
    NoCheckpoint {
        /// The anchor the caller named.
        anchor: u64,
    },
    /// A retained evidence row does not decode.
    #[error("retained pool evidence: {0}")]
    Decode(String),
    /// The database refused a read.
    #[error(transparent)]
    Db(#[from] DbError),
}

impl PoolRecoveryRefusal {
    /// The stop reason the run records for this refusal: a state no evidence can
    /// restore belongs to the reset door, an ordinary database failure is the violated
    /// invariant it is, and a `Forward` claim that reaches a rewind is a startup
    /// classification the run skipped — that origin is adopted, never reset (ADR-111
    /// D7), so the reset door stays reserved for the origins no check can adopt.
    #[must_use]
    pub const fn stop_reason(&self) -> StopReason {
        match self {
            Self::Decode(_) | Self::Db(_) => StopReason::InternalFailure,
            Self::NoAnchor { origin } => match origin {
                CursorOrigin::Forward => StopReason::InternalFailure,
                CursorOrigin::ColdBoot | CursorOrigin::Continuous | CursorOrigin::Unknown => {
                    StopReason::ResetRequired
                }
            },
            Self::AboveCursor { .. }
            | Self::WrongChain { .. }
            | Self::BelowWatermark { .. }
            | Self::NoCheckpoint { .. } => StopReason::ResetRequired,
        }
    }
}

/// What one rewind will do, decided before it writes anything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolRecoveryPlan {
    exchange_id: i64,
    chain_id: i64,
    anchor: ChainAnchor,
    restore: Vec<PoolStateSnapshot>,
    abandoned: Vec<PoolSubject>,
    replayed_frames: usize,
    removed_frames: usize,
    removed_checkpoints: usize,
}

impl PoolRecoveryPlan {
    /// The exchange this rewind repairs.
    #[must_use]
    pub const fn exchange_id(&self) -> i64 {
        self.exchange_id
    }

    /// The chain the exchange trades on.
    #[must_use]
    pub const fn chain_id(&self) -> i64 {
        self.chain_id
    }

    /// The surviving anchor the rewind restores.
    #[must_use]
    pub const fn anchor(&self) -> ChainAnchor {
        self.anchor
    }

    /// The states the rewind writes, in subject order.
    #[must_use]
    pub fn restore(&self) -> &[PoolStateSnapshot] {
        &self.restore
    }

    /// The subjects the abandoned branch created.
    #[must_use]
    pub fn abandoned(&self) -> &[PoolSubject] {
        &self.abandoned
    }

    /// The retained frames folded into the reconstruction.
    #[must_use]
    pub const fn replayed_frames(&self) -> usize {
        self.replayed_frames
    }

    /// The abandoned branch's frames the rewind removes.
    #[must_use]
    pub const fn removed_frames(&self) -> usize {
        self.removed_frames
    }

    /// The checkpoints the rewind removes.
    #[must_use]
    pub const fn removed_checkpoints(&self) -> usize {
        self.removed_checkpoints
    }
}

/// What one rewind did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PoolRecoveryReport {
    exchange_id: i64,
    anchor: ChainAnchor,
    restored: usize,
    abandoned: usize,
    replayed_frames: usize,
    removed_frames: usize,
    removed_checkpoints: usize,
}

impl PoolRecoveryReport {
    /// The exchange the rewind repaired.
    #[must_use]
    pub const fn exchange_id(self) -> i64 {
        self.exchange_id
    }

    /// The anchor the exchange's cursor now states.
    #[must_use]
    pub const fn anchor(self) -> ChainAnchor {
        self.anchor
    }

    /// The subjects the rewind restored.
    #[must_use]
    pub const fn restored(self) -> usize {
        self.restored
    }

    /// The subjects the rewind deleted as abandoned creations.
    #[must_use]
    pub const fn abandoned(self) -> usize {
        self.abandoned
    }

    /// The retained frames folded into the reconstruction.
    #[must_use]
    pub const fn replayed_frames(self) -> usize {
        self.replayed_frames
    }

    /// The abandoned branch's frames the rewind removed.
    #[must_use]
    pub const fn removed_frames(self) -> usize {
        self.removed_frames
    }

    /// The checkpoints the rewind removed.
    #[must_use]
    pub const fn removed_checkpoints(self) -> usize {
        self.removed_checkpoints
    }
}

/// Decide the rewind one exchange owes: the state at `surviving` folded from the
/// retained evidence, the abandoned branch it removes, and the cursor it states.
///
/// # Errors
///
/// [`PoolRecoveryRefusal`] for a projection the retained evidence cannot restore.
pub fn plan_pool_recovery(
    conn: &Connection,
    exchange_id: i64,
    surviving: SurvivingAnchor,
    watermark: FinalizedWatermark,
) -> Result<PoolRecoveryPlan, PoolRecoveryRefusal> {
    let Some(exchange) = store::read_exchange(conn, exchange_id)? else {
        return Err(PoolRecoveryRefusal::NoAnchor {
            origin: CursorOrigin::Unknown,
        });
    };
    let anchor = surviving.anchor();
    let ExchangeAnchor {
        chain_id,
        height,
        hash,
        origin,
    } = &exchange;
    if *origin != CursorOrigin::Continuous || hash.is_none() {
        return Err(PoolRecoveryRefusal::NoAnchor { origin: *origin });
    }
    let cursor = height.ok_or(PoolRecoveryRefusal::NoAnchor { origin: *origin })?;
    if anchor.number() > cursor {
        return Err(PoolRecoveryRefusal::AboveCursor {
            anchor: anchor.number(),
            cursor,
        });
    }
    if crate::integer_column::integer_column(anchor.chain_id()).ok() != Some(*chain_id) {
        return Err(PoolRecoveryRefusal::WrongChain {
            anchor_chain: anchor.chain_id(),
            exchange_chain: *chain_id,
        });
    }
    if anchor.number() < watermark.number() {
        return Err(PoolRecoveryRefusal::BelowWatermark {
            anchor: anchor.number(),
            watermark: watermark.number(),
        });
    }
    let retained = store::retained(conn, exchange_id)?;
    let base = retained
        .checkpoints
        .iter()
        .filter(|checkpoint| checkpoint.height <= anchor.number())
        .max_by_key(|checkpoint| checkpoint.height)
        .ok_or(PoolRecoveryRefusal::NoCheckpoint {
            anchor: anchor.number(),
        })?;
    let mut state: PoolStateSet = PoolStateSet::new();
    for snapshot in store::checkpoint_state(base)
        .map_err(|error| PoolRecoveryRefusal::Decode(error.to_string()))?
    {
        state.insert(snapshot.subject(), snapshot);
    }
    let mut replayed = 0_usize;
    for frame in retained
        .frames
        .iter()
        .filter(|frame| frame.height > base.height && frame.height <= anchor.number())
    {
        replayed += 1;
        if let Some(deltas) = retained.deltas.get(&frame.hash) {
            for snapshot in deltas {
                state.insert(snapshot.subject(), snapshot.clone());
            }
        }
    }
    let mut restore: Vec<PoolStateSnapshot> = state.values().cloned().collect();
    restore.sort_by_key(PoolStateSnapshot::subject);
    let abandoned: Vec<PoolSubject> = store::subjects_of_exchange(conn, exchange_id)?
        .into_iter()
        .filter(|subject| !state.contains_key(subject))
        .collect();
    let removed_frames = retained
        .frames
        .iter()
        .filter(|frame| frame.height > anchor.number())
        .count();
    Ok(PoolRecoveryPlan {
        exchange_id,
        chain_id: *chain_id,
        anchor,
        restore,
        abandoned,
        replayed_frames: replayed,
        removed_frames,
        removed_checkpoints: retained
            .checkpoints
            .iter()
            .filter(|checkpoint| checkpoint.height > anchor.number())
            .count(),
    })
}

/// Commit one rewind inside the caller's transaction: restore every reconstructed
/// subject, delete what the abandoned branch created, drop its frames and
/// checkpoints, and state the anchor's hash on the exchange row.
///
/// # Errors
///
/// [`DbError`] when a write fails; the caller's transaction rolls the whole rewind
/// back.
pub fn apply_pool_recovery(
    conn: &Connection,
    plan: PoolRecoveryPlan,
) -> Result<PoolRecoveryReport, DbError> {
    let PoolRecoveryPlan {
        exchange_id,
        chain_id: _chain_id,
        anchor,
        restore,
        abandoned,
        replayed_frames,
        removed_frames,
        removed_checkpoints,
    } = plan;
    for snapshot in &restore {
        store::restore_snapshot(conn, snapshot)?;
    }
    for subject in &abandoned {
        store::delete_subject(conn, *subject)?;
    }
    store::delete_frames_above(conn, exchange_id, anchor.number())?;
    store::delete_checkpoints_above(conn, exchange_id, anchor.number())?;
    store::write_exchange_anchor(
        conn,
        exchange_id,
        anchor.number(),
        &anchor.hash().to_string(),
    )?;
    Ok(PoolRecoveryReport {
        exchange_id,
        anchor,
        restored: restore.len(),
        abandoned: abandoned.len(),
        replayed_frames,
        removed_frames,
        removed_checkpoints,
    })
}
