//! The row layer of the pool family's follow-phase evidence: the framed blocks, the
//! per-frame absolute pool states, the checkpoints, and the exchange anchor they
//! all belong to.
//!
//! Every function takes the connection its caller already holds — the chunk
//! commit's own transaction, or a recovery's — so an evidence write and the cursor
//! it belongs to can never land separately. Table names come from const lists and
//! never from stored text.

use std::collections::BTreeMap;

use degenbot_core::canonical_head::ChainAnchor;
use rusqlite::{params, Connection, OptionalExtension};

use crate::error::DbError;
use crate::sync::lifecycle::CursorOrigin;

use super::evidence::{
    decode_checkpoint, decode_snapshot, encode_checkpoint, encode_snapshot, PoolCheckpointEncoding,
    PoolDeltaEncoding, PoolStamp, PoolStateSnapshot, PoolSubject, PoolTickRow,
};

/// The framed-block relation.
pub(crate) const FRAMES: &str = "pool_exchange_continuous_frames";

/// The per-frame delta relation.
pub(crate) const DELTAS: &str = "pool_exchange_continuous_deltas";

/// The checkpoint relation.
pub(crate) const CHECKPOINTS: &str = "pool_exchange_continuous_checkpoints";

/// The V3-family relations that carry a last-event stamp, in the schema's order.
const V3_STAMP_TABLES: [&str; 4] = [
    "aerodrome_v3_pools",
    "pancakeswap_v3_pools",
    "sushiswap_v3_pools",
    "uniswap_v3_pools",
];

/// The V4 stamp relation, keyed by the managed pool the subject names.
const V4_STAMP_TABLE: &str = "uniswap_v4_pools";

/// One exchange's authoritative anchor as the evidence reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ExchangeAnchor {
    pub(crate) chain_id: i64,
    pub(crate) height: Option<u64>,
    pub(crate) hash: Option<String>,
    pub(crate) origin: CursorOrigin,
}

/// One retained frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PoolFrameRow {
    pub(crate) height: u64,
    pub(crate) hash: String,
    pub(crate) parent: String,
}

/// One retained checkpoint, as stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PoolCheckpointRow {
    pub(crate) height: u64,
    pub(crate) hash: String,
    pub(crate) version: String,
    pub(crate) payload: String,
}

/// Everything an exchange has retained above its reaped history.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct RetainedPoolEvidence {
    pub(crate) frames: Vec<PoolFrameRow>,
    pub(crate) deltas: BTreeMap<String, Vec<PoolStateSnapshot>>,
    pub(crate) checkpoints: Vec<PoolCheckpointRow>,
}

fn decode_error(error: impl std::fmt::Display) -> DbError {
    DbError::Decode(error.to_string())
}

/// One exchange row's stored columns as `(chain, marker, hash, origin)`.
type StoredExchangeRow = (i64, Option<i64>, Option<String>, Option<String>);

/// One exchange row's cursor and anchor, or `None` when the row is gone.
pub(crate) fn read_exchange(
    conn: &Connection,
    exchange_id: i64,
) -> Result<Option<ExchangeAnchor>, DbError> {
    let row: Option<StoredExchangeRow> = conn
        .query_row(
            "SELECT chain_id, last_update_block, last_update_block_hash, cursor_origin \
             FROM exchanges WHERE id = ?1",
            params![exchange_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?;
    let Some((chain_id, marker, hash, origin)) = row else {
        return Ok(None);
    };
    let height = marker
        .map(|marker| {
            u64::try_from(marker).map_err(|_| {
                decode_error(format!(
                    "exchanges.last_update_block {marker} is not a height"
                ))
            })
        })
        .transpose()?;
    let origin = match origin.as_deref() {
        Some(value) => CursorOrigin::parse(value).map_err(decode_error)?,
        None => CursorOrigin::Unknown,
    };
    Ok(Some(ExchangeAnchor {
        chain_id,
        height,
        hash,
        origin,
    }))
}

/// The pools one chunk named, resolved to the subjects the evidence stores.
pub(crate) fn resolve_touched(
    conn: &Connection,
    exchange_id: i64,
    chain_id: i64,
    touched: &[super::evidence::TouchedPool],
) -> Result<Vec<PoolSubject>, DbError> {
    let mut subjects = Vec::with_capacity(touched.len());
    for pool in touched {
        let subject = match pool {
            super::evidence::TouchedPool::Pool { address } => conn
                .query_row(
                    "SELECT id FROM pools WHERE address = ?1 AND chain = ?2 \
                     AND exchange_id = ?3",
                    params![address.to_checksum(None), chain_id, exchange_id],
                    |row| row.get::<_, i64>(0),
                )
                .optional()?
                .map(|id| PoolSubject::Pool { id }),
            super::evidence::TouchedPool::ManagedPool { pool_hash } => conn
                .query_row(
                    "SELECT managed_pool_id FROM uniswap_v4_pools WHERE pool_hash = ?1 \
                     AND managed_pool_id IN (SELECT id FROM managed_pools WHERE manager_id IN \
                     (SELECT id FROM pool_managers WHERE exchange_id = ?2))",
                    params![pool_hash, exchange_id],
                    |row| row.get::<_, i64>(0),
                )
                .optional()?
                .map(|id| PoolSubject::ManagedPool { id }),
        };
        if let Some(subject) = subject {
            subjects.push(subject);
        }
    }
    Ok(subjects)
}

/// The subjects an exchange currently owns: its `pools` rows and every managed pool
/// under one of its managers.
pub(crate) fn subjects_of_exchange(
    conn: &Connection,
    exchange_id: i64,
) -> Result<Vec<PoolSubject>, DbError> {
    let mut subjects = Vec::new();
    let mut statement = conn.prepare("SELECT id FROM pools WHERE exchange_id = ?1 ORDER BY id")?;
    for id in statement.query_map(params![exchange_id], |row| row.get::<_, i64>(0))? {
        subjects.push(PoolSubject::Pool { id: id? });
    }
    let mut managed = conn.prepare(
        "SELECT m.id FROM managed_pools m JOIN pool_managers p ON p.id = m.manager_id \
         WHERE p.exchange_id = ?1 ORDER BY m.id",
    )?;
    for id in managed.query_map(params![exchange_id], |row| row.get::<_, i64>(0))? {
        subjects.push(PoolSubject::ManagedPool { id: id? });
    }
    Ok(subjects)
}

fn stamp(conn: &Connection, subject: PoolSubject) -> Result<Option<PoolStamp>, DbError> {
    let table = match subject {
        PoolSubject::Pool { .. } => {
            for table in V3_STAMP_TABLES {
                let row: Option<(Option<i64>, Option<i64>)> = conn
                    .query_row(
                        &format!(
                            "SELECT liquidity_update_block, liquidity_update_log_index \
                             FROM {table} WHERE pool_id = ?1"
                        ),
                        params![subject.id()],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .optional()?;
                if let Some((block, log_index)) = row {
                    return Ok(block.map(|block| PoolStamp::new(block, log_index)));
                }
            }
            return Ok(None);
        }
        PoolSubject::ManagedPool { .. } => V4_STAMP_TABLE,
    };
    let row: Option<(Option<i64>, Option<i64>)> = conn
        .query_row(
            &format!(
                "SELECT liquidity_update_block, liquidity_update_log_index \
                 FROM {table} WHERE managed_pool_id = ?1"
            ),
            params![subject.id()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    Ok(row.and_then(|(block, log_index)| block.map(|block| PoolStamp::new(block, log_index))))
}

/// One subject's absolute state: its tick rows in tick order and its stamp.
pub(crate) fn snapshot_subject(
    conn: &Connection,
    subject: PoolSubject,
) -> Result<PoolStateSnapshot, DbError> {
    let (table, owner) = match subject {
        PoolSubject::Pool { .. } => ("liquidity_positions", "pool_id"),
        PoolSubject::ManagedPool { .. } => ("managed_pool_liquidity_positions", "managed_pool_id"),
    };
    let mut statement = conn.prepare(&format!(
        "SELECT tick, liquidity_net, liquidity_gross FROM {table} WHERE {owner} = ?1 ORDER BY tick"
    ))?;
    let rows = statement
        .query_map(params![subject.id()], |row| {
            Ok(PoolTickRow::new(row.get(0)?, row.get(1)?, row.get(2)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(PoolStateSnapshot::new(subject, stamp(conn, subject)?, rows))
}

/// Every subject an exchange owns, with its absolute state.
pub(crate) fn snapshot_exchange(
    conn: &Connection,
    exchange_id: i64,
) -> Result<Vec<PoolStateSnapshot>, DbError> {
    subjects_of_exchange(conn, exchange_id)?
        .into_iter()
        .map(|subject| snapshot_subject(conn, subject))
        .collect()
}

/// Write one followed block's frame.
pub(crate) fn write_frame(
    conn: &Connection,
    exchange_id: i64,
    anchor: ChainAnchor,
) -> Result<(), DbError> {
    conn.execute(
        &format!(
            "INSERT OR REPLACE INTO {FRAMES} \
             (exchange_id, chain_id, block_number, block_hash, parent_block_hash) \
             VALUES (?1, ?2, ?3, ?4, ?5)"
        ),
        params![
            exchange_id,
            crate::integer_column::integer_column(anchor.chain_id())
                .map_err(|_| decode_error("the anchor's chain is not a chain id"))?,
            crate::integer_column::integer_column(anchor.number())
                .map_err(|_| decode_error("block is not a height"))?,
            anchor.hash().to_string(),
            anchor.parent_hash().to_string(),
        ],
    )?;
    Ok(())
}

/// Write one frame's canonical deltas, in subject order.
pub(crate) fn write_deltas(
    conn: &Connection,
    exchange_id: i64,
    frame_hash: &str,
    state: &[PoolStateSnapshot],
) -> Result<(), DbError> {
    let mut sorted: Vec<&PoolStateSnapshot> = state.iter().collect();
    sorted.sort_by_key(|snapshot| snapshot.subject());
    for (sequence, snapshot) in sorted.iter().enumerate() {
        conn.execute(
            &format!(
                "INSERT OR REPLACE INTO {DELTAS} \
                 (exchange_id, frame_hash, delta_sequence, encoding_version, delta_encoding) \
                 VALUES (?1, ?2, ?3, ?4, ?5)"
            ),
            params![
                exchange_id,
                frame_hash,
                crate::integer_column::integer_column(sequence)
                    .map_err(|_| decode_error("delta sequence overflow"))?,
                PoolDeltaEncoding::VERSION,
                encode_snapshot(snapshot),
            ],
        )?;
    }
    Ok(())
}

/// Write one block's checkpoint over the exchange's whole state.
pub(crate) fn write_checkpoint(
    conn: &Connection,
    exchange_id: i64,
    anchor: ChainAnchor,
    state: &[PoolStateSnapshot],
) -> Result<(), DbError> {
    conn.execute(
        &format!(
            "INSERT OR REPLACE INTO {CHECKPOINTS} \
             (exchange_id, block_number, block_hash, encoding_version, checkpoint_payload) \
             VALUES (?1, ?2, ?3, ?4, ?5)"
        ),
        params![
            exchange_id,
            crate::integer_column::integer_column(anchor.number())
                .map_err(|_| decode_error("block is not a height"))?,
            anchor.hash().to_string(),
            PoolCheckpointEncoding::VERSION,
            encode_checkpoint(state),
        ],
    )?;
    Ok(())
}

/// State the exchange's hash-bearing continuous anchor.
pub(crate) fn write_exchange_anchor(
    conn: &Connection,
    exchange_id: i64,
    height: u64,
    hash: &str,
) -> Result<(), DbError> {
    let written = conn.execute(
        "UPDATE exchanges SET last_update_block = ?2, last_update_block_hash = ?3, \
         cursor_origin = 'continuous' WHERE id = ?1",
        params![
            exchange_id,
            crate::integer_column::integer_column(height)
                .map_err(|_| decode_error("block is not a height"))?,
            hash,
        ],
    )?;
    if written == 0 {
        return Err(DbError::MissingRow(format!(
            "no exchanges row {exchange_id} states an anchor"
        )));
    }
    Ok(())
}

/// Restore one subject's absolute state: its tick rows exactly as the snapshot
/// held them, and the stamp they were captured under.
pub(crate) fn restore_snapshot(
    conn: &Connection,
    snapshot: &PoolStateSnapshot,
) -> Result<(), DbError> {
    let subject = snapshot.subject();
    let (table, owner) = match subject {
        PoolSubject::Pool { .. } => ("liquidity_positions", "pool_id"),
        PoolSubject::ManagedPool { .. } => ("managed_pool_liquidity_positions", "managed_pool_id"),
    };
    conn.execute(
        &format!("DELETE FROM {table} WHERE {owner} = ?1"),
        params![subject.id()],
    )?;
    for tick in snapshot.ticks() {
        conn.execute(
            &format!(
                "INSERT INTO {table} ({owner}, tick, liquidity_net, liquidity_gross) \
                 VALUES (?1, ?2, ?3, ?4)"
            ),
            params![
                subject.id(),
                tick.tick(),
                tick.liquidity_net(),
                tick.liquidity_gross()
            ],
        )?;
    }
    if let Some(stamp) = snapshot.stamp() {
        let tables: &[&str] = match subject {
            PoolSubject::Pool { .. } => &V3_STAMP_TABLES,
            PoolSubject::ManagedPool { .. } => &[V4_STAMP_TABLE],
        };
        let owner = match subject {
            PoolSubject::Pool { .. } => "pool_id",
            PoolSubject::ManagedPool { .. } => "managed_pool_id",
        };
        for table in tables {
            conn.execute(
                &format!(
                    "UPDATE {table} SET liquidity_update_block = ?2, \
                     liquidity_update_log_index = ?3 WHERE {owner} = ?1"
                ),
                params![subject.id(), stamp.block(), stamp.log_index()],
            )?;
        }
    }
    Ok(())
}

/// Remove one subject the abandoned branch created: its map rows, then the identity
/// row itself.
pub(crate) fn delete_subject(conn: &Connection, subject: PoolSubject) -> Result<(), DbError> {
    match subject {
        PoolSubject::Pool { id } => {
            conn.execute(
                "DELETE FROM liquidity_positions WHERE pool_id = ?1",
                params![id],
            )?;
            conn.execute("DELETE FROM pools WHERE id = ?1", params![id])?;
        }
        PoolSubject::ManagedPool { id } => {
            conn.execute(
                "DELETE FROM managed_pool_liquidity_positions WHERE managed_pool_id = ?1",
                params![id],
            )?;
            conn.execute("DELETE FROM managed_pools WHERE id = ?1", params![id])?;
        }
    }
    Ok(())
}

/// Everything one exchange has retained, read in one statement per relation.
pub(crate) fn retained(
    conn: &Connection,
    exchange_id: i64,
) -> Result<RetainedPoolEvidence, DbError> {
    let mut evidence = RetainedPoolEvidence::default();
    let mut frames = conn.prepare(&format!(
        "SELECT block_number, block_hash, parent_block_hash FROM {FRAMES} \
         WHERE exchange_id = ?1 ORDER BY block_number"
    ))?;
    let rows = frames.query_map(params![exchange_id], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
        ))
    })?;
    for row in rows {
        let (height, hash, parent) = row?;
        evidence.frames.push(PoolFrameRow {
            height: u64::try_from(height).map_err(|_| decode_error("frame is not a height"))?,
            hash,
            parent,
        });
    }
    let mut deltas = conn.prepare(&format!(
        "SELECT frame_hash, encoding_version, delta_encoding FROM {DELTAS} \
         WHERE exchange_id = ?1 ORDER BY frame_hash, delta_sequence"
    ))?;
    let rows = deltas.query_map(params![exchange_id], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
        ))
    })?;
    for row in rows {
        let (frame_hash, version, payload) = row?;
        let snapshot = decode_snapshot(&version, &payload).map_err(decode_error)?;
        evidence
            .deltas
            .entry(frame_hash)
            .or_default()
            .push(snapshot);
    }
    let mut checkpoints = conn.prepare(&format!(
        "SELECT block_number, block_hash, encoding_version, checkpoint_payload \
         FROM {CHECKPOINTS} WHERE exchange_id = ?1 ORDER BY block_number"
    ))?;
    let rows = checkpoints.query_map(params![exchange_id], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
        ))
    })?;
    for row in rows {
        let (height, hash, version, payload) = row?;
        evidence.checkpoints.push(PoolCheckpointRow {
            height: u64::try_from(height)
                .map_err(|_| decode_error("checkpoint is not a height"))?,
            hash,
            version,
            payload,
        });
    }
    Ok(evidence)
}

/// The state a checkpoint row restores.
pub(crate) fn checkpoint_state(row: &PoolCheckpointRow) -> Result<Vec<PoolStateSnapshot>, DbError> {
    decode_checkpoint(&row.version, &row.payload).map_err(decode_error)
}

/// Delete every frame above `height`, with the deltas that belong to it.
///
/// The delta relation cascades from the frame's own key, so the frame's delete takes
/// its deltas with it.
pub(crate) fn delete_frames_above(
    conn: &Connection,
    exchange_id: i64,
    height: u64,
) -> Result<usize, DbError> {
    Ok(conn.execute(
        &format!("DELETE FROM {FRAMES} WHERE exchange_id = ?1 AND block_number > ?2"),
        params![
            exchange_id,
            crate::integer_column::integer_column(height)
                .map_err(|_| decode_error("block is not a height"))?
        ],
    )?)
}

/// Delete every frame at or below `height`, with the deltas that belong to it.
pub(crate) fn delete_frames_at_or_below(
    conn: &Connection,
    exchange_id: i64,
    height: u64,
) -> Result<usize, DbError> {
    Ok(conn.execute(
        &format!("DELETE FROM {FRAMES} WHERE exchange_id = ?1 AND block_number <= ?2"),
        params![
            exchange_id,
            crate::integer_column::integer_column(height)
                .map_err(|_| decode_error("block is not a height"))?
        ],
    )?)
}

/// Delete every checkpoint above `height`.
pub(crate) fn delete_checkpoints_above(
    conn: &Connection,
    exchange_id: i64,
    height: u64,
) -> Result<usize, DbError> {
    Ok(conn.execute(
        &format!("DELETE FROM {CHECKPOINTS} WHERE exchange_id = ?1 AND block_number > ?2"),
        params![
            exchange_id,
            crate::integer_column::integer_column(height)
                .map_err(|_| decode_error("block is not a height"))?
        ],
    )?)
}

/// Delete every checkpoint except the one at `height`.
pub(crate) fn delete_checkpoints_but(
    conn: &Connection,
    exchange_id: i64,
    height: u64,
) -> Result<usize, DbError> {
    Ok(conn.execute(
        &format!("DELETE FROM {CHECKPOINTS} WHERE exchange_id = ?1 AND block_number <> ?2"),
        params![
            exchange_id,
            crate::integer_column::integer_column(height)
                .map_err(|_| decode_error("block is not a height"))?
        ],
    )?)
}

/// Record one followed block's evidence: its frame, its touched pools' absolute
/// post-states, and the exchange's hash-bearing anchor.
///
/// The caller runs this inside the chunk's own commit, so the frame, its deltas, the
/// exchange anchor, and the relational apply that produced them are one transaction
/// (ADR-111 D3).
///
/// # Errors
///
/// [`DbError`] when a subject cannot be resolved or a row cannot be written.
pub fn record_follow_evidence(
    conn: &Connection,
    exchange_id: i64,
    chain_id: i64,
    evidence: &super::evidence::PoolFollowEvidence,
) -> Result<usize, DbError> {
    let anchor = evidence.anchor();
    let subjects = resolve_touched(conn, exchange_id, chain_id, evidence.touched())?;
    let mut state = Vec::with_capacity(subjects.len());
    for subject in &subjects {
        state.push(snapshot_subject(conn, *subject)?);
    }
    write_frame(conn, exchange_id, anchor)?;
    write_deltas(conn, exchange_id, &anchor.hash().to_string(), &state)?;
    Ok(subjects.len())
}

/// Mint one exchange's first hash-bearing baseline: the checkpoint over every pool it
/// owns at `anchor`, and the anchor itself on its row (ADR-111 D7, Q12).
///
/// A hash-less marker is adopted by this write: the marker it carried is trusted,
/// and the block this run reached is the first anchor that bears a hash.
///
/// # Errors
///
/// [`DbError`] when a read or a write fails; the caller's transaction rolls the whole
/// baseline back.
pub fn write_pool_baseline(
    conn: &Connection,
    exchange_id: i64,
    anchor: ChainAnchor,
) -> Result<usize, DbError> {
    let state = snapshot_exchange(conn, exchange_id)?;
    let subjects = state.len();
    write_checkpoint(conn, exchange_id, anchor, &state)?;
    write_exchange_anchor(
        conn,
        exchange_id,
        anchor.number(),
        &anchor.hash().to_string(),
    )?;
    Ok(subjects)
}

/// Capture one exchange's checkpoint at `anchor`: every pool it owns at that block,
/// through the same snapshot encoding the deltas use. The frame that reached the
/// block writes its own anchor, so this writes no cursor.
///
/// # Errors
///
/// [`DbError`] when a read or a write fails; the caller's transaction rolls the whole
/// checkpoint back.
pub fn write_pool_checkpoint(
    conn: &Connection,
    exchange_id: i64,
    anchor: ChainAnchor,
) -> Result<usize, DbError> {
    let state = snapshot_exchange(conn, exchange_id)?;
    let subjects = state.len();
    write_checkpoint(conn, exchange_id, anchor, &state)?;
    Ok(subjects)
}
