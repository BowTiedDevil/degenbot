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
//!
//! After the restore, the substrate seeds the restored market families over the
//! recovery apply transaction (the recovered rows are the preparation source in
//! the absence of a separate preparation window). Each retained frame is one
//! block chunk: its deltas apply through the shared chunk helper and its
//! zero-balance rows clean once per frame, so a later frame's recreation always
//! sees the deleted natural key.

use degenbot_db::sync::{CheckpointError, ContinuousRecoveryApply, RecoveryRefusal, StopReason};
use degenbot_db::DbError;

use super::apply::CanonicalDeltaWriteReport;
use super::process::{apply_chunk_delta_batch, cleanup_zero_balances};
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
    ///
    /// A delta that states another encoding version is the one exception: its
    /// ids predate the identity-evidence vocabulary and cannot name one logical
    /// row, so no retry replays it and the run takes the typed reset outcome.
    fn stop_reason(&self) -> StopReason {
        match self {
            Self::Apply(error) => error.stop_reason(),
            Self::Decode(ProjectionError::DeltaEncodingVersion { .. }) => StopReason::ResetRequired,
            Self::Decode(_) | Self::Restore(_) => StopReason::InternalFailure,
        }
    }
}

/// What one recovery replay applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RecoveryApplyReport {
    frames: usize,
    creations: usize,
    deltas: usize,
    writes: CanonicalDeltaWriteReport,
}

impl RecoveryApplyReport {
    /// The retained frames the replay walked, empty frames included.
    #[must_use]
    pub const fn frames(&self) -> usize {
        self.frames
    }

    /// The identity creations the replay recreated.
    #[must_use]
    pub const fn creations(&self) -> usize {
        self.creations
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
    let mut creations = 0_usize;
    let mut replayed_deltas = 0_usize;
    let mut writes = CanonicalDeltaWriteReport::default();
    let recovery_chain = i64::try_from(recovery.chain_id()).map_err(|_| {
        DbError::Decode(format!(
            "recovery chain id {} does not fit the signed 64-bit column",
            recovery.chain_id()
        ))
    })?;
    // Recovery has no separate preparation window: the restored snapshot is the
    // starting market state, and the recovery apply transaction is the
    // preparation-capable surface its substrate seeds from. Re-seeding after a
    // frame's identity creations keeps assets recreated before their deltas
    // visible to the revision overlay.
    let mut substrate = ChunkSubstrate::lazy(recovery_chain);
    substrate.load_market_families(&**recovery, market_id, recovery_chain)?;
    for (frame, deltas) in recovery.frames().iter().zip(decoded) {
        for creation in frame.creations() {
            recovery.replay_identity_creation(creation)?;
            creations = creations.saturating_add(1);
        }
        if !frame.creations().is_empty() {
            substrate.load_market_families(&**recovery, market_id, recovery_chain)?;
        }
        replayed_deltas = replayed_deltas.saturating_add(deltas.len());
        writes.add(apply_chunk_delta_batch(recovery, &deltas, &mut substrate)?);
        // Each retained frame is one block chunk, so the shared chunk cleanup
        // runs once per frame: a zeroed position from this frame must be
        // deleted before a later frame recreates the same logical position (the
        // recreated identity is a NEW row). One cleanup for the whole recovery
        // span would leave the dead row's natural key occupied for the later
        // frame's recreation.
        cleanup_zero_balances(recovery, market_id)?;
    }
    Ok(RecoveryApplyReport {
        frames,
        creations,
        deltas: replayed_deltas,
        writes,
    })
}
