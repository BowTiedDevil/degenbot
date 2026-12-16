//! The durable discovery-state store for one exchange: whether its scan ever
//! began at genesis and the frontier of the last verified scan.
//!
//! A row exists when the exchange has a verified scan frontier or a genesis
//! claim; an absent row means never scanned with no claim. The two fields are
//! independent: the frontier writer only moves the scanned triple, and the
//! claim writer only sets `covered_from_genesis`, so a crash between their
//! commits leaves the other dimension intact.
//!
//! Every read and write door is qualified by `(chain_id, exchange_id)` and
//! validates the exchange row in the same transaction. A wrong-chain or absent
//! exchange is the typed `DbError::MissingRow` refusal and writes nothing.

use alloy::primitives::B256;
use rusqlite::{params, Connection, OptionalExtension};

use crate::error::DbError;
use crate::sync::pool_sync::{BlockCoordinate, ScanFrontier, ScanFrontierOrigin};

/// The discovery-state classification shared by status readers and tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscoveryState {
    /// The exchange exists but has no discovery-state row yet.
    NeverScanned,
    /// The exchange claims genesis coverage and has no scanned frontier.
    ClaimOnly,
    /// A row exists with no claim and no scanned frontier.
    FrontierUnavailable,
    /// A verified scan frontier is stored; the claim may be true or false.
    Scanned {
        /// Whether the exchange also claims genesis coverage.
        covered_from_genesis: bool,
        /// The last verified scanned coordinate.
        coordinate: BlockCoordinate,
        /// The provenance of the frontier's verified interval.
        origin: ScanFrontierOrigin,
    },
}

impl DiscoveryState {
    /// The stable spelling status surfaces render.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::NeverScanned => "never_scanned",
            Self::ClaimOnly => "claim_only",
            Self::FrontierUnavailable => "frontier_unavailable",
            Self::Scanned { .. } => "scanned",
        }
    }

    /// Whether this state states the ADR-120 genesis-coverage claim.
    #[must_use]
    pub const fn covered_from_genesis(self) -> bool {
        match self {
            Self::ClaimOnly => true,
            Self::Scanned {
                covered_from_genesis,
                ..
            } => covered_from_genesis,
            Self::NeverScanned | Self::FrontierUnavailable => false,
        }
    }

    /// The stored scan frontier, when one exists.
    #[must_use]
    pub const fn frontier(self) -> Option<ScanFrontier> {
        match self {
            Self::Scanned {
                coordinate, origin, ..
            } => Some(ScanFrontier::new(coordinate, origin)),
            Self::NeverScanned | Self::ClaimOnly | Self::FrontierUnavailable => None,
        }
    }
}

struct StoredDiscovery {
    covered_from_genesis: bool,
    scanned_block: Option<i64>,
    scanned_hash: Option<String>,
    scanned_origin: Option<String>,
}

/// The discovery state of `exchange_id` on `chain_id`.
///
/// # Errors
///
/// `DbError::MissingRow` when the exchange row is absent or on another chain;
/// `DbError::Decode` when a stored scanned triple does not decode.
pub fn discovery_state_on_conn(
    conn: &Connection,
    chain_id: i64,
    exchange_id: i64,
) -> Result<DiscoveryState, DbError> {
    let Some(stored) = read_stored_on_conn(conn, chain_id, exchange_id)? else {
        return Ok(DiscoveryState::NeverScanned);
    };
    let claim = stored.covered_from_genesis;
    match (
        stored.scanned_block,
        stored.scanned_hash.as_deref(),
        stored.scanned_origin.as_deref(),
    ) {
        (None, None, None) if claim => Ok(DiscoveryState::ClaimOnly),
        (None, None, None) => Ok(DiscoveryState::FrontierUnavailable),
        (Some(block), Some(hash), Some(origin)) => {
            let block_number = u64::try_from(block).map_err(|_| {
                DbError::Decode(format!(
                    "discovery frontier block {block} for exchange {exchange_id} is not a block height"
                ))
            })?;
            let coordinate_hash = hash.parse::<B256>().map_err(|_| {
                DbError::Decode(format!(
                    "discovery frontier hash {hash:?} for exchange {exchange_id} is not a block hash"
                ))
            })?;
            let parsed_origin = ScanFrontierOrigin::parse(origin).ok_or_else(|| {
                DbError::Decode(format!(
                    "unknown discovery frontier origin {origin:?} for exchange {exchange_id}"
                ))
            })?;
            Ok(DiscoveryState::Scanned {
                covered_from_genesis: claim,
                coordinate: BlockCoordinate::new(block_number, coordinate_hash),
                origin: parsed_origin,
            })
        }
        _ => Err(DbError::Decode(format!(
            "exchange {exchange_id} discovery state stores a partial scanned triple"
        ))),
    }
}

fn read_stored_on_conn(
    conn: &Connection,
    chain_id: i64,
    exchange_id: i64,
) -> Result<Option<StoredDiscovery>, DbError> {
    let row: Option<(Option<i64>, Option<i64>, Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT d.covered_from_genesis, d.scanned_block, d.scanned_hash, d.scanned_origin \
             FROM exchanges e \
             LEFT JOIN exchange_discovery_state d ON d.exchange_id = e.id \
             WHERE e.chain_id = ?1 AND e.id = ?2",
            params![chain_id, exchange_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?;
    let Some((claim, scanned_block, scanned_hash, scanned_origin)) = row else {
        return Err(DbError::MissingRow(format!(
            "exchanges id={exchange_id} chain={chain_id} (discovery state read)"
        )));
    };
    let Some(claim) = claim else {
        return Ok(None);
    };
    Ok(Some(StoredDiscovery {
        covered_from_genesis: claim == 1,
        scanned_block,
        scanned_hash,
        scanned_origin,
    }))
}

/// Read the verified scan frontier for `(chain_id, exchange_id)`, or `None`
/// when the exchange has no scanned triple yet.
///
/// # Errors
///
/// `DbError::MissingRow` for an absent or wrong-chain exchange; a decode
/// failure for a malformed stored triple.
pub fn read_frontier_on_conn(
    conn: &Connection,
    chain_id: i64,
    exchange_id: i64,
) -> Result<Option<ScanFrontier>, DbError> {
    Ok(discovery_state_on_conn(conn, chain_id, exchange_id)?.frontier())
}

/// Record that `exchange_id`'s discovery scan began at genesis. The claim
/// writer only touches `covered_from_genesis`, preserving any scanned triple.
///
/// # Errors
///
/// `DbError::MissingRow` when no row of `chain_id` carries `exchange_id`;
/// the write reaches no row and creates none.
pub fn mark_covered_on_conn(
    conn: &Connection,
    chain_id: i64,
    exchange_id: i64,
) -> Result<(), DbError> {
    let changed = conn.execute(
        "INSERT INTO exchange_discovery_state (exchange_id, covered_from_genesis) \
         SELECT e.id, 1 FROM exchanges e WHERE e.id = ?1 AND e.chain_id = ?2 \
         ON CONFLICT(exchange_id) DO UPDATE SET covered_from_genesis = 1",
        params![exchange_id, chain_id],
    )?;
    if changed == 0 {
        return Err(DbError::MissingRow(format!(
            "exchanges id={exchange_id} chain={chain_id} (discovery coverage record)"
        )));
    }
    Ok(())
}

/// Whether `exchange_id`'s discovery has ever begun at genesis.
///
/// # Errors
///
/// `DbError::MissingRow` when no row of `chain_id` carries `exchange_id`.
pub(crate) fn covers_genesis_on_conn(
    conn: &Connection,
    chain_id: i64,
    exchange_id: i64,
) -> Result<bool, DbError> {
    Ok(discovery_state_on_conn(conn, chain_id, exchange_id)?.covered_from_genesis())
}

/// Write the frontier triple only. An absent row is inserted with the schema
/// default `covered_from_genesis = 0`; a conflict update leaves any claim
/// intact.
///
/// # Errors
///
/// `DbError::MissingRow` when no row of `chain_id` carries `exchange_id`;
/// the guarded insert writes nothing.
pub fn write_frontier_on_conn(
    conn: &Connection,
    chain_id: i64,
    exchange_id: i64,
    frontier: ScanFrontier,
) -> Result<(), DbError> {
    let block = crate::integer_column::integer_column(frontier.coordinate().block_number())?;
    let hash = frontier.coordinate().block_hash().to_string();
    let origin = frontier.origin().as_str();
    let changed = conn.execute(
        "INSERT INTO exchange_discovery_state \
         (exchange_id, scanned_block, scanned_hash, scanned_origin) \
         SELECT e.id, ?3, ?4, ?5 FROM exchanges e WHERE e.id = ?1 AND e.chain_id = ?2 \
         ON CONFLICT(exchange_id) DO UPDATE SET \
           scanned_block = excluded.scanned_block, \
           scanned_hash = excluded.scanned_hash, \
           scanned_origin = excluded.scanned_origin",
        params![exchange_id, chain_id, block, hash, origin],
    )?;
    if changed == 0 {
        return Err(DbError::MissingRow(format!(
            "exchanges id={exchange_id} chain={chain_id} (discovery frontier record)"
        )));
    }
    Ok(())
}
