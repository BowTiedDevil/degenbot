//! The recovery evidence a market retains, as one measured value (ADR-111 D6).
//!
//! A chunk used to describe itself: the rows and payload bytes the last commit
//! wrote. That number cannot bound anything, because the reaper deletes evidence
//! no later commit wrote and a cap is judged against the rows that survive. This
//! module measures those rows instead — the market's frames, deltas, and
//! checkpoints, the storage those rows occupy with their indexes, and the newest
//! checkpoint it retains.
//!
//! Storage is measured from SQLite's own b-tree pages (`dbstat`), never from a
//! payload-length sum: row headers, free space, overflow pages, and every index
//! b-tree are real recovery cost, and a payload sum reports none of them. Page
//! accounting cannot be split per market — several markets share each b-tree — so
//! a market is attributed every page of the three evidence tables and their
//! indexes. That attribution is deliberately conservative: it can overstate one
//! market's share and can never leave another market's rows out of the market
//! whose cap they stress.
//!
//! Nothing here writes, prunes, or opens a transaction: the caller's transaction
//! is what makes the measurement and the rows it describes one commit.

use alloy::primitives::B256;
use rusqlite::{params, Connection, OptionalExtension};

use super::evidence::parse_hash;
use crate::error::DbError;
use crate::schema::table;
use crate::sync::registry::EvidenceUsage;

#[cfg(test)]
mod tests;

const FRAMES: &str = "SELECT COUNT(*) FROM aave_v3_continuous_frames WHERE market_id = ?1";

const DELTAS: &str = "SELECT COUNT(*) FROM aave_v3_continuous_deltas WHERE market_id = ?1";

const CHECKPOINTS: &str =
    "SELECT COUNT(*) FROM aave_v3_continuous_checkpoints WHERE market_id = ?1";

const NEWEST_CHECKPOINT: &str = "\
SELECT block_number, block_hash FROM aave_v3_continuous_checkpoints \
WHERE market_id = ?1 ORDER BY block_number DESC LIMIT 1";

const EVIDENCE_INDEXES: &str = "\
SELECT name FROM sqlite_master \
WHERE type = 'index' AND tbl_name IN (?1, ?2, ?3) ORDER BY name";

const B_TREE_BYTES: &str = "SELECT COALESCE(SUM(pgsize), 0) FROM dbstat WHERE name = ?1";

/// One market's retained recovery evidence: the rows it keeps, the storage those
/// rows and their indexes occupy, and the newest checkpoint it retains.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetainedEvidence {
    frames: u64,
    deltas: u64,
    checkpoints: u64,
    bytes: u64,
    checkpoint: Option<(u64, B256)>,
}

impl RetainedEvidence {
    /// The block frames the market retains.
    #[must_use]
    pub const fn frames(self) -> u64 {
        self.frames
    }

    /// The canonical deltas the market retains.
    #[must_use]
    pub const fn deltas(self) -> u64 {
        self.deltas
    }

    /// The checkpoints the market retains.
    #[must_use]
    pub const fn checkpoints(self) -> u64 {
        self.checkpoints
    }

    /// Every recovery-evidence row the market retains.
    #[must_use]
    pub const fn rows(self) -> u64 {
        self.frames
            .saturating_add(self.deltas)
            .saturating_add(self.checkpoints)
    }

    /// The bytes the evidence tables and their indexes occupy, which is the
    /// conservative per-market share of shared pages described above.
    #[must_use]
    pub const fn bytes(self) -> u64 {
        self.bytes
    }

    /// The newest checkpoint the market retains, as its exact `(height, hash)`.
    #[must_use]
    pub const fn checkpoint(self) -> Option<(u64, B256)> {
        self.checkpoint
    }

    /// The registry's mirror of this measurement: a status projection of the rows
    /// and storage the market actually holds, never authoritative.
    pub(crate) fn usage(self) -> EvidenceUsage {
        EvidenceUsage {
            rows: Some(column(self.rows())),
            bytes: Some(column(self.bytes)),
            checkpoint: self.checkpoint.map(|(height, hash)| identity(height, hash)),
        }
    }
}

/// One checkpoint's stored identity, in the form the registry mirror and the
/// operator report spell it.
pub(super) fn identity(height: u64, hash: B256) -> String {
    format!("{height}:{}", alloy::hex::encode_prefixed(hash))
}

/// Measure the recovery evidence `market_id` retains, inside the caller's
/// transaction.
///
/// # Errors
///
/// [`DbError::Sqlite`] when a count, the newest checkpoint, or a page
/// measurement cannot be read, and [`DbError::Decode`] when a stored checkpoint
/// names a height or a hash the schema does not admit.
pub(crate) fn retained_evidence(
    connection: &Connection,
    market_id: i64,
) -> Result<RetainedEvidence, DbError> {
    Ok(RetainedEvidence {
        frames: count(connection, market_id, FRAMES)?,
        deltas: count(connection, market_id, DELTAS)?,
        checkpoints: count(connection, market_id, CHECKPOINTS)?,
        bytes: stored_bytes(connection)?,
        checkpoint: newest_checkpoint(connection, market_id)?,
    })
}

fn count(connection: &Connection, market_id: i64, query: &str) -> Result<u64, DbError> {
    let count: i64 = connection.query_row(query, params![market_id], |row| row.get(0))?;
    Ok(count.cast_unsigned())
}

fn newest_checkpoint(
    connection: &Connection,
    market_id: i64,
) -> Result<Option<(u64, B256)>, DbError> {
    let stored: Option<(i64, String)> = connection
        .query_row(NEWEST_CHECKPOINT, params![market_id], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .optional()?;
    stored
        .map(|(height, hash)| {
            let height = u64::try_from(height).map_err(|_| {
                DbError::Decode(format!("checkpoint block number {height} is not a height"))
            })?;
            let hash = parse_hash("checkpoint block hash", &hash)
                .map_err(|error| DbError::Decode(error.to_string()))?;
            Ok((height, hash))
        })
        .transpose()
}

/// The bytes the three evidence tables and their indexes occupy, read from
/// SQLite's page accounting.
fn stored_bytes(connection: &Connection) -> Result<u64, DbError> {
    let mut total = 0_u64;
    for b_tree in evidence_b_trees(connection)? {
        total = total.saturating_add(b_tree_bytes(connection, &b_tree)?);
    }
    Ok(total)
}

/// Every b-tree the evidence lives in: the three tables and their indexes,
/// discovered from the schema rather than restated, so an index added later is
/// accounted for without this module changing.
fn evidence_b_trees(connection: &Connection) -> Result<Vec<String>, DbError> {
    let mut statement = connection.prepare(EVIDENCE_INDEXES)?;
    let indexes = statement
        .query_map(
            params![
                table::AAVE_V3_CONTINUOUS_FRAMES,
                table::AAVE_V3_CONTINUOUS_DELTAS,
                table::AAVE_V3_CONTINUOUS_CHECKPOINTS
            ],
            |row| row.get::<_, String>(0),
        )?
        .collect::<Result<Vec<_>, _>>()?;
    let mut b_trees = vec![
        table::AAVE_V3_CONTINUOUS_FRAMES.to_string(),
        table::AAVE_V3_CONTINUOUS_DELTAS.to_string(),
        table::AAVE_V3_CONTINUOUS_CHECKPOINTS.to_string(),
    ];
    b_trees.extend(indexes);
    Ok(b_trees)
}

fn b_tree_bytes(connection: &Connection, b_tree: &str) -> Result<u64, DbError> {
    let bytes: i64 = connection.query_row(B_TREE_BYTES, params![b_tree], |row| row.get(0))?;
    Ok(bytes.cast_unsigned())
}

fn column(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}
