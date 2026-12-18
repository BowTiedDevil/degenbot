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
//!
//! The proof is stated from an *exact* base, which the caller selects with
//! [`select_base`]: the newest checkpoint at or below a ceiling. Startup passes
//! the branch cursor as that ceiling, so resume validation is unchanged; the
//! reaper passes the observed finalized watermark, so a newer unfinalized
//! checkpoint retained beside the base neither supplies nor weakens the proof.

use alloy::primitives::B256;
use rusqlite::{params, Connection, OptionalExtension};
use thiserror::Error;

use super::evidence::parse_hash;
use super::{BranchCursor, EvidenceError};

const CHECKPOINT_BASE: &str = "SELECT block_number, block_hash \
     FROM aave_v3_continuous_checkpoints \
     WHERE market_id = ?1 AND block_number <= ?2 \
     ORDER BY block_number DESC LIMIT 1";

const CHECKPOINT_NEWEST: &str = "SELECT block_number, block_hash \
     FROM aave_v3_continuous_checkpoints \
     WHERE market_id = ?1 \
     ORDER BY block_number DESC LIMIT 1";

const FRAME_ABOVE_CURSOR: &str =
    "SELECT COUNT(*) FROM aave_v3_continuous_frames WHERE market_id = ?1 AND block_number > ?2";

const DELTA_ORPHAN: &str = "\
SELECT frame_hash FROM aave_v3_continuous_deltas \
WHERE market_id = ?1 AND frame_hash NOT IN ( \
    SELECT block_hash FROM aave_v3_continuous_frames WHERE market_id = ?1) \
LIMIT 1";

const FRAME_HASH: &str =
    "SELECT block_hash FROM aave_v3_continuous_frames WHERE market_id = ?1 AND block_number = ?2";

const FRAME_RANGE: &str = "SELECT block_number, block_hash, parent_block_hash \
     FROM aave_v3_continuous_frames \
     WHERE market_id = ?1 AND block_number > ?2 AND block_number <= ?3 \
     ORDER BY block_number ASC, block_hash ASC";

const DELTA_SEQUENCES: &str = "SELECT delta_sequence FROM aave_v3_continuous_deltas \
     WHERE market_id = ?1 AND frame_hash = ?2 ORDER BY delta_sequence ASC";

/// Why the retained evidence does not cover a market's branch cursor.
#[derive(Debug, Error)]
pub enum CoverageError {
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
    /// A delta row names a frame this market does not retain, so the journal
    /// holds a change no retained block states.
    #[error("the market stores a delta for the unretained frame {frame}")]
    DeltaOrphan {
        /// The frame hash the delta names.
        frame: String,
    },
    /// Frames are retained above the branch cursor, so the cursor is not the
    /// branch the evidence proves.
    #[error("the retained frames extend past the branch cursor at block {cursor}")]
    FrameBeyondCursor {
        /// The branch cursor height.
        cursor: u64,
    },
    /// A checkpoint is retained above the branch cursor, so the prune would keep
    /// evidence for a block this branch never reached.
    #[error("the retained checkpoint at block {height} is above the branch cursor {cursor}")]
    CheckpointBeyondCursor {
        /// The checkpoint's block height.
        height: u64,
        /// The branch cursor height.
        cursor: u64,
    },
    /// A checkpoint states a block the proven branch does not state at its
    /// height, so retaining it would keep a checkpoint from another branch.
    #[error("the checkpoint at block {height} is {checkpoint}, not the branch's {branch}")]
    CheckpointOffBranch {
        /// The checkpoint's block height.
        height: u64,
        /// The checkpoint's stored hash.
        checkpoint: String,
        /// The hash the proven branch states at that height.
        branch: String,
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

/// One retained checkpoint's exact identity: the `(block_number, block_hash)`
/// pair a recovery base or the newest overall checkpoint names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct CheckpointAnchor {
    height: u64,
    hash: B256,
}

impl CheckpointAnchor {
    /// The checkpoint's block height.
    #[must_use]
    pub(super) const fn height(self) -> u64 {
        self.height
    }

    /// The checkpoint's block hash.
    #[must_use]
    pub(super) const fn hash(self) -> B256 {
        self.hash
    }
}

/// One retained frame: its block height, hash, and the parent hash it states.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FrameRow {
    number: u64,
    hash: B256,
    parent_hash: B256,
}

/// Validate that `market_id`'s retained evidence reaches `branch` from the
/// newest checkpoint at or below the cursor: the question startup classification
/// asks of a resumed branch.
///
/// # Errors
///
/// [`CoverageError::CheckpointMissing`] when the branch has no recovery base,
/// and the structural defects [`validate_chain_from`] reports.
pub(crate) fn validate_recovery_chain(
    connection: &Connection,
    market_id: i64,
    branch: BranchCursor,
) -> Result<(), CoverageError> {
    let base = select_base(connection, market_id, branch.height())?.ok_or(
        CoverageError::CheckpointMissing {
            market: market_id,
            height: branch.height(),
        },
    )?;
    validate_chain_from(connection, market_id, base, branch)
}

/// Validate that the evidence retained above `base` reaches `branch`: every delta
/// row names a retained frame, one linked frame for every height strictly above
/// the base through the cursor, no frame beyond the cursor, and each frame's
/// delta sequences contiguous from zero.
///
/// The base is the caller's exact choice rather than the newest checkpoint the
/// cursor admits, so a newer unfinalized checkpoint retained beside the base can
/// neither supply the proof nor weaken it.
///
/// # Errors
///
/// The first structural defect the evidence states:
/// [`CoverageError::DeltaOrphan`] for a journal row no retained frame owns,
/// [`CoverageError::FrameMissing`], [`CoverageError::FrameFork`], and
/// [`CoverageError::BrokenLink`] for a chain that is not one linked branch,
/// [`CoverageError::DeltaGap`] and [`CoverageError::DeltaDuplicate`] for a
/// frame whose changes are not exactly numbered, and
/// [`CoverageError::CheckpointMismatch`],
/// [`CoverageError::FrameBeyondCursor`], or
/// [`CoverageError::CursorMismatch`] for evidence that does not end at the
/// cursor.
pub(super) fn validate_chain_from(
    connection: &Connection,
    market_id: i64,
    base: CheckpointAnchor,
    branch: BranchCursor,
) -> Result<(), CoverageError> {
    ensure_no_orphan_deltas(connection, market_id)?;
    let beyond: i64 = connection.query_row(
        FRAME_ABOVE_CURSOR,
        params![market_id, column(branch.height())?],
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

/// Refuse any delta row whose frame this market does not retain.
///
/// A delta that names no retained frame is malformed evidence: it states a
/// change no retained block owns, so replaying it would invent an ancestor. The
/// check is statement-only — it deletes nothing — and every caller that bounds or
/// recovers evidence asks it before touching a row, so a prune or recovery never
/// silently repairs the journal.
///
/// # Errors
///
/// [`CoverageError::DeltaOrphan`] naming the frame hash the delta states, and
/// [`CoverageError::Db`] when the row cannot be read.
pub(super) fn ensure_no_orphan_deltas(
    connection: &Connection,
    market_id: i64,
) -> Result<(), CoverageError> {
    let orphan: Option<String> = connection
        .query_row(DELTA_ORPHAN, params![market_id], |row| row.get(0))
        .optional()?;
    match orphan {
        Some(frame) => Err(CoverageError::DeltaOrphan { frame }),
        None => Ok(()),
    }
}

/// Validate that a checkpoint the caller is about to retain states the proven
/// branch at its own height: not above the branch cursor, and — when it is not
/// the base itself — the block the retained frames or the branch cursor state
/// there.
///
/// The base is the one exception the caller already proved: it seeds the chain at
/// its own height, so its hash is the branch's position there by construction.
/// A newest checkpoint at or below the base is impossible for a caller that read
/// the newest overall checkpoint, so only the spanned heights are compared.
///
/// # Errors
///
/// [`CoverageError::CheckpointBeyondCursor`] when the checkpoint sits above the
/// branch cursor, [`CoverageError::CheckpointMismatch`] when a checkpoint at the
/// cursor states another block, [`CoverageError::CheckpointOffBranch`] when a
/// checkpoint inside the branch states a block the
/// retained frame at its height does not, and [`CoverageError::FrameMissing`] or
/// [`CoverageError::Evidence`] when a stored hash or the frame row cannot be read.
pub(super) fn validate_checkpoint_on_branch(
    connection: &Connection,
    market_id: i64,
    checkpoint: CheckpointAnchor,
    base: CheckpointAnchor,
    branch: BranchCursor,
) -> Result<(), CoverageError> {
    let height = checkpoint.height();
    if height > branch.height() {
        return Err(CoverageError::CheckpointBeyondCursor {
            height,
            cursor: branch.height(),
        });
    }
    if height == branch.height() {
        if checkpoint.hash() == branch.hash() {
            return Ok(());
        }
        return Err(CoverageError::CheckpointMismatch {
            height,
            checkpoint: hex(checkpoint.hash()),
            cursor: hex(branch.hash()),
        });
    }
    if height == base.height() {
        return if checkpoint.hash() == base.hash() {
            Ok(())
        } else {
            Err(CoverageError::CheckpointOffBranch {
                height,
                checkpoint: hex(checkpoint.hash()),
                branch: hex(base.hash()),
            })
        };
    }
    let proven = frame_hash_at(connection, market_id, height)?;
    if checkpoint.hash() == proven {
        return Ok(());
    }
    Err(CoverageError::CheckpointOffBranch {
        height,
        checkpoint: hex(checkpoint.hash()),
        branch: hex(proven),
    })
}

fn frame_hash_at(
    connection: &Connection,
    market_id: i64,
    height: u64,
) -> Result<B256, CoverageError> {
    let stored: Option<String> = connection
        .query_row(FRAME_HASH, params![market_id, column(height)?], |row| {
            row.get(0)
        })
        .optional()?;
    let Some(hash) = stored else {
        return Err(CoverageError::FrameMissing { height });
    };
    parse_hash("frame block hash", &hash).map_err(CoverageError::from)
}

/// The newest checkpoint `market_id` retains at or below `ceiling`: its
/// recovery base for that ceiling, or `None` when no checkpoint is eligible.
///
/// # Errors
///
/// [`CoverageError::Db`] when the row cannot be read, and
/// [`CoverageError::Evidence`] when a stored height or hash does not decode.
pub(super) fn select_base(
    connection: &Connection,
    market_id: i64,
    ceiling: u64,
) -> Result<Option<CheckpointAnchor>, CoverageError> {
    stored_checkpoint(
        connection,
        CHECKPOINT_BASE,
        params![market_id, column(ceiling)?],
    )
}

/// The newest checkpoint `market_id` retains at any height, which a prune that
/// keeps a newer unfinalized checkpoint beside the base preserves.
///
/// # Errors
///
/// [`CoverageError::Db`] when the row cannot be read, and
/// [`CoverageError::Evidence`] when a stored height or hash does not decode.
pub(super) fn select_newest(
    connection: &Connection,
    market_id: i64,
) -> Result<Option<CheckpointAnchor>, CoverageError> {
    stored_checkpoint(connection, CHECKPOINT_NEWEST, params![market_id])
}

fn stored_checkpoint(
    connection: &Connection,
    query: &str,
    args: impl rusqlite::Params,
) -> Result<Option<CheckpointAnchor>, CoverageError> {
    let stored: Option<(i64, String)> = connection
        .query_row(query, args, |row| Ok((row.get(0)?, row.get(1)?)))
        .optional()?;
    stored
        .map(|(height, hash)| decode_anchor(height, &hash))
        .transpose()
}

/// The checkpoint one stored row states.
///
/// # Errors
///
/// [`CoverageError::Evidence`] for a negative height or a stored hash that is not
/// one `0x`-prefixed 32-byte value.
pub(super) fn decode_anchor(height: i64, hash: &str) -> Result<CheckpointAnchor, CoverageError> {
    Ok(CheckpointAnchor {
        height: height_of(height)?,
        hash: parse_hash("checkpoint block hash", hash)?,
    })
}

fn frames_between(
    connection: &Connection,
    market_id: i64,
    base: u64,
    cursor: u64,
) -> Result<Vec<FrameRow>, CoverageError> {
    let mut statement = connection.prepare(FRAME_RANGE)?;
    let rows = statement.query_map(params![market_id, column(base)?, column(cursor)?], |row| {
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
        let stored = sequence?;
        let found = u64::try_from(stored).map_err(|_| {
            CoverageError::Evidence(EvidenceError::NegativeColumn {
                field: "delta sequence",
                value: stored,
            })
        })?;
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

pub(super) fn height_of(value: i64) -> Result<u64, CoverageError> {
    u64::try_from(value).map_err(|_| {
        CoverageError::Evidence(EvidenceError::NegativeColumn {
            field: "block height",
            value,
        })
    })
}

pub(super) fn column(value: u64) -> Result<i64, CoverageError> {
    crate::integer_column::integer_column(value).map_err(|_| {
        CoverageError::Evidence(EvidenceError::UnstorableColumn {
            field: "block height",
            value,
        })
    })
}

pub(super) fn hex(value: B256) -> String {
    alloy::hex::encode_prefixed(value)
}

#[cfg(test)]
#[expect(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_negative_delta_sequence_is_a_corrupt_column_not_a_gap() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(
                "CREATE TABLE aave_v3_continuous_deltas (\
                     market_id INTEGER, frame_hash TEXT, delta_sequence INTEGER);",
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO aave_v3_continuous_deltas VALUES (1, ?1, -1)",
                params![hex(B256::ZERO)],
            )
            .unwrap();
        let frame = FrameRow {
            number: 10,
            hash: B256::ZERO,
            parent_hash: B256::ZERO,
        };
        let err = validate_deltas(&connection, 1, frame).unwrap_err();
        assert!(
            matches!(
                err,
                CoverageError::Evidence(EvidenceError::NegativeColumn {
                    field: "delta sequence",
                    value: -1
                })
            ),
            "a negative sequence must name the corrupt column, not DeltaGap: got {err:?}"
        );
    }
}
