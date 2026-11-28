//! The terminal cursor a read certifies: the Aave market's committed position,
//! cross-checked against the run registry's mirror.
//!
//! `aave_v3_markets.last_update_block` is where the market's committed state
//! ends — the height the last committed chunk reached — so it is the height every
//! read certifies, and `last_update_block_hash` is the block hash at that height.
//! `cursor_origin` is the completeness claim that decides whether either value
//! means anything. All three come from the same row in the same transaction, so
//! the position and its claim are never read apart.
//!
//! The registry record is the cross-check, not the authority: its mirrored
//! height, hash, and origin must name exactly the market's triple, so a mirror
//! that lags or disagrees fails closed instead of certifying a position only one
//! side names.

use alloy::primitives::B256;
use rusqlite::{params, Connection, OptionalExtension};

use crate::read_session::error::{CursorError, CursorSource, ReadError};
use crate::sync::lifecycle::CursorOrigin;
use crate::sync::registry::RunRecord;

const MARKET_CURSOR_READ: &str = "SELECT last_update_block, last_update_block_hash, \
     cursor_origin FROM aave_v3_markets WHERE id = ?1";

/// The three `aave_v3_markets` columns the cursor authority consists of, in read
/// order: the committed height, its hash, and the completeness claim.
type MarketRow = (Option<i64>, Option<String>, String);

/// The committed terminal cursor of one scope: the market's committed height,
/// the hash at that height, and the completeness claim the market carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct TerminalCursor {
    height: u64,
    hash: B256,
    origin: CursorOrigin,
}

impl TerminalCursor {
    /// The market's committed height.
    pub(super) const fn height(self) -> u64 {
        self.height
    }

    /// The block hash at the committed height.
    pub(super) const fn hash(self) -> B256 {
        self.hash
    }

    /// The completeness claim the market carries.
    pub(super) const fn origin(self) -> CursorOrigin {
        self.origin
    }
}

/// The committed terminal cursor of `market_id`, cross-checked against `record`.
///
/// `Ok(None)` when either side stores nothing, which a read door refuses as
/// `MissingCursor`.
///
/// # Errors
///
/// [`ReadError::Cursor`] when the market row is missing, a stored value is not an
/// exact position (a negative height, a hash that is not 32 bytes of hex, or the
/// zero hash), or the two sides disagree on the height, the hash, or the origin.
pub(super) fn read_terminal_cursor(
    connection: &Connection,
    market_id: i64,
    record: &RunRecord,
) -> Result<Option<TerminalCursor>, ReadError> {
    let market = read_market_cursor(connection, market_id)?;
    let (Some(market_height), Some(market_hash)) = (market.height, market.hash) else {
        return Ok(None);
    };
    let (Some(registry_height), Some(registry_hash)) =
        (record.cursor, record.cursor_hash.as_deref())
    else {
        return Ok(None);
    };
    let registry_height = u64::try_from(registry_height).map_err(|_| CursorError::Height {
        side: CursorSource::Registry,
        value: registry_height,
    })?;
    if registry_height != market_height {
        return Err(CursorError::HeightDisagreement {
            registry: registry_height,
            market: market_height,
        }
        .into());
    }
    let registry_hash = decode_hash(registry_hash, CursorSource::Registry)?;
    if registry_hash != market_hash {
        return Err(CursorError::HashDisagreement {
            registry: registry_hash,
            market: market_hash,
        }
        .into());
    }
    if record.cursor_origin != Some(market.origin) {
        return Err(CursorError::OriginDisagreement {
            registry: record.cursor_origin,
            market: market.origin,
        }
        .into());
    }
    Ok(Some(TerminalCursor {
        height: market_height,
        hash: market_hash,
        origin: market.origin,
    }))
}

/// The authoritative `aave_v3_markets` cursor of one market.
struct MarketCursor {
    height: Option<u64>,
    hash: Option<B256>,
    origin: CursorOrigin,
}

fn read_market_cursor(connection: &Connection, market_id: i64) -> Result<MarketCursor, ReadError> {
    let row: Option<MarketRow> = connection
        .query_row(MARKET_CURSOR_READ, params![market_id], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .optional()?;
    let Some((height, hash, origin)) = row else {
        return Err(CursorError::MissingMarket { market_id }.into());
    };
    Ok(MarketCursor {
        height: height
            .map(|value| {
                u64::try_from(value).map_err(|_| CursorError::Height {
                    side: CursorSource::Market,
                    value,
                })
            })
            .transpose()?,
        hash: hash
            .as_deref()
            .map(|value| decode_hash(value, CursorSource::Market))
            .transpose()?,
        origin: CursorOrigin::parse(&origin)?,
    })
}

fn decode_hash(value: &str, side: CursorSource) -> Result<B256, CursorError> {
    let malformed = || CursorError::Hash {
        side,
        value: value.to_string(),
    };
    let bytes = alloy::hex::decode(value).map_err(|_| malformed())?;
    if bytes.len() != 32 {
        return Err(malformed());
    }
    let hash = B256::from_slice(&bytes);
    if hash.is_zero() {
        return Err(CursorError::ZeroHash { side });
    }
    Ok(hash)
}
