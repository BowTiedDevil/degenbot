//! Deterministic extraction of the v9→v10 cursor migration evidence (the
//! updater-durability migration's step 3, ADR-111 D3/D4/D7).
//!
//! [`evaluate_cursor_migration`] reads the legacy evidence — the Aave market rows,
//! the per-market exact projection cursors, the stored block-anchor parent graph,
//! the informational asset stamps, and the exchange markers — and returns the typed
//! plan the cutover persists. Stored evidence only: no RPC, no network lookup, no
//! speculative schema, no journal or checkpoint copying, and no write.
//!
//! # Aave branches
//!
//! - **Linked range end.** The stored range end is proved on the market's own chain
//!   by a contiguous parent-hash path down to that market's exact cursor anchor, and
//!   the range end is at or above the exact event position. The range end becomes the
//!   forward cursor with its own hash.
//! - **Event-position rewind.** The range end cannot be lineage-proven: no stored
//!   anchor at that height, an ambiguous sibling set, or a path that never reaches the
//!   exact cursor. The exact event position becomes the forward cursor, so ordinary
//!   backfill reprocesses only an empty tail. This is a cursor move; nothing is
//!   replayed or deleted.
//! - **Unknown.** The evidence cannot name a trustworthy position: a numeric claim
//!   with no exact cursor beside it, a numeric claim that does not name the cursor's
//!   covered range end, an identity that does not decode, a range end below the event
//!   position, a missing or contradicting exact anchor, a cross-branch parent link, or
//!   an asset stamp above the new cursor. The numeric claim stays untouched, the
//!   terminal hash is cleared, and a reset is required before any forward work.
//!
//! A range-end hash is never adopted on the strength of a bare height: the linked
//! branch requires the stored parent links, and every other outcome is either the
//! exact position or `Unknown`. Beside an exact cursor the market row's numeric claim
//! must name that cursor's covered range end exactly; a mismatch — including a NULL
//! claim — is ambiguous, because adopting either number would pick a winner the
//! database cannot justify.
//!
//! # Pool branches
//!
//! Exchanges classify by presence alone (ADR-111 D7): a NULL numeric marker becomes
//! `ColdBoot`, a non-NULL marker becomes `Forward` with no hash requirement and no
//! rebuild because pools carry no adoption protocol in milestone one.
//!
//! # The cursor-state contract
//!
//! The plan is the classification of the stored evidence, and the write set is its
//! unclassified half: applying it writes `last_update_block`,
//! `last_update_block_hash`, and `cursor_origin` per unclassified Aave market plus
//! the `NotEvaluated`/NULL continuous defaults, and `cursor_origin` per unclassified
//! exchange. A row that already states an origin is left alone: the set is captured
//! before this step adds any column, and its members are skipped whole — `unknown`
//! included, because a persisted reset requirement is a decision rather than a blank.
//! The legacy evidence beside a stated row can be stale, since a forward driver
//! advances the claim without rewriting the retired row. Every relational row and
//! every run-registry row survives untouched — no run history is fabricated and no
//! relational evidence is dropped.
//!
//! # The historical decoder
//!
//! The one legacy surface this module still reads is the retired
//! `aave_v3_projection_cursors` row, through a private decoder
//! ([`HistoricalCursor`]) that exists only so a pre-cutover file can be classified
//! before the table is dropped. It is read-only evidence, never a persistence API.
//!
//! # Applying the plan
//!
//! [`apply_cursor_state`] is that contract as one operation over a connection the
//! caller already holds a transaction on — the production schema step's body (v10).
//! Its sequence is: capture the origins the file already states, add whichever
//! cursor columns it does not declare, evaluate the stored evidence, and write only
//! the rows that capture left unclassified. It never commits, never opens a nested
//! transaction, never writes the schema stamp or a registry row, and never performs
//! RPC or `VACUUM`.
//!
//! The legacy-table drop is the separate second half, [`apply_cursor_cutover`]: the
//! production schema step's body (v11). It applies the cursor state and then drops
//! [`RETIRED_PROJECTION_TABLES`] in the caller's transaction, so the classification
//! that needs the evidence and the drop that destroys it are one atomic unit.

use alloy::primitives::B256;
use degenbot_core::canonical_head::ChainAnchor;
use rusqlite::{params, Connection, OptionalExtension};

use crate::sync::{ContinuousObservation, CursorOrigin};

#[cfg(test)]
mod tests;

/// The fifteen legacy projection-persistence tables the cutover drops, in
/// foreign-key-safe order: checkpoint children, checkpoint parent, cursor, journal,
/// generations, then the transaction anchors before the block anchors they reference.
///
/// Two names have no `crate::schema::table` constant, so the list stays literal and
/// the presence test pins every entry against the live v9 schema.
pub(crate) const RETIRED_PROJECTION_TABLES: [&str; 15] = [
    "aave_v3_checkpoint_asset_configs",
    "aave_v3_checkpoint_user_collaterals",
    "aave_v3_checkpoint_emode_categories",
    "aave_v3_checkpoint_positions",
    "aave_v3_checkpoint_generations",
    "aave_v3_checkpoint_assets",
    "aave_v3_checkpoint_contracts",
    "aave_v3_checkpoint_gho",
    "aave_v3_checkpoint_users",
    "aave_v3_projection_checkpoints",
    "aave_v3_projection_cursors",
    "aave_v3_delta_journal",
    "aave_v3_generations",
    "aave_v3_transaction_anchors",
    "aave_v3_block_anchors",
];

/// Why a market's stored evidence cannot name a completeness claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UnknownReason {
    /// A numeric claim sits on the market row with no exact cursor beside it.
    MissingExactCursor,
    /// The market row's numeric claim does not name the exact cursor's covered range
    /// end, or it names nothing at all beside an exact cursor.
    NumericCursorMismatch,
    /// A stored identity does not decode into an exact chain position.
    MalformedIdentity,
    /// The cursor's range end sits below the exact event position.
    RangeEndBelowEventPosition,
    /// The exact cursor's own block-anchor row is absent from the stored graph.
    MissingExactAnchor,
    /// The exact cursor's stored block-anchor row contradicts the cursor.
    ContradictingExactAnchor,
    /// A stored parent link names a height other than the one below it.
    CrossBranchLink,
    /// An informational asset stamp sits above the market's new authoritative cursor.
    AssetStampAboveCursor,
}

/// The classification one Aave market's stored evidence supports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AaveCursorEvidence {
    /// No exact cursor and no numeric claim: a bootstrap start with no hash.
    ColdBoot,
    /// An exact forward position with its terminal hash.
    Forward {
        /// The authoritative numeric completeness claim.
        height: u64,
        /// The terminal hash of that exact position.
        terminal_hash: B256,
    },
    /// Ambiguous migrated state that requires a reset before forward work.
    Unknown(UnknownReason),
}

impl AaveCursorEvidence {
    /// The cursor origin this evidence installs.
    #[must_use]
    pub(crate) const fn origin(self) -> CursorOrigin {
        match self {
            Self::ColdBoot => CursorOrigin::ColdBoot,
            Self::Forward { .. } => CursorOrigin::Forward,
            Self::Unknown(_) => CursorOrigin::Unknown,
        }
    }
}

/// One Aave market's cursor update: the triple the cutover writes, the continuous
/// defaults it writes beside them, and the evidence that decided them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AaveMarketCursorUpdate {
    /// `aave_v3_markets.id`.
    pub market_id: i64,
    /// The evidence classification.
    pub evidence: AaveCursorEvidence,
    /// `aave_v3_markets.last_update_block` after the cutover: the forward height, NULL
    /// for `ColdBoot`, and the untouched stored claim for `Unknown`.
    pub last_update_block: Option<i64>,
    /// `aave_v3_markets.last_update_block_hash` after the cutover: the forward
    /// terminal hash, cleared for `ColdBoot` and `Unknown`.
    pub last_update_block_hash: Option<B256>,
    /// `continuous_eligibility` and its observation columns after the cutover: the
    /// migration never claims continuous eligibility.
    pub observation: ContinuousObservation,
}

impl AaveMarketCursorUpdate {
    /// The cursor origin this update installs.
    #[must_use]
    pub(crate) const fn origin(&self) -> CursorOrigin {
        self.evidence.origin()
    }
}

/// The classification one exchange's stored marker supports.
///
/// Pool classification has no exception arm (ADR-111 D7): presence alone decides, so a
/// legacy marker that is not a block height is still forward progress, because pools
/// carry no hash to prove and no adoption protocol to fail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PoolCursorEvidence {
    /// A NULL marker: a bootstrap start.
    ColdBoot,
    /// A non-NULL marker: forward progress with no hash requirement.
    Forward,
}

impl PoolCursorEvidence {
    /// The cursor origin this evidence installs.
    #[must_use]
    pub(crate) const fn origin(self) -> CursorOrigin {
        match self {
            Self::ColdBoot => CursorOrigin::ColdBoot,
            Self::Forward => CursorOrigin::Forward,
        }
    }
}

/// One exchange's origin update: the marker is preserved, never rebuilt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PoolExchangeCursorUpdate {
    /// `exchanges.id`.
    pub exchange_id: i64,
    /// `exchanges.chain_id`, naming the projection family beside the id.
    pub chain_id: i64,
    /// The evidence classification.
    pub evidence: PoolCursorEvidence,
    /// `exchanges.last_update_block` after the cutover: the untouched stored marker.
    pub last_update_block: Option<i64>,
}

impl PoolExchangeCursorUpdate {
    /// The cursor origin this update installs.
    #[must_use]
    pub(crate) const fn origin(&self) -> CursorOrigin {
        self.evidence.origin()
    }
}

/// The whole cursor migration plan, ordered by market id and by exchange id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CursorMigrationPlan {
    /// One update per `aave_v3_markets` row.
    pub markets: Vec<AaveMarketCursorUpdate>,
    /// One update per `exchanges` row.
    pub pools: Vec<PoolExchangeCursorUpdate>,
}

/// One market row's stored claim: `(id, chain_id, last_update_block)`.
type MarketClaim = (i64, i64, Option<i64>);

/// One market's retired exact cursor, decoded from the pre-cutover
/// `aave_v3_projection_cursors` row.
///
/// This is the one legacy shape the migration still reads, and it reads it only to
/// classify: the exact chain position the journal last advanced to, and the numeric
/// range end the unit's projection covered. Nothing writes it.
///
/// The decode keeps the retired reader's whole surface: the block identity, the
/// transaction identity, the log coordinate, and the range end all have to decode,
/// because the row states ONE exact position. A row whose transaction hash or log
/// indices do not decode is malformed evidence, not a position the migration may
/// adopt on the strength of block fields that happen to parse — accepting it would
/// install a forward claim the old reader refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct HistoricalCursor {
    /// The exact block identity the cursor terminated at.
    anchor: ChainAnchor,
    /// The numeric range end the unit's projection covered.
    range_end_block: u64,
}

/// What a market's retired cursor row says, decoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StoredCursor {
    /// The market has no retired cursor row.
    Absent,
    /// The row decodes into an exact position.
    Exact(HistoricalCursor),
    /// The row is present but does not decode into an exact position.
    Malformed,
}

/// One exchange row's stored marker: `(id, chain_id, last_update_block)`.
type ExchangeMarker = (i64, i64, Option<i64>);

/// One stored block-anchor identity, decoded from its row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct StoredAnchor {
    number: u64,
    hash: B256,
    parent_hash: B256,
}

/// What the exact cursor's own anchor evidence says about that position.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExactAnchorState {
    /// The stored anchor names the cursor's own height, hash, and parent hash.
    Trustworthy,
    /// No stored anchor carries the cursor's block hash.
    Missing,
    /// The stored anchor names a different height or parent hash.
    Contradicts,
    /// The stored parent link names a height other than the one below the cursor.
    CrossBranch,
}

/// The range end's stored candidate set: provable only when exactly one decodable
/// anchor sits at that height.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RangeEnd {
    /// Exactly one stored, decodable anchor at the range-end height.
    Unique(StoredAnchor),
    /// No anchor, several sibling anchors, or an anchor that does not decode: the
    /// range end is a chunk boundary, never a proved chain position.
    Unusable,
}

/// Classify every market and exchange the database holds.
///
/// # Errors
///
/// [`CursorCutoverError::Evidence`] when a read fails. Malformed evidence is a
/// classification ([`UnknownReason`]), never an error: the migration's job is to
/// decide what the database can prove about itself.
pub(crate) fn evaluate_cursor_migration(
    conn: &Connection,
) -> Result<CursorMigrationPlan, CursorCutoverError> {
    let legacy_cursors = legacy_cursor_table(conn)?;
    let mut markets = Vec::new();
    for (market_id, chain_id, numeric) in market_claims(conn)? {
        markets.push(evaluate_market(
            conn,
            market_id,
            chain_id,
            numeric,
            legacy_cursors,
        )?);
    }
    let pools = exchange_markers(conn)?
        .into_iter()
        .map(|(exchange_id, chain_id, marker)| evaluate_exchange(exchange_id, chain_id, marker))
        .collect();
    Ok(CursorMigrationPlan { markets, pools })
}

fn market_claims(conn: &Connection) -> Result<Vec<MarketClaim>, CursorCutoverError> {
    let mut statement =
        conn.prepare("SELECT id, chain_id, last_update_block FROM aave_v3_markets ORDER BY id")?;
    let mut rows = statement.query([])?;
    let mut claims = Vec::new();
    while let Some(row) = rows.next()? {
        claims.push((row.get(0)?, row.get(1)?, row.get(2)?));
    }
    Ok(claims)
}

fn exchange_markers(conn: &Connection) -> Result<Vec<ExchangeMarker>, CursorCutoverError> {
    let mut statement =
        conn.prepare("SELECT id, chain_id, last_update_block FROM exchanges ORDER BY id")?;
    let mut rows = statement.query([])?;
    let mut markers = Vec::new();
    while let Some(row) = rows.next()? {
        markers.push((row.get(0)?, row.get(1)?, row.get(2)?));
    }
    Ok(markers)
}

/// Whether the file still carries the retired exact-cursor relation. A head past
/// the cutover, or a file whose stamp was rewound, carries none — and then no
/// market has legacy cursor evidence at all.
///
/// # Errors
///
/// [`CursorCutoverError::Evidence`] when the catalog cannot be read.
fn legacy_cursor_table(conn: &Connection) -> Result<bool, CursorCutoverError> {
    let exists: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
        params!["aave_v3_projection_cursors"],
        |row| row.get(0),
    )?;
    Ok(exists > 0)
}

/// The retired exact cursor `market_id`'s pre-cutover row states.
///
/// # Errors
///
/// [`CursorCutoverError::Evidence`] when the row cannot be read. A row that is
/// present but undecodable is [`StoredCursor::Malformed`] — a classification, not a
/// failure.
/// The eight columns a retired cursor row states, in `SELECT` order.
type HistoricalCursorRow = (i64, i64, String, String, String, i64, i64, i64);

fn stored_market_cursor(
    conn: &Connection,
    market_id: i64,
    legacy_cursors: bool,
) -> Result<StoredCursor, CursorCutoverError> {
    if !legacy_cursors {
        return Ok(StoredCursor::Absent);
    }
    let row: Option<HistoricalCursorRow> = conn
        .query_row(
            "SELECT chain_id, block_number, block_hash, parent_hash, tx_hash, tx_index, \
                    log_index, range_end_block \
             FROM aave_v3_projection_cursors WHERE market_id = ?1",
            params![market_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                    row.get(7)?,
                ))
            },
        )
        .optional()?;
    let Some(row) = row else {
        return Ok(StoredCursor::Absent);
    };
    Ok(decode_historical_cursor(&row).map_or(StoredCursor::Malformed, StoredCursor::Exact))
}

/// Decode one retired cursor row as a whole exact position.
///
/// Every field the retired reader decoded is required here: the chain and block
/// identity, the transaction hash and its index, the block-wide log index (both
/// non-negative), and the range end. The classification reads the block anchor and
/// the range end, and the transaction identity is validated without being carried
/// further — the row states one position, so a position whose transaction does not
/// decode is not the position it claims.
fn decode_historical_cursor(row: &HistoricalCursorRow) -> Option<HistoricalCursor> {
    let (chain_id, number, hash, parent_hash, tx_hash, tx_index, log_index, range_end_block) = row;
    let chain = chain_of(*chain_id)?;
    let anchor = ChainAnchor::new(
        chain,
        u64::try_from(*number).ok()?,
        decode_hash(hash)?,
        decode_hash(parent_hash)?,
    )
    .ok()?;
    let _tx_hash = decode_hash(tx_hash)?;
    let _tx_index = u64::try_from(*tx_index).ok()?;
    let _log_index = u64::try_from(*log_index).ok()?;
    Some(HistoricalCursor {
        anchor,
        range_end_block: u64::try_from(*range_end_block).ok()?,
    })
}

fn evaluate_market(
    conn: &Connection,
    market_id: i64,
    chain_id: i64,
    numeric: Option<i64>,
    legacy_cursors: bool,
) -> Result<AaveMarketCursorUpdate, CursorCutoverError> {
    let Some(chain) = chain_of(chain_id) else {
        return Ok(unknown(
            market_id,
            numeric,
            UnknownReason::MalformedIdentity,
        ));
    };
    let cursor = match stored_market_cursor(conn, market_id, legacy_cursors)? {
        StoredCursor::Exact(cursor) => cursor,
        StoredCursor::Malformed => {
            return Ok(unknown(
                market_id,
                numeric,
                UnknownReason::MalformedIdentity,
            ));
        }
        StoredCursor::Absent => {
            return Ok(if numeric.is_none() {
                cold_boot(market_id)
            } else {
                unknown(market_id, numeric, UnknownReason::MissingExactCursor)
            });
        }
    };
    let position = cursor.anchor;
    if position.chain_id() != chain {
        return Ok(unknown(
            market_id,
            numeric,
            UnknownReason::MalformedIdentity,
        ));
    }
    if cursor.range_end_block < position.number() {
        return Ok(unknown(
            market_id,
            numeric,
            UnknownReason::RangeEndBelowEventPosition,
        ));
    }
    match exact_anchor_state(conn, chain, position)? {
        ExactAnchorState::Trustworthy => {}
        ExactAnchorState::Missing => {
            return Ok(unknown(
                market_id,
                numeric,
                UnknownReason::MissingExactAnchor,
            ));
        }
        ExactAnchorState::Contradicts => {
            return Ok(unknown(
                market_id,
                numeric,
                UnknownReason::ContradictingExactAnchor,
            ));
        }
        ExactAnchorState::CrossBranch => {
            return Ok(unknown(market_id, numeric, UnknownReason::CrossBranchLink));
        }
    }
    if numeric.and_then(|claim| u64::try_from(claim).ok()) != Some(cursor.range_end_block) {
        return Ok(unknown(
            market_id,
            numeric,
            UnknownReason::NumericCursorMismatch,
        ));
    }
    let (height, terminal_hash) = match stored_range_end(conn, chain, cursor.range_end_block)? {
        RangeEnd::Unique(range_end) if lineage_reaches(conn, chain, range_end, position)? => {
            (cursor.range_end_block, range_end.hash)
        }
        RangeEnd::Unique(_) | RangeEnd::Unusable => (position.number(), position.hash()),
    };
    if let Some(reason) = asset_stamp_conflict(conn, market_id, height)? {
        return Ok(unknown(market_id, numeric, reason));
    }
    forward_update(market_id, height, terminal_hash)
}

fn evaluate_exchange(
    exchange_id: i64,
    chain_id: i64,
    marker: Option<i64>,
) -> PoolExchangeCursorUpdate {
    let evidence = match marker {
        None => PoolCursorEvidence::ColdBoot,
        Some(_) => PoolCursorEvidence::Forward,
    };
    PoolExchangeCursorUpdate {
        exchange_id,
        chain_id,
        evidence,
        last_update_block: marker,
    }
}

fn cold_boot(market_id: i64) -> AaveMarketCursorUpdate {
    AaveMarketCursorUpdate {
        market_id,
        evidence: AaveCursorEvidence::ColdBoot,
        last_update_block: None,
        last_update_block_hash: None,
        observation: ContinuousObservation::default(),
    }
}

fn unknown(market_id: i64, retained: Option<i64>, reason: UnknownReason) -> AaveMarketCursorUpdate {
    AaveMarketCursorUpdate {
        market_id,
        evidence: AaveCursorEvidence::Unknown(reason),
        last_update_block: retained,
        last_update_block_hash: None,
        observation: ContinuousObservation::default(),
    }
}

fn forward_update(
    market_id: i64,
    height: u64,
    terminal_hash: B256,
) -> Result<AaveMarketCursorUpdate, CursorCutoverError> {
    let stored = crate::integer_column::integer_column(height).map_err(|_| {
        CursorCutoverError::IntegerDomain {
            what: "forward cursor height",
            value: height,
        }
    })?;
    Ok(AaveMarketCursorUpdate {
        market_id,
        evidence: AaveCursorEvidence::Forward {
            height,
            terminal_hash,
        },
        last_update_block: Some(stored),
        last_update_block_hash: Some(terminal_hash),
        observation: ContinuousObservation::default(),
    })
}

fn chain_of(chain_id: i64) -> Option<u64> {
    u64::try_from(chain_id).ok().filter(|chain| *chain > 0)
}

fn chain_column(chain: u64) -> Result<i64, CursorCutoverError> {
    crate::integer_column::integer_column(chain).map_err(|_| CursorCutoverError::IntegerDomain {
        what: "chain id",
        value: chain,
    })
}

fn index_column(value: u64, what: &'static str) -> Result<i64, CursorCutoverError> {
    crate::integer_column::integer_column(value)
        .map_err(|_| CursorCutoverError::IntegerDomain { what, value })
}

fn rendered(value: B256) -> String {
    alloy::hex::encode_prefixed(value)
}

fn decode_hash(value: &str) -> Option<B256> {
    let bytes = alloy::hex::decode(value).ok()?;
    if bytes.len() != 32 {
        return None;
    }
    Some(B256::from_slice(&bytes))
}

fn stored_anchor(
    conn: &Connection,
    chain: u64,
    hash: B256,
) -> Result<Option<(i64, String)>, CursorCutoverError> {
    conn.query_row(
        "SELECT block_number, parent_hash FROM aave_v3_block_anchors \
         WHERE chain_id = ?1 AND block_hash = ?2",
        params![chain_column(chain)?, rendered(hash)],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .optional()
    .map_err(CursorCutoverError::from)
}

fn exact_anchor_state(
    conn: &Connection,
    chain: u64,
    position: ChainAnchor,
) -> Result<ExactAnchorState, CursorCutoverError> {
    let Some((number, parent_hash)) = stored_anchor(conn, chain, position.hash())? else {
        return Ok(ExactAnchorState::Missing);
    };
    if u64::try_from(number).ok() != Some(position.number())
        || decode_hash(&parent_hash) != Some(position.parent_hash())
    {
        return Ok(ExactAnchorState::Contradicts);
    }
    let Some((parent_number, _)) = stored_anchor(conn, chain, position.parent_hash())? else {
        return Ok(ExactAnchorState::Trustworthy);
    };
    if u64::try_from(parent_number)
        .ok()
        .and_then(|number| number.checked_add(1))
        != Some(position.number())
    {
        return Ok(ExactAnchorState::CrossBranch);
    }
    Ok(ExactAnchorState::Trustworthy)
}

fn stored_range_end(
    conn: &Connection,
    chain: u64,
    height: u64,
) -> Result<RangeEnd, CursorCutoverError> {
    let mut statement = conn.prepare(
        "SELECT block_hash, parent_hash FROM aave_v3_block_anchors \
         WHERE chain_id = ?1 AND block_number = ?2 ORDER BY block_hash",
    )?;
    let mut rows = statement.query(params![
        chain_column(chain)?,
        index_column(height, "range end")?
    ])?;
    let mut candidates = Vec::new();
    while let Some(row) = rows.next()? {
        candidates.push((row.get::<_, String>(0)?, row.get::<_, String>(1)?));
    }
    match candidates.as_slice() {
        [(hash, parent_hash)] => match (decode_hash(hash), decode_hash(parent_hash)) {
            (Some(hash), Some(parent_hash)) => Ok(RangeEnd::Unique(StoredAnchor {
                number: height,
                hash,
                parent_hash,
            })),
            _ => Ok(RangeEnd::Unusable),
        },
        _ => Ok(RangeEnd::Unusable),
    }
}

fn lineage_reaches(
    conn: &Connection,
    chain: u64,
    range_end: StoredAnchor,
    target: ChainAnchor,
) -> Result<bool, CursorCutoverError> {
    let mut height = range_end.number;
    let mut hash = range_end.hash;
    let mut parent = range_end.parent_hash;
    loop {
        if height == target.number() {
            return Ok(hash == target.hash());
        }
        if height < target.number() {
            return Ok(false);
        }
        let Some((number, parent_hash)) = stored_anchor(conn, chain, parent)? else {
            return Ok(false);
        };
        let Some(parent_anchor) = decode_hash(&parent_hash) else {
            return Ok(false);
        };
        if u64::try_from(number)
            .ok()
            .and_then(|number| number.checked_add(1))
            != Some(height)
        {
            return Ok(false);
        }
        height -= 1;
        hash = parent;
        parent = parent_anchor;
    }
}

fn asset_stamp_conflict(
    conn: &Connection,
    market_id: i64,
    cursor: u64,
) -> Result<Option<UnknownReason>, CursorCutoverError> {
    let mut statement = conn.prepare(
        "SELECT last_update_block FROM aave_v3_assets \
         WHERE market_id = ?1 AND last_update_block IS NOT NULL ORDER BY id",
    )?;
    let mut rows = statement.query(params![market_id])?;
    while let Some(row) = rows.next()? {
        let stamp: i64 = row.get(0)?;
        match u64::try_from(stamp) {
            Ok(height) if height <= cursor => {}
            Ok(_) => return Ok(Some(UnknownReason::AssetStampAboveCursor)),
            Err(_) => return Ok(Some(UnknownReason::MalformedIdentity)),
        }
    }
    Ok(None)
}

/// Why the cutover could not apply the plan. Every variant is raised before the
/// caller's commit, so the caller's rollback leaves the file at its pre-cutover shape.
#[derive(Debug, thiserror::Error)]
pub(crate) enum CursorCutoverError {
    /// The connection owns no transaction, so the cutover would autocommit partial writes.
    #[error(
        "the cursor cutover runs inside a caller-owned transaction, and this connection is in \
         autocommit mode"
    )]
    Autocommit,
    /// The evidence read failed, so no DDL and no write ran.
    #[error(transparent)]
    Evidence(#[from] rusqlite::Error),
    /// A decoded evidence value the stored integer columns cannot hold.
    #[error("{what} {value} is outside the stored integer domain")]
    IntegerDomain {
        /// The value's meaning.
        what: &'static str,
        /// The decoded value.
        value: u64,
    },
    /// A column addition failed.
    #[error("cutover DDL failed: {ddl}")]
    Schema {
        /// The statement that failed.
        ddl: &'static str,
        /// The `SQLite` refusal.
        #[source]
        cause: rusqlite::Error,
    },
    /// The planned row was not there to write.
    #[error("no {table} row {id} to write: the plan named an identity the table does not hold")]
    MissingRow {
        /// The written table.
        table: &'static str,
        /// The planned row's id.
        id: i64,
    },
    /// A planned cursor write failed.
    #[error("writing {table} row {id} failed")]
    Write {
        /// The written table.
        table: &'static str,
        /// The planned row's id.
        id: i64,
        /// The `SQLite` refusal.
        #[source]
        cause: rusqlite::Error,
    },
    /// Dropping a retired table failed.
    #[error("dropping retired table {table} failed")]
    Drop {
        /// The retired table.
        table: &'static str,
        /// The `SQLite` refusal.
        #[source]
        cause: rusqlite::Error,
    },
}

/// Carry the typed refusal into the `SQLite` error payload the migration step's
/// failure context already renders, without losing its message: the variant's
/// `Display` is the inner error's own text, and its `source` keeps the typed cause
/// for a caller that wants the detail.
impl From<CursorCutoverError> for rusqlite::Error {
    fn from(error: CursorCutoverError) -> Self {
        Self::ToSqlConversionFailure(Box::new(error))
    }
}

/// The `aave_v3_markets` columns the cursor-state step adds, paired with their
/// names so a database already carrying them is not asked for a duplicate `ALTER`
/// (a fresh standalone file, or a v0 file whose baseline step replayed the current
/// `SCHEMA_HEAD`).
///
/// The origin's migration default is `unknown` because it is the only value that
/// claims nothing: an unclassified row is refused toward a reset instead of resuming
/// from unproved progress. Activation states `cold_boot` explicitly.
const MARKET_CURSOR_DDL: [(&str, &str); 5] = [
    (
        "last_update_block_hash",
        "ALTER TABLE aave_v3_markets ADD COLUMN last_update_block_hash VARCHAR(66) \
         CHECK (last_update_block_hash IS NULL OR (substr(last_update_block_hash, 1, 2) = '0x' \
         AND length(last_update_block_hash) = 66))",
    ),
    (
        "cursor_origin",
        "ALTER TABLE aave_v3_markets ADD COLUMN cursor_origin TEXT NOT NULL DEFAULT 'unknown' \
         CHECK (cursor_origin IN ('cold_boot', 'forward', 'continuous', 'unknown'))",
    ),
    (
        "continuous_eligibility",
        "ALTER TABLE aave_v3_markets ADD COLUMN continuous_eligibility TEXT NOT NULL \
         DEFAULT 'not_evaluated' \
         CHECK (continuous_eligibility IN ('not_evaluated', 'eligible', 'continuous_reset_required'))",
    ),
    (
        "continuous_observed_finalized",
        "ALTER TABLE aave_v3_markets ADD COLUMN continuous_observed_finalized INTEGER",
    ),
    (
        "continuous_observed_at_ms",
        "ALTER TABLE aave_v3_markets ADD COLUMN continuous_observed_at_ms INTEGER",
    ),
];

/// The `exchanges` column the cursor-state step adds. Pools carry no adoption
/// protocol in milestone one, so the pool column admits only the two pool meanings
/// and deliberately declares no default: a fresh insert that states nothing stays
/// NULL (unclassified) until a pool adoption protocol exists, while the v10
/// evidence migration classifies a NULL marker as `cold_boot` and a non-NULL
/// marker as `forward`.
const EXCHANGE_CURSOR_DDL: (&str, &str) = (
    "cursor_origin",
    "ALTER TABLE exchanges ADD COLUMN cursor_origin TEXT \
     CHECK (cursor_origin IS NULL OR cursor_origin IN ('cold_boot', 'forward'))",
);

/// One market's complete cursor write: the numeric claim, its terminal hash, the
/// origin, and the continuous-observation triple.
const MARKET_CURSOR_WRITE: &str = "\
UPDATE aave_v3_markets SET last_update_block = ?2, last_update_block_hash = ?3, \
     cursor_origin = ?4, continuous_eligibility = ?5, \
     continuous_observed_finalized = ?6, continuous_observed_at_ms = ?7 \
WHERE id = ?1";

/// One exchange's origin write, scoped by the chain the plan named beside the id.
const EXCHANGE_CURSOR_WRITE: &str =
    "UPDATE exchanges SET cursor_origin = ?2 WHERE id = ?1 AND chain_id = ?3";

/// Apply the typed cursor-state step inside the caller's transaction: add the cursor
/// columns where they are absent, classify the stored evidence, and write every
/// classification.
///
/// This is the production migration body (schema v10). It preserves the run registry,
/// every relational row, and — at v10 — the legacy projection tables, whose retirement
/// is the next step (`apply_cursor_cutover`).
///
/// The column additions are idempotent: a database whose head already declares the
/// columns (a fresh standalone file, or a v0 file whose baseline step replayed the
/// current `SCHEMA_HEAD`) is classified without a duplicate `ALTER`.
///
/// The write filter is the authority rule: the already-classified set is captured
/// BEFORE any column is added, and every member of it is skipped. A stated origin is a
/// decision, whatever it states — `forward` and `continuous` are exact claims the stale
/// legacy evidence may already have overtaken, and `unknown` is a persisted reset
/// requirement an upgrade must not quietly turn into a Forward claim. A relation whose
/// origin column does not exist yet has classified nothing, so every row of it stays a
/// candidate, which is what keeps a genuine v9 file classifiable.
///
/// # Errors
///
/// [`CursorCutoverError::Autocommit`] when the connection owns no transaction;
/// [`CursorCutoverError::Evidence`] when the stored evidence cannot be read;
/// [`CursorCutoverError::Schema`] when a column addition fails; and
/// [`CursorCutoverError::Write`] or [`CursorCutoverError::MissingRow`] when a planned
/// row refuses or ignores its write. Every failure leaves the outcome to the caller's
/// rollback.
pub(crate) fn apply_cursor_state(
    conn: &Connection,
) -> Result<CursorMigrationPlan, CursorCutoverError> {
    if conn.is_autocommit() {
        return Err(CursorCutoverError::Autocommit);
    }
    let classified = already_classified(conn)?;
    add_cursor_columns(conn)?;
    let plan = evaluate_cursor_migration(conn)?;
    for market in &plan.markets {
        if classified.markets.contains(&market.market_id) {
            continue;
        }
        write_market_cursor(conn, market)?;
    }
    for pool in &plan.pools {
        if classified.pools.contains(&pool.exchange_id) {
            continue;
        }
        write_pool_cursor(conn, pool)?;
    }
    Ok(plan)
}

/// Apply the typed cursor plan and drop the retired projection tables, inside the
/// caller's transaction — the production migration body (schema v11).
///
/// The order is the cutover's contract: add the cursor columns, classify every market
/// and exchange, write each classification, and only then drop
/// `RETIRED_PROJECTION_TABLES` — so a failed drop is a rollback, never a file holding
/// new columns without its legacy evidence. The stamp, the schema head, the run
/// registry, and every relational row are the caller's and are left alone.
///
/// The drops are `IF EXISTS` so a file that never carried the legacy tables (a fresh
/// standalone head, or one whose stamp was rewound) reaches the same schema instead of
/// refusing on a table it never had.
///
/// # Errors
///
/// Every condition [`apply_cursor_state`] reports, plus
/// [`CursorCutoverError::Drop`] when a retired table cannot be dropped. Every failure
/// leaves the outcome to the caller's rollback.
pub(crate) fn apply_cursor_cutover(
    conn: &Connection,
) -> Result<CursorMigrationPlan, CursorCutoverError> {
    let plan = apply_cursor_state(conn)?;
    for table in RETIRED_PROJECTION_TABLES {
        conn.execute(&format!("DROP TABLE IF EXISTS {table}"), [])
            .map_err(|cause| CursorCutoverError::Drop { table, cause })?;
    }
    Ok(plan)
}

/// The market and pool rows a previous run already classified, captured before
/// this step adds any column.
///
/// A relation that does not declare its origin column has classified nothing, so
/// its set is empty and every row is a candidate. A relation that declares it
/// states a decision on every row carrying a value — `unknown` included: that
/// value is a persisted reset requirement, not a blank to fill, so reclassifying
/// it from legacy evidence would silently upgrade a required reset into a
/// Forward claim. [`apply_cursor_state`] skips this whole set.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ClassifiedOrigins {
    markets: Vec<i64>,
    pools: Vec<i64>,
}

/// Capture the rows that already state a cursor origin, before any column this
/// step adds can manufacture one.
///
/// # Errors
///
/// [`CursorCutoverError::Evidence`] when the read fails.
fn already_classified(conn: &Connection) -> Result<ClassifiedOrigins, CursorCutoverError> {
    Ok(ClassifiedOrigins {
        markets: classified_ids(conn, "aave_v3_markets")?,
        pools: classified_ids(conn, "exchanges")?,
    })
}

/// The ids in `table` whose `cursor_origin` states a decision already; empty when
/// the table does not declare the column at all.
fn classified_ids(conn: &Connection, table: &'static str) -> Result<Vec<i64>, CursorCutoverError> {
    if !column_exists(conn, table, "cursor_origin")? {
        return Ok(Vec::new());
    }
    let sql = format!("SELECT id FROM {table} WHERE cursor_origin IS NOT NULL ORDER BY id");
    let mut statement = conn.prepare(&sql)?;
    let mut rows = statement.query([])?;
    let mut ids = Vec::new();
    while let Some(row) = rows.next()? {
        ids.push(row.get(0)?);
    }
    Ok(ids)
}

/// Add whichever cursor columns `conn`'s tables do not already declare.
fn add_cursor_columns(conn: &Connection) -> Result<(), CursorCutoverError> {
    for (column, ddl) in MARKET_CURSOR_DDL {
        add_column_if_absent(conn, "aave_v3_markets", column, ddl)?;
    }
    let (column, ddl) = EXCHANGE_CURSOR_DDL;
    add_column_if_absent(conn, "exchanges", column, ddl)
}

/// Add `column` to `table` when absent.
fn add_column_if_absent(
    conn: &Connection,
    table: &'static str,
    column: &'static str,
    ddl: &'static str,
) -> Result<(), CursorCutoverError> {
    if column_exists(conn, table, column)? {
        return Ok(());
    }
    conn.execute_batch(ddl)
        .map_err(|cause| CursorCutoverError::Schema { ddl, cause })
}

fn column_exists(
    conn: &Connection,
    table: &'static str,
    column: &'static str,
) -> Result<bool, CursorCutoverError> {
    let mut statement = conn
        .prepare(&format!("PRAGMA table_info({table})"))
        .map_err(|cause| CursorCutoverError::Schema {
            ddl: "PRAGMA table_info",
            cause,
        })?;
    let mut rows = statement
        .query([])
        .map_err(|cause| CursorCutoverError::Schema {
            ddl: "PRAGMA table_info",
            cause,
        })?;
    while let Some(row) = rows.next().map_err(|cause| CursorCutoverError::Schema {
        ddl: "PRAGMA table_info",
        cause,
    })? {
        let name: String = row.get(1).map_err(|cause| CursorCutoverError::Schema {
            ddl: "PRAGMA table_info",
            cause,
        })?;
        if name == column {
            return Ok(true);
        }
    }
    Ok(false)
}

fn write_market_cursor(
    conn: &Connection,
    update: &AaveMarketCursorUpdate,
) -> Result<(), CursorCutoverError> {
    let written = conn
        .execute(
            MARKET_CURSOR_WRITE,
            params![
                update.market_id,
                update.last_update_block,
                update.last_update_block_hash.map(rendered),
                update.origin().as_str(),
                update.observation.eligibility.as_str(),
                update.observation.observed_finalized,
                update.observation.observed_at_ms,
            ],
        )
        .map_err(|cause| CursorCutoverError::Write {
            table: "aave_v3_markets",
            id: update.market_id,
            cause,
        })?;
    one_row(written, "aave_v3_markets", update.market_id)
}

fn write_pool_cursor(
    conn: &Connection,
    update: &PoolExchangeCursorUpdate,
) -> Result<(), CursorCutoverError> {
    let written = conn
        .execute(
            EXCHANGE_CURSOR_WRITE,
            params![
                update.exchange_id,
                update.origin().as_str(),
                update.chain_id
            ],
        )
        .map_err(|cause| CursorCutoverError::Write {
            table: "exchanges",
            id: update.exchange_id,
            cause,
        })?;
    one_row(written, "exchanges", update.exchange_id)
}

fn one_row(written: usize, table: &'static str, id: i64) -> Result<(), CursorCutoverError> {
    if written == 1 {
        Ok(())
    } else {
        Err(CursorCutoverError::MissingRow { table, id })
    }
}
