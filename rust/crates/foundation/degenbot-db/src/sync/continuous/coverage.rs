//! The bounded recovery-evidence coverage check (ADR-111 D6).
//!
//! A continuous market resumes only from evidence that reaches its branch
//! cursor: the newest retained checkpoint at or below that cursor, one frame for
//! every height between them whose parent is the previous link, and each frame's
//! delta sequences numbered from zero without a gap. An empty frame is a link,
//! not a hole, so a block that carried no delta still proves its ancestor.
//!
//! The check reads rows and nothing else: it prunes nothing, writes nothing, and
//! opens no transaction of its own. Startup classification and the reaper ask it
//! the same question about the same evidence.

use alloy::primitives::B256;
use rusqlite::{params, Connection, OptionalExtension};
use thiserror::Error;

use super::evidence::parse_hash;
use super::{BranchCursor, EvidenceError};

const CHECKPOINT_BASE: &str = "SELECT block_number, block_hash \
     FROM aave_v3_continuous_checkpoints \
     WHERE market_id = ?1 AND block_number <= ?2 \
     ORDER BY block_number DESC LIMIT 1";

const FRAME_ABOVE_CURSOR: &str =
    "SELECT COUNT(*) FROM aave_v3_continuous_frames WHERE market_id = ?1 AND block_number > ?2";

const FRAME_RANGE: &str = "SELECT block_number, block_hash, parent_block_hash \
     FROM aave_v3_continuous_frames \
     WHERE market_id = ?1 AND block_number > ?2 AND block_number <= ?3 \
     ORDER BY block_number ASC, block_hash ASC";

const DELTA_SEQUENCES: &str = "SELECT delta_sequence FROM aave_v3_continuous_deltas \
     WHERE market_id = ?1 AND frame_hash = ?2 ORDER BY delta_sequence ASC";

/// Why the retained evidence does not cover a market's branch cursor.
#[derive(Debug, Error)]
pub(crate) enum CoverageError {
    /// No checkpoint at or below the cursor is retained, so the branch has no
    /// recovery base.
    #[error("market {market} retains no checkpoint at or below block {height}")]
    CheckpointMissing {
        /// The market whose evidence was read.
        market: i64,
        /// The branch cursor height the base was sought under.
        height: u64,
    },
    /// The checkpoint that sits at the cursor names another block.
    #[error("the checkpoint at block {height} is {checkpoint}, not the branch cursor's {cursor}")]
    CheckpointMismatch {
        /// The shared height.
        height: u64,
        /// The checkpoint's stored hash.
        checkpoint: String,
        /// The branch cursor's hash.
        cursor: String,
    },
    /// No frame is retained for one height between the base and the cursor.
    #[error("the retained frames skip block {height}")]
    FrameMissing {
        /// The height with no frame.
        height: u64,
    },
    /// More than one frame is retained for one height, so the chain forks in the
    /// evidence itself.
    #[error("block {height} retains more than one frame")]
    FrameFork {
        /// The forked height.
        height: u64,
    },
    /// A frame names a parent the previous link does not.
    #[error("the frame at block {height} names parent {parent}, not {expected}")]
    BrokenLink {
        /// The frame's own height.
        height: u64,
        /// The hash the previous link states.
        expected: String,
        /// The parent hash the frame states.
        parent: String,
    },
    /// A frame's delta sequences skip one, so the frame's changes are
    /// incomplete.
    #[error("the frame at block {height} skips delta sequence {expected}, storing {found}")]
    DeltaGap {
        /// The frame's own height.
        height: u64,
        /// The sequence the frame owes next.
        expected: u64,
        /// The sequence it stores instead.
        found: u64,
    },
    /// A frame stores one delta sequence twice, so the frame's changes cannot be
    /// replayed exactly once.
    #[error("the frame at block {height} repeats delta sequence {sequence}")]
    DeltaDuplicate {
        /// The frame's own height.
        height: u64,
        /// The repeated sequence.
        sequence: u64,
    },
    /// Frames are retained above the branch cursor, so the cursor is not the
    /// branch the evidence proves.
    #[error("the retained frames extend past the branch cursor at block {cursor}")]
    FrameBeyondCursor {
        /// The branch cursor height.
        cursor: u64,
    },
    /// The linked frames do not reach the block the branch cursor names.
    #[error("the retained frames reach {frame}, not the branch cursor {cursor}")]
    CursorMismatch {
        /// The terminal block the frames reach.
        frame: String,
        /// The branch cursor's block.
        cursor: String,
    },
    /// A stored hash is not one `0x`-prefixed 32-byte value.
    #[error(transparent)]
    Evidence(#[from] EvidenceError),
    /// The evidence rows could not be read.
    #[error(transparent)]
    Db(#[from] rusqlite::Error),
}

/// One retained checkpoint: its block height and hash.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BaseCheckpoint {
    height: u64,
    hash: B256,
}

/// One retained frame: its block height, hash, and the parent hash it states.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FrameRow {
    number: u64,
    hash: B256,
    parent_hash: B256,
}

/// Validate that `market_id`'s retained evidence reaches `branch`: a checkpoint
/// at or below the cursor, one linked frame for every height above that
/// checkpoint through the cursor, and each frame's delta sequences contiguous
/// from zero.
///
/// # Errors
///
/// The first structural defect the evidence states:
/// [`CoverageError::CheckpointMissing`] for a branch with no recovery base,
/// [`CoverageError::FrameMissing`], [`CoverageError::FrameFork`], and
/// [`CoverageError::BrokenLink`] for a chain that is not one linked branch,
/// [`CoverageError::DeltaGap`] and [`CoverageError::DeltaDuplicate`] for a
/// frame whose changes are not exactly numbered, and
/// [`CoverageError::CheckpointMismatch`], [`CoverageError::FrameBeyondCursor`],
/// or [`CoverageError::CursorMismatch`] for evidence that does not end at the
/// cursor.
pub(crate) fn validate_recovery_chain(
    connection: &Connection,
    market_id: i64,
    branch: BranchCursor,
) -> Result<(), CoverageError> {
    let base = base_checkpoint(connection, market_id, branch.height())?;
    let beyond: i64 = connection.query_row(
        FRAME_ABOVE_CURSOR,
        params![market_id, column(branch.height())],
        |row| row.get(0),
    )?;
    if beyond > 0 {
        return Err(CoverageError::FrameBeyondCursor {
            cursor: branch.height(),
        });
    }
    if base.height == branch.height() {
        if base.hash != branch.hash() {
            return Err(CoverageError::CheckpointMismatch {
                height: base.height,
                checkpoint: hex(base.hash),
                cursor: hex(branch.hash()),
            });
        }
        return Ok(());
    }
    let mut expected_height = base.height.saturating_add(1);
    let mut expected_hash = base.hash;
    for frame in frames_between(connection, market_id, base.height, branch.height())? {
        if frame.number < expected_height {
            return Err(CoverageError::FrameFork {
                height: frame.number,
            });
        }
        if frame.number > expected_height {
            return Err(CoverageError::FrameMissing {
                height: expected_height,
            });
        }
        if frame.parent_hash != expected_hash {
            return Err(CoverageError::BrokenLink {
                height: expected_height,
                expected: hex(expected_hash),
                parent: hex(frame.parent_hash),
            });
        }
        validate_deltas(connection, market_id, frame)?;
        expected_hash = frame.hash;
        expected_height = expected_height.saturating_add(1);
    }
    if expected_height <= branch.height() {
        return Err(CoverageError::FrameMissing {
            height: expected_height,
        });
    }
    if expected_hash != branch.hash() {
        return Err(CoverageError::CursorMismatch {
            frame: format!("{} {}", branch.height(), hex(expected_hash)),
            cursor: format!("{} {}", branch.height(), hex(branch.hash())),
        });
    }
    Ok(())
}

fn base_checkpoint(
    connection: &Connection,
    market_id: i64,
    cursor: u64,
) -> Result<BaseCheckpoint, CoverageError> {
    let stored: Option<(i64, String)> = connection
        .query_row(CHECKPOINT_BASE, params![market_id, column(cursor)], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .optional()?;
    let Some((height, hash)) = stored else {
        return Err(CoverageError::CheckpointMissing {
            market: market_id,
            height: cursor,
        });
    };
    Ok(BaseCheckpoint {
        height: height_of(height)?,
        hash: parse_hash("checkpoint block hash", &hash)?,
    })
}

fn frames_between(
    connection: &Connection,
    market_id: i64,
    base: u64,
    cursor: u64,
) -> Result<Vec<FrameRow>, CoverageError> {
    let mut statement = connection.prepare(FRAME_RANGE)?;
    let rows = statement.query_map(params![market_id, column(base), column(cursor)], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
        ))
    })?;
    let mut frames = Vec::new();
    for row in rows {
        let (number, hash, parent_hash) = row?;
        frames.push(FrameRow {
            number: height_of(number)?,
            hash: parse_hash("frame block hash", &hash)?,
            parent_hash: parse_hash("frame parent block hash", &parent_hash)?,
        });
    }
    Ok(frames)
}

fn validate_deltas(
    connection: &Connection,
    market_id: i64,
    frame: FrameRow,
) -> Result<(), CoverageError> {
    let mut statement = connection.prepare(DELTA_SEQUENCES)?;
    let sequences = statement.query_map(params![market_id, hex(frame.hash)], |row| {
        row.get::<_, i64>(0)
    })?;
    let mut expected = 0_u64;
    for sequence in sequences {
        let found = u64::try_from(sequence?).unwrap_or(u64::MAX);
        if found < expected {
            return Err(CoverageError::DeltaDuplicate {
                height: frame.number,
                sequence: found,
            });
        }
        if found > expected {
            return Err(CoverageError::DeltaGap {
                height: frame.number,
                expected,
                found,
            });
        }
        expected = expected.saturating_add(1);
    }
    Ok(())
}

fn height_of(value: i64) -> Result<u64, CoverageError> {
    u64::try_from(value).map_err(|_| {
        CoverageError::Evidence(EvidenceError::NegativeColumn {
            field: "block height",
            value,
        })
    })
}

fn column(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

fn hex(value: B256) -> String {
    alloy::hex::encode_prefixed(value)
}
