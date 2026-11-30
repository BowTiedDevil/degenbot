//! The atomic recovery-evidence reaper (ADR-111 D6).
//!
//! A continuous market retains only what proves its branch: the recovery base —
//! the newest checkpoint at or below the observed finalized watermark — the newest
//! checkpoint overall, every frame and delta strictly after the base, and nothing
//! older. This module is that bound, and it is deliberately the whole bound: it
//! reads, decides, deletes, and re-reads inside ONE caller-owned transaction, so
//! the commit that advances a block and the prune that bounds its history are the
//! same commit, and a refusal anywhere is a rollback of the whole prune.
//!
//! The order is the guarantee:
//!
//! 1. the recovery base is selected from the store, not from the newest checkpoint
//!    the cursor admits, so a newer unfinalized checkpoint retained beside it
//!    cannot stand in for it;
//! 2. coverage is proved from that exact base through the branch cursor before a
//!    single row is deleted, so any coverage disagreement prunes nothing;
//! 3. the base's and the newest checkpoint's exact identities are retained while
//!    every older checkpoint, frame, and delta is removed;
//! 4. the pruned chain is proved again from the retained base, and the retained
//!    checkpoints, frames, and deltas are re-read, so a prune cannot commit
//!    evidence that does not cover the branch.
//!
//! No statement here is a transaction boundary, an RPC, or a global anchor
//! rewrite: the identities are inline, and the surrounding transaction is the
//! caller's to commit or roll back.
#![cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "the per-commit reaper invocation is M2.4b's wiring"
    )
)]

use rusqlite::{named_params, params, Connection, OptionalExtension};
use thiserror::Error;

use super::coverage::{
    column, decode_anchor, height_of, hex, select_base, select_newest, validate_chain_from,
    validate_checkpoint_on_branch, CheckpointAnchor, CoverageError,
};
use super::writer::read_branch_cursor;
use super::BranchCursor;
use crate::sync::error::SyncError;

#[cfg(test)]
mod tests;

const DELETE_DELTAS: &str = "\
DELETE FROM aave_v3_continuous_deltas \
WHERE market_id = :market \
  AND frame_hash NOT IN ( \
      SELECT block_hash FROM aave_v3_continuous_frames \
      WHERE market_id = :market AND block_number > :base_height)";

const DELETE_FRAMES: &str = "\
DELETE FROM aave_v3_continuous_frames \
WHERE market_id = :market AND block_number <= :base_height";

const DELETE_CHECKPOINTS: &str = "\
DELETE FROM aave_v3_continuous_checkpoints \
WHERE market_id = :market \
  AND NOT (block_number = :base_height AND block_hash = :base_hash) \
  AND NOT (block_number = :newest_height AND block_hash = :newest_hash)";

const RETAINED_FRAMES: &str = "SELECT COUNT(*) FROM aave_v3_continuous_frames WHERE market_id = ?1";

const RETAINED_DELTAS: &str = "\
SELECT COUNT(*), COALESCE(SUM(length(encoding_version) + length(delta_encoding)), 0) \
FROM aave_v3_continuous_deltas WHERE market_id = ?1";

const RETAINED_CHECKPOINT_BYTES: &str = "\
SELECT COALESCE(SUM(length(encoding_version) + length(checkpoint_payload)), 0) \
FROM aave_v3_continuous_checkpoints WHERE market_id = ?1";

const RETAINED_CHECKPOINTS: &str = "\
SELECT block_number, block_hash FROM aave_v3_continuous_checkpoints \
WHERE market_id = ?1 ORDER BY block_number DESC, block_hash ASC";

const STALE_FRAME: &str = "\
SELECT COALESCE(MIN(block_number), -1) FROM aave_v3_continuous_frames \
WHERE market_id = ?1 AND block_number <= ?2";

const ORPHAN_DELTA: &str = "\
SELECT frame_hash FROM aave_v3_continuous_deltas \
WHERE market_id = ?1 AND frame_hash NOT IN ( \
    SELECT block_hash FROM aave_v3_continuous_frames WHERE market_id = ?1) \
LIMIT 1";

/// Why a prune did not bound a market's evidence.
#[derive(Debug, Error)]
pub(crate) enum PruneError {
    /// The retained evidence did not cover the branch, so nothing was deleted.
    #[error(transparent)]
    Coverage(#[from] CoverageError),
    /// The evidence the prune left behind does not prove the branch.
    #[error(transparent)]
    Retained(#[from] RetainedDefect),
    /// The branch cursor, a delete, or a read failed; the caller's transaction
    /// is what makes that failure a rollback.
    #[error(transparent)]
    Sync(#[from] SyncError),
}

/// Why the evidence a prune left behind is not the evidence a recovery base needs.
#[derive(Debug, Error)]
pub(crate) enum RetainedDefect {
    /// The pruned chain no longer proves the branch from the retained base.
    #[error("the pruned evidence no longer proves the branch: {0}")]
    Coverage(CoverageError),
    /// A checkpoint outside the retained pair survived the prune.
    #[error("checkpoint {height} survived a prune that retains only {base} and {newest}")]
    StaleCheckpoint {
        /// The surviving checkpoint's block height.
        height: u64,
        /// The retained recovery base's height.
        base: u64,
        /// The retained newest checkpoint's height.
        newest: u64,
    },
    /// A checkpoint the prune must retain is gone.
    #[error("the retained checkpoint {height} {hash} is gone")]
    MissingCheckpoint {
        /// The missing checkpoint's block height.
        height: u64,
        /// The missing checkpoint's block hash.
        hash: String,
    },
    /// A frame at or below the recovery base survived the prune.
    #[error("frame {height} is at or below the recovery base {base}")]
    StaleFrame {
        /// The surviving frame's block height.
        height: u64,
        /// The retained recovery base's height.
        base: u64,
    },
    /// A delta whose frame the prune removed survived it.
    #[error("delta rows survive for the removed frame {frame}")]
    OrphanDelta {
        /// The removed frame's block hash.
        frame: String,
    },
}

/// What one prune did, or why it did nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PruneOutcome {
    /// No checkpoint at or below the finalized watermark is retained — or the
    /// market stores no branch cursor at all. The evidence is untouched and no
    /// rebaseline is taken.
    NoEligibleBase,
    /// The evidence was pruned to the recovery base.
    Pruned(PruneReport),
}

/// One committed prune's account: the identities it retained and the rows it
/// removed, so a caller can report and account for the bound it just applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PruneReport {
    base: CheckpointAnchor,
    newest: CheckpointAnchor,
    removed_checkpoints: u64,
    removed_frames: u64,
    removed_deltas: u64,
    retained_frames: u64,
    retained_deltas: u64,
    retained_bytes: u64,
}

impl PruneReport {
    /// The recovery base the prune retained.
    #[must_use]
    pub(crate) const fn base(self) -> CheckpointAnchor {
        self.base
    }

    /// The newest overall checkpoint the prune retained, which is the base itself
    /// when no newer checkpoint exists.
    #[must_use]
    pub(crate) const fn newest(self) -> CheckpointAnchor {
        self.newest
    }

    /// The checkpoint rows the prune removed.
    #[must_use]
    pub(crate) const fn removed_checkpoints(self) -> u64 {
        self.removed_checkpoints
    }

    /// The frame rows the prune removed.
    #[must_use]
    pub(crate) const fn removed_frames(self) -> u64 {
        self.removed_frames
    }

    /// The delta rows the prune removed.
    #[must_use]
    pub(crate) const fn removed_deltas(self) -> u64 {
        self.removed_deltas
    }

    /// The frame rows the prune kept.
    #[must_use]
    pub(crate) const fn retained_frames(self) -> u64 {
        self.retained_frames
    }

    /// The delta rows the prune kept.
    #[must_use]
    pub(crate) const fn retained_deltas(self) -> u64 {
        self.retained_deltas
    }

    /// The stored payload bytes the retained deltas and checkpoints hold.
    #[must_use]
    pub(crate) const fn retained_bytes(self) -> u64 {
        self.retained_bytes
    }
}

/// Bound one market's recovery evidence to its finalized watermark, inside the
/// caller's open transaction.
///
/// The caller supplies the observed finalized watermark and nothing else: the
/// branch cursor is read under the same transaction, and the base is selected at
/// or below the earlier of that watermark and the cursor. A market that stores no
/// branch cursor, or no checkpoint at or below that ceiling, is
/// [`PruneOutcome::NoEligibleBase`]: no row is deleted and no rebaseline is taken.
///
/// Nothing is deleted until the evidence proves the branch from that base and the
/// newest checkpoint the prune would retain states the same branch at its own
/// height. A delta no frame owns, a checkpoint above the branch, and a checkpoint
/// from another branch are refusals: malformed evidence is reported, never
/// cleaned up by the prune that bounds history.
///
/// # Errors
///
/// [`PruneError::Coverage`] when the evidence does not prove the branch
/// from the selected base, [`PruneError::Sync`] when the branch row, a
/// delete, or a read fails, and [`PruneError::Retained`] when the pruned
/// evidence no longer proves the branch. Every error leaves the caller's transaction to roll the whole
/// prune back.
pub(crate) fn prune_recovery_evidence(
    connection: &Connection,
    market_id: i64,
    finalized: u64,
) -> Result<PruneOutcome, PruneError> {
    let Some(branch) = read_branch_cursor(connection, market_id)? else {
        return Ok(PruneOutcome::NoEligibleBase);
    };
    let Some(base) = select_base(connection, market_id, finalized.min(branch.height()))? else {
        return Ok(PruneOutcome::NoEligibleBase);
    };
    validate_chain_from(connection, market_id, base, branch)?;
    let newest = select_newest(connection, market_id)?.unwrap_or(base);
    validate_checkpoint_on_branch(connection, market_id, newest, base, branch)?;
    let removed_deltas = remove(
        connection,
        DELETE_DELTAS,
        named_params! {
            ":market": market_id,
            ":base_height": column(base.height()),
        },
    )?;
    let removed_frames = remove(
        connection,
        DELETE_FRAMES,
        named_params! {
            ":market": market_id,
            ":base_height": column(base.height()),
        },
    )?;
    let removed_checkpoints = remove(
        connection,
        DELETE_CHECKPOINTS,
        named_params! {
            ":market": market_id,
            ":base_height": column(base.height()),
            ":base_hash": hex(base.hash()),
            ":newest_height": column(newest.height()),
            ":newest_hash": hex(newest.hash()),
        },
    )?;
    validate_retained(connection, market_id, branch, base, newest)?;
    let retained_frames = count(connection, market_id, RETAINED_FRAMES)?;
    let (retained_deltas, delta_bytes) = pair(connection, market_id, RETAINED_DELTAS)?;
    let checkpoint_bytes = count(connection, market_id, RETAINED_CHECKPOINT_BYTES)?;
    Ok(PruneOutcome::Pruned(PruneReport {
        base,
        newest,
        removed_checkpoints,
        removed_frames,
        removed_deltas,
        retained_frames: unsigned(retained_frames),
        retained_deltas: unsigned(retained_deltas),
        retained_bytes: unsigned(delta_bytes).saturating_add(unsigned(checkpoint_bytes)),
    }))
}

/// Prove the evidence the prune left behind: exactly the base and the newest
/// checkpoint, no frame at or below the base, no delta without a frame, and the
/// chain from the retained base still reaching the branch cursor.
fn validate_retained(
    connection: &Connection,
    market_id: i64,
    branch: BranchCursor,
    base: CheckpointAnchor,
    newest: CheckpointAnchor,
) -> Result<(), PruneError> {
    checkpoints_retained(connection, market_id, base, newest)?;
    frames_retained(connection, market_id, base)?;
    deltas_retained(connection, market_id)?;
    validate_chain_from(connection, market_id, base, branch)
        .map_err(|error| PruneError::Retained(RetainedDefect::Coverage(error)))
}

fn checkpoints_retained(
    connection: &Connection,
    market_id: i64,
    base: CheckpointAnchor,
    newest: CheckpointAnchor,
) -> Result<(), PruneError> {
    let mut statement = connection
        .prepare(RETAINED_CHECKPOINTS)
        .map_err(SyncError::from)?;
    let rows = statement
        .query_map(params![market_id], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(SyncError::from)?;
    let mut retained_base = false;
    let mut retained_newest = false;
    for row in rows {
        let (height, hash) = row.map_err(SyncError::from)?;
        let anchor = decode_anchor(height, &hash)
            .map_err(|error| PruneError::Retained(RetainedDefect::Coverage(error)))?;
        let is_base = anchor == base;
        let is_newest = anchor == newest;
        if !is_base && !is_newest {
            return Err(RetainedDefect::StaleCheckpoint {
                height: anchor.height(),
                base: base.height(),
                newest: newest.height(),
            }
            .into());
        }
        retained_base |= is_base;
        retained_newest |= is_newest;
    }
    if !retained_base {
        return Err(missing(base).into());
    }
    if !retained_newest {
        return Err(missing(newest).into());
    }
    Ok(())
}

fn missing(anchor: CheckpointAnchor) -> RetainedDefect {
    RetainedDefect::MissingCheckpoint {
        height: anchor.height(),
        hash: hex(anchor.hash()),
    }
}

fn frames_retained(
    connection: &Connection,
    market_id: i64,
    base: CheckpointAnchor,
) -> Result<(), PruneError> {
    let stale: i64 = connection
        .query_row(
            STALE_FRAME,
            params![market_id, column(base.height())],
            |row| row.get(0),
        )
        .map_err(SyncError::from)?;
    if stale < 0 {
        return Ok(());
    }
    let height =
        height_of(stale).map_err(|error| PruneError::Retained(RetainedDefect::Coverage(error)))?;
    Err(RetainedDefect::StaleFrame {
        height,
        base: base.height(),
    }
    .into())
}

fn deltas_retained(connection: &Connection, market_id: i64) -> Result<(), PruneError> {
    let orphan: Option<String> = connection
        .query_row(ORPHAN_DELTA, params![market_id], |row| row.get(0))
        .optional()
        .map_err(SyncError::from)?;
    match orphan {
        Some(frame) => Err(RetainedDefect::OrphanDelta { frame }.into()),
        None => Ok(()),
    }
}

fn remove(
    connection: &Connection,
    query: &str,
    args: impl rusqlite::Params,
) -> Result<u64, PruneError> {
    let removed = connection.execute(query, args).map_err(SyncError::from)?;
    Ok(u64::try_from(removed).unwrap_or(u64::MAX))
}

fn count(connection: &Connection, market_id: i64, query: &str) -> Result<i64, PruneError> {
    connection
        .query_row(query, params![market_id], |row| row.get(0))
        .map_err(SyncError::from)
        .map_err(PruneError::from)
}

fn pair(connection: &Connection, market_id: i64, query: &str) -> Result<(i64, i64), PruneError> {
    connection
        .query_row(query, params![market_id], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .map_err(SyncError::from)
        .map_err(PruneError::from)
}

fn unsigned(value: i64) -> u64 {
    value.cast_unsigned()
}
