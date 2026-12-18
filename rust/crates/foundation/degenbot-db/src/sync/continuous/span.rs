//! One market's evidence span: the branch cursor that bounds it and the delete
//! predicates that split it.
//!
//! A prune removes the span at or below the recovery base it retains; a recovery
//! removes the span above the ancestor it restores. Run at one anchor, the two
//! predicates partition the evidence: a prune removes exactly the rows a recovery
//! keeps below the anchor and a recovery removes exactly the rows a prune keeps
//! above it, so no frame, delta, or identity creation is removed twice or left
//! behind by both. `tests` proves the partition over frames and deltas and for
//! the identity-creation rows it constructs.
//!
//! Both sides are one bound inside a caller's transaction: nothing here selects a
//! position, validates coverage, or commits.

use rusqlite::{named_params, params, Connection, OptionalExtension};

use super::coverage::{hex, CheckpointAnchor};
use super::evidence::BranchCursor;

/// A branch height as its `INTEGER` column value: a height the column cannot
/// hold is refused rather than stored as a stand-in number.
fn column(value: u64) -> Result<i64, rusqlite::Error> {
    crate::integer_column::integer_column(value)
        .map_err(|range| rusqlite::Error::ToSqlConversionFailure(Box::new(range)))
}
use super::recovery::{AbandonedError, AbandonedReport};
use crate::sync::error::{CursorClaim, SyncError};
use crate::sync::lifecycle::CursorOrigin;

#[cfg(test)]
mod tests;

const BRANCH_CURSOR_READ: &str =
    "SELECT market_id, block_number, block_hash FROM aave_v3_continuous_cursor WHERE market_id = ?1";

const DELETE_BELOW_IDENTITY_CREATIONS: &str = "\
DELETE FROM aave_v3_identity_creations \
WHERE market_id = :market \
  AND (frame_hash IS NULL OR frame_hash NOT IN ( \
      SELECT block_hash FROM aave_v3_continuous_frames \
      WHERE market_id = :market AND block_number > :base_height)) \
  AND (frame_hash IS NOT NULL OR branch_parent NOT IN ( \
      SELECT block_hash FROM aave_v3_continuous_frames \
      WHERE market_id = :market AND block_number > :base_height))";

const DELETE_BELOW_DELTAS: &str = "\
DELETE FROM aave_v3_continuous_deltas \
WHERE market_id = :market \
  AND frame_hash NOT IN ( \
      SELECT block_hash FROM aave_v3_continuous_frames \
      WHERE market_id = :market AND block_number > :base_height)";

const DELETE_BELOW_FRAMES: &str = "\
DELETE FROM aave_v3_continuous_frames \
WHERE market_id = :market AND block_number <= :base_height";

const DELETE_BELOW_CHECKPOINTS: &str = "\
DELETE FROM aave_v3_continuous_checkpoints \
WHERE market_id = :market \
  AND NOT (block_number = :base_height AND block_hash = :base_hash) \
  AND NOT (block_number = :newest_height AND block_hash = :newest_hash)";

const DELETE_ABOVE_IDENTITY_CREATIONS: &str = "\
DELETE FROM aave_v3_identity_creations WHERE market_id = :market \
 AND (frame_hash IS NULL OR frame_hash NOT IN (\
 SELECT block_hash FROM aave_v3_continuous_frames \
 WHERE market_id = :market AND block_number <= :ancestor))";

const DELETE_ABOVE_DELTAS: &str = "\
DELETE FROM aave_v3_continuous_deltas WHERE market_id = :market AND frame_hash NOT IN (\
 SELECT block_hash FROM aave_v3_continuous_frames \
 WHERE market_id = :market AND block_number <= :ancestor)";

const DELETE_ABOVE_FRAMES: &str = "\
DELETE FROM aave_v3_continuous_frames \
 WHERE market_id = :market AND block_number > :ancestor";

const DELETE_ABOVE_CHECKPOINTS: &str = "\
DELETE FROM aave_v3_continuous_checkpoints WHERE market_id = :market AND (\
 block_number > :ancestor \
 OR (block_number = :ancestor AND block_hash != :ancestor_hash))";

impl BranchCursor {
    /// This cursor as a claim: the stored numeric height and terminal hash under
    /// the continuous origin, and no chain — only a market row is authoritative
    /// for one.
    pub(crate) fn claim(self) -> CursorClaim {
        let (_, height, hash) = self.to_columns();
        CursorClaim::new(
            None,
            Some(height),
            Some(hash),
            Some(CursorOrigin::Continuous),
        )
    }
}

/// One market's stored branch cursor, absent when a continuous market has not
/// committed its baseline yet.
pub(crate) fn read_branch_cursor(
    conn: &Connection,
    market_id: i64,
) -> Result<Option<BranchCursor>, SyncError> {
    let stored: Option<(i64, i64, String)> = conn
        .query_row(BRANCH_CURSOR_READ, params![market_id], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .optional()?;
    stored
        .map(|(market_id, height, hash)| BranchCursor::from_columns(market_id, height, &hash))
        .transpose()
        .map_err(SyncError::from)
}

/// The rows one side of an evidence span removed, by table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct SpanDeletions {
    creations: u64,
    deltas: u64,
    frames: u64,
    checkpoints: u64,
}

impl SpanDeletions {
    /// The identity-creation rows the bound removed.
    #[must_use]
    pub(crate) const fn creations(self) -> u64 {
        self.creations
    }

    /// The delta rows the bound removed.
    #[must_use]
    pub(crate) const fn deltas(self) -> u64 {
        self.deltas
    }

    /// The frame rows the bound removed.
    #[must_use]
    pub(crate) const fn frames(self) -> u64 {
        self.frames
    }

    /// The checkpoint rows the bound removed.
    #[must_use]
    pub(crate) const fn checkpoints(self) -> u64 {
        self.checkpoints
    }
}

/// Remove the span at or below the recovery base `base`, retaining the base and
/// `newest` checkpoints and every frame, delta, and creation above the base.
pub(super) fn delete_below(
    connection: &Connection,
    market_id: i64,
    base: CheckpointAnchor,
    newest: CheckpointAnchor,
) -> Result<SpanDeletions, rusqlite::Error> {
    let creations = remove(
        connection,
        DELETE_BELOW_IDENTITY_CREATIONS,
        named_params! {
            ":market": market_id,
            ":base_height": column(base.height())?,
        },
    )?;
    let deltas = remove(
        connection,
        DELETE_BELOW_DELTAS,
        named_params! {
            ":market": market_id,
            ":base_height": column(base.height())?,
        },
    )?;
    let frames = remove(
        connection,
        DELETE_BELOW_FRAMES,
        named_params! {
            ":market": market_id,
            ":base_height": column(base.height())?,
        },
    )?;
    let checkpoints = remove(
        connection,
        DELETE_BELOW_CHECKPOINTS,
        named_params! {
            ":market": market_id,
            ":base_height": column(base.height())?,
            ":base_hash": hex(base.hash()),
            ":newest_height": column(newest.height())?,
            ":newest_hash": hex(newest.hash()),
        },
    )?;
    Ok(SpanDeletions {
        creations,
        deltas,
        frames,
        checkpoints,
    })
}

/// Remove the span strictly above `ancestor`, plus any checkpoint at the
/// ancestor that states another block: the rows a recovery to that ancestor
/// abandons.
pub(crate) fn delete_above(
    connection: &Connection,
    market_id: i64,
    ancestor: BranchCursor,
) -> Result<AbandonedReport, AbandonedError> {
    let ancestor_height = column(ancestor.height()).map_err(AbandonedError::Column)?;
    let creations = connection
        .execute(
            DELETE_ABOVE_IDENTITY_CREATIONS,
            named_params! {
                ":market": market_id,
                ":ancestor": ancestor_height,
            },
        )
        .map_err(AbandonedError::Creations)?;
    let deltas = connection
        .execute(
            DELETE_ABOVE_DELTAS,
            named_params! {
                ":market": market_id,
                ":ancestor": ancestor_height,
            },
        )
        .map_err(AbandonedError::Deltas)?;
    let frames = connection
        .execute(
            DELETE_ABOVE_FRAMES,
            named_params! {
                ":market": market_id,
                ":ancestor": ancestor_height,
            },
        )
        .map_err(AbandonedError::Frames)?;
    let checkpoints = connection
        .execute(
            DELETE_ABOVE_CHECKPOINTS,
            named_params! {
                ":market": market_id,
                ":ancestor": ancestor_height,
                ":ancestor_hash": hex(ancestor.hash()),
            },
        )
        .map_err(AbandonedError::Checkpoints)?;
    Ok(AbandonedReport::new(
        count(creations),
        count(deltas),
        count(frames),
        count(checkpoints),
    ))
}

fn remove(
    connection: &Connection,
    query: &str,
    args: impl rusqlite::Params,
) -> Result<u64, rusqlite::Error> {
    connection.execute(query, args).map(count)
}

fn count(rows: usize) -> u64 {
    u64::try_from(rows).unwrap_or(u64::MAX)
}
