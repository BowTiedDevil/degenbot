//! The Aave continuous-recovery apply: decode every retained delta, restore the
//! recovery base, and replay the span through the chunk's existing relational
//! writer (ADR-105 D7, ADR-111 D5/D6).
//!
//! The database owns the transaction, the fence, the evidence, and the recovered
//! cursor; this module owns decode and apply, and it reaches relational state
//! only through the [`ContinuousRecoveryApply`] the recovery writer mints — the
//! same typed surface a block commit hands the chunk apply. No raw connection,
//! no inverse protocol arithmetic, and no chain read participate.
//!
//! Decode is deliberately a separate phase. Every retained delta is reconstructed
//! and re-encoded before the base is restored, so a malformed generation, source,
//! market, or version refuses before the first relational write — the whole
//! recovery then rolls back with the row set it began with.

use degenbot_db::sync::{CheckpointError, ContinuousRecoveryApply, RecoveryRefusal, StopReason};
use degenbot_db::DbError;

use super::apply::{apply_canonical_deltas, CanonicalDeltaWriteReport};
use super::substrate::ChunkSubstrate;
use crate::projection::{CanonicalDelta, ContinuousDeltaRow, ProjectionError};

#[cfg(test)]
mod tests;

/// Why a continuous recovery apply refused.
#[derive(Debug, thiserror::Error)]
pub enum RecoveryApplyError {
    /// A retained encoding is not the delta its frame states: a malformed
    /// position, generation, market, or version.
    #[error(transparent)]
    Decode(#[from] ProjectionError),
    /// The recovery base payload is not this codec's document or cannot be
    /// restored.
    #[error(transparent)]
    Restore(#[from] CheckpointError),
    /// A replayed delta could not be applied to its relational rows.
    #[error(transparent)]
    Apply(#[from] DbError),
}

impl RecoveryRefusal for RecoveryApplyError {
    /// The terminal class this apply refusal states: a relational write the
    /// database refused is whatever class that refusal owns, while a retained
    /// encoding or a checkpoint payload the codec cannot decode re-reads the same
    /// wrong rows on a retry, so it is a structural `InternalFailure`.
    fn stop_reason(&self) -> StopReason {
        match self {
            Self::Apply(error) => error.stop_reason(),
            Self::Decode(_) | Self::Restore(_) => StopReason::InternalFailure,
        }
    }
}

/// What one recovery replay applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RecoveryApplyReport {
    frames: usize,
    deltas: usize,
    writes: CanonicalDeltaWriteReport,
}

impl RecoveryApplyReport {
    /// The retained frames the replay walked, empty frames included.
    #[must_use]
    pub const fn frames(&self) -> usize {
        self.frames
    }

    /// The retained deltas the replay applied.
    #[must_use]
    pub const fn deltas(&self) -> usize {
        self.deltas
    }

    /// The per-effect apply counts.
    #[must_use]
    pub const fn writes(&self) -> CanonicalDeltaWriteReport {
        self.writes
    }
}

/// Decode every retained delta of a recovery plan, then restore the base and
/// replay the span in exact frame and sequence order.
///
/// # Errors
///
/// [`RecoveryApplyError::Decode`] for a retained encoding that is not the delta
/// its frame states (before any write), [`RecoveryApplyError::Restore`] for a
/// checkpoint payload that cannot be restored, and [`RecoveryApplyError::Apply`]
/// for a relational write refusal. The caller's transaction rolls the whole
/// recovery back.
pub fn apply_continuous_recovery(
    recovery: &ContinuousRecoveryApply<'_, '_>,
) -> Result<RecoveryApplyReport, RecoveryApplyError> {
    let market_id = recovery.market_id();
    let mut decoded: Vec<Vec<CanonicalDelta>> = Vec::with_capacity(recovery.frames().len());
    for frame in recovery.frames() {
        let terminal = frame.frame().terminal();
        let mut deltas = Vec::with_capacity(frame.deltas().len());
        for encoding in frame.deltas() {
            deltas.push(CanonicalDelta::decode_continuous(&ContinuousDeltaRow {
                market_id,
                frame: terminal,
                encoding_version: encoding.encoding_version(),
                encoding: encoding.delta_encoding(),
            })?);
        }
        decoded.push(deltas);
    }

    recovery.restore()?;

    let frames = decoded.len();
    let mut substrate =
        ChunkSubstrate::lazy(i64::try_from(recovery.chain_id()).unwrap_or(i64::MAX));
    let deltas: Vec<CanonicalDelta> = decoded.into_iter().flatten().collect();
    let writes = apply_canonical_deltas(recovery, &deltas, &mut substrate)?;
    substrate.flush_reserve_data_updates(recovery)?;
    Ok(RecoveryApplyReport {
        frames,
        deltas: deltas.len(),
        writes,
    })
}
