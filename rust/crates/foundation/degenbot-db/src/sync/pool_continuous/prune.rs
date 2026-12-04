//! The pool family's reaper: retain what a bounded recovery needs and retire the
//! rest at the observed finalized watermark (ADR-111 D6).
//!
//! The recovery base is the newest retained checkpoint at or below the watermark.
//! Everything at or below it is proved by that checkpoint, so the frames there are
//! redundant and the checkpoint itself is the one a rewind folds the retained frames
//! onto. A checkpoint above the watermark is never a rewind target — a branch change
//! that deep needs the reset door — so the reaper does not keep one.

use rusqlite::Connection;

use crate::error::DbError;
use crate::sync::stopping::FinalizedWatermark;

use super::store;

/// What one reap retained and retired.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PoolReapReport {
    exchange_id: i64,
    recovery_base: Option<u64>,
    removed_frames: usize,
    removed_checkpoints: usize,
    retained_frames: usize,
}

impl PoolReapReport {
    /// The exchange the reap ran for.
    #[must_use]
    pub const fn exchange_id(self) -> i64 {
        self.exchange_id
    }

    /// The recovery base the reap retained, when a checkpoint sat at or below the
    /// watermark.
    #[must_use]
    pub const fn recovery_base(self) -> Option<u64> {
        self.recovery_base
    }

    /// The frames and their deltas the reap retired.
    #[must_use]
    pub const fn removed_frames(self) -> usize {
        self.removed_frames
    }

    /// The checkpoints the reap retired.
    #[must_use]
    pub const fn removed_checkpoints(self) -> usize {
        self.removed_checkpoints
    }

    /// The frames the exchange retains above its recovery base.
    #[must_use]
    pub const fn retained_frames(self) -> usize {
        self.retained_frames
    }
}

/// Retain one exchange's recovery base and the frames above it, and retire
/// everything older.
///
/// # Errors
///
/// [`DbError`] when a read or a delete fails.
pub fn reap_pool_evidence(
    conn: &Connection,
    exchange_id: i64,
    watermark: FinalizedWatermark,
) -> Result<PoolReapReport, DbError> {
    let retained = store::retained(conn, exchange_id)?;
    let base = retained
        .checkpoints
        .iter()
        .filter(|checkpoint| checkpoint.height <= watermark.number())
        .max_by_key(|checkpoint| checkpoint.height)
        .map(|checkpoint| checkpoint.height);
    let Some(base) = base else {
        return Ok(PoolReapReport {
            exchange_id,
            recovery_base: None,
            removed_frames: 0,
            removed_checkpoints: 0,
            retained_frames: retained.frames.len(),
        });
    };
    let removed_frames = store::delete_frames_at_or_below(conn, exchange_id, base)?;
    let removed_checkpoints = store::delete_checkpoints_but(conn, exchange_id, base)?;
    Ok(PoolReapReport {
        exchange_id,
        recovery_base: Some(base),
        removed_frames,
        removed_checkpoints,
        retained_frames: retained
            .frames
            .iter()
            .filter(|frame| frame.height > base)
            .count(),
    })
}
