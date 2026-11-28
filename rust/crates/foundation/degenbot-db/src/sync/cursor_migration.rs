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
//! # The cutover's contract
//!
//! The plan is the complete write set for the cursor columns: applying it writes
//! exactly `last_update_block`, `last_update_block_hash`, and `cursor_origin` per
//! Aave market plus the `NotEvaluated`/NULL continuous defaults, and `cursor_origin`
//! per exchange. Every relational row and every run-registry row survives untouched —
//! no run history is fabricated — and only then does the same transaction drop
//! [`RETIRED_PROJECTION_TABLES`].

use alloy::primitives::B256;
use degenbot_core::canonical_head::ChainAnchor;
use rusqlite::{params, Connection, OptionalExtension};

use crate::projection::{read_projection_cursor_on_conn, ProjectionError};
use crate::sync::{ContinuousObservation, CursorOrigin};

#[cfg(test)]
mod tests;

/// The fifteen legacy projection-persistence tables the cutover drops, in
/// foreign-key-safe order (checkpoint children, checkpoint parent, cursor, journal,
/// generations, then the two anchor families).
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
    "aave_v3_block_anchors",
    "aave_v3_transaction_anchors",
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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PoolCursorEvidence {
    /// A NULL marker: a bootstrap start.
    ColdBoot,
    /// A non-NULL marker: forward progress with no hash requirement.
    Forward,
    /// A marker that is not a block height.
    Unknown(UnknownReason),
}

impl PoolCursorEvidence {
    /// The cursor origin this evidence installs.
    #[must_use]
    pub(crate) const fn origin(self) -> CursorOrigin {
        match self {
            Self::ColdBoot => CursorOrigin::ColdBoot,
            Self::Forward => CursorOrigin::Forward,
            Self::Unknown(_) => CursorOrigin::Unknown,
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
/// [`ProjectionError::Sqlite`] when a read fails. Malformed evidence is a
/// classification ([`UnknownReason`]), never an error: the migration's job is to
/// decide what the database can prove about itself.
pub(crate) fn evaluate_cursor_migration(
    conn: &Connection,
) -> Result<CursorMigrationPlan, ProjectionError> {
    let mut markets = Vec::new();
    for (market_id, chain_id, numeric) in market_claims(conn)? {
        markets.push(evaluate_market(conn, market_id, chain_id, numeric)?);
    }
    let pools = exchange_markers(conn)?
        .into_iter()
        .map(|(exchange_id, chain_id, marker)| evaluate_exchange(exchange_id, chain_id, marker))
        .collect();
    Ok(CursorMigrationPlan { markets, pools })
}

fn market_claims(conn: &Connection) -> Result<Vec<MarketClaim>, ProjectionError> {
    let mut statement =
        conn.prepare("SELECT id, chain_id, last_update_block FROM aave_v3_markets ORDER BY id")?;
    let mut rows = statement.query([])?;
    let mut claims = Vec::new();
    while let Some(row) = rows.next()? {
        claims.push((row.get(0)?, row.get(1)?, row.get(2)?));
    }
    Ok(claims)
}

fn exchange_markers(conn: &Connection) -> Result<Vec<ExchangeMarker>, ProjectionError> {
    let mut statement =
        conn.prepare("SELECT id, chain_id, last_update_block FROM exchanges ORDER BY id")?;
    let mut rows = statement.query([])?;
    let mut markers = Vec::new();
    while let Some(row) = rows.next()? {
        markers.push((row.get(0)?, row.get(1)?, row.get(2)?));
    }
    Ok(markers)
}

fn evaluate_market(
    conn: &Connection,
    market_id: i64,
    chain_id: i64,
    numeric: Option<i64>,
) -> Result<AaveMarketCursorUpdate, ProjectionError> {
    let Some(chain) = chain_of(chain_id) else {
        return Ok(unknown(
            market_id,
            numeric,
            UnknownReason::MalformedIdentity,
        ));
    };
    let cursor = match read_projection_cursor_on_conn(conn, market_id) {
        Ok(cursor) => cursor,
        Err(ProjectionError::Decode(_)) => {
            return Ok(unknown(
                market_id,
                numeric,
                UnknownReason::MalformedIdentity,
            ));
        }
        Err(error) => return Err(error),
    };
    let Some(cursor) = cursor else {
        return Ok(if numeric.is_none() {
            cold_boot(market_id)
        } else {
            unknown(market_id, numeric, UnknownReason::MissingExactCursor)
        });
    };
    let position = cursor.position.anchor();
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
        Some(marker) if marker >= 0 => PoolCursorEvidence::Forward,
        Some(_) => PoolCursorEvidence::Unknown(UnknownReason::MalformedIdentity),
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
) -> Result<AaveMarketCursorUpdate, ProjectionError> {
    let stored = i64::try_from(height)
        .map_err(|_| ProjectionError::Decode(format!("forward cursor height {height}")))?;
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

fn chain_column(chain: u64) -> Result<i64, ProjectionError> {
    i64::try_from(chain).map_err(|_| ProjectionError::Decode(format!("chain id {chain}")))
}

fn index_column(value: u64, what: &str) -> Result<i64, ProjectionError> {
    i64::try_from(value).map_err(|_| ProjectionError::Decode(format!("{what} {value}")))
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
) -> Result<Option<(i64, String)>, ProjectionError> {
    conn.query_row(
        "SELECT block_number, parent_hash FROM aave_v3_block_anchors \
         WHERE chain_id = ?1 AND block_hash = ?2",
        params![chain_column(chain)?, rendered(hash)],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .optional()
    .map_err(ProjectionError::from)
}

fn exact_anchor_state(
    conn: &Connection,
    chain: u64,
    position: ChainAnchor,
) -> Result<ExactAnchorState, ProjectionError> {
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
) -> Result<RangeEnd, ProjectionError> {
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
) -> Result<bool, ProjectionError> {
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
) -> Result<Option<UnknownReason>, ProjectionError> {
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
