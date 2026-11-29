//! The connector roster one chain's read transaction sees (M1.8k).
//!
//! The backrun connector index is built from four row populations that describe
//! one chain's tradeable graph: the V2 species rows (which carry the discovered
//! directional fees), every manifest V3 species' rows (which carry the fork's
//! fee and tick spacing), the V4 managed pools (which carry the pool hash, the
//! manager's `StateView`, and the hook address), and the rows of families the
//! index cannot type at all (keyed by the account a frame touches, so the
//! descriptor seam can name an unsupported family instead of dropping into an
//! unexplained no-candidate).
//!
//! Reading them as four independent loads let a boot assemble a roster from four
//! different database cuts, and the V3 population was a hand-listed fork table
//! in the consumer — the shape that once left Pancake/Sushi V3 pools invisible.
//! [`ConnectorRoster`] is one value read inside one transaction, so the four
//! populations belong to one cut by construction, and no consumer names a
//! subclass table.
//!
//! The rows stay as the database stores them (signed ids, stored address
//! strings) and the index does the domain projection: a row whose column does
//! not fit its target type is skipped and counted by the index, exactly as the
//! per-family loads did, so a single unrepresentable row never disables the
//! lane.
//!
//! No RPC is reachable from this module or the session it reads through: the
//! session carries the caller's `Observation` (or reports that the boot had
//! none) and hands out no provider.

use rusqlite::Connection;

use crate::discovery_read::{
    fetch_connector_v3_rows_on_conn, fetch_v2_discovery_rows_on_conn,
    fetch_v4_discovery_rows_on_conn, ConnectorV3Row, DiscoveryV2Row, DiscoveryV4Row,
};
use crate::read::{fetch_unsupported_pool_addresses_on_conn, UnsupportedPoolAddress};
use crate::read_session::ReadError;

/// One chain's complete connector roster, read inside one transaction.
///
/// The four populations are kept in the order their reads return them, which is
/// the order the index has always built its edges in: V2 rows ascending by
/// `pools.id`; V3 rows in manifest species order and then ascending
/// `pools.id`; V4 rows ascending by `managed_pools.id`; unsupported rows in
/// scan order (`pools` then `managed_pools`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectorRoster {
    chain_id: i64,
    v2: Vec<DiscoveryV2Row>,
    v3: Vec<ConnectorV3Row>,
    v4: Vec<DiscoveryV4Row>,
    unsupported: Vec<UnsupportedPoolAddress>,
}

impl ConnectorRoster {
    /// The chain every population was read for.
    #[must_use]
    pub const fn chain_id(&self) -> i64 {
        self.chain_id
    }

    /// Every discovered V2-family pool, ascending by `pools.id`.
    #[must_use]
    pub fn v2(&self) -> &[DiscoveryV2Row] {
        &self.v2
    }

    /// Every discovered V3-family pool: one row per V3 species in the manifest,
    /// ascending by `pools.id` within a species.
    #[must_use]
    pub fn v3(&self) -> &[ConnectorV3Row] {
        &self.v3
    }

    /// Every V4 managed pool, ascending by `managed_pools.id`.
    #[must_use]
    pub fn v4(&self) -> &[DiscoveryV4Row] {
        &self.v4
    }

    /// Every row of a family this roster's consumer cannot type.
    #[must_use]
    pub fn unsupported(&self) -> &[UnsupportedPoolAddress] {
        &self.unsupported
    }
}

/// The one roster body shared by every reader of these four populations.
///
/// # Errors
///
/// [`ReadError::Db`] when a query fails or a stored column does not decode.
pub(crate) fn connector_roster_on(
    connection: &Connection,
    chain_id: i64,
) -> Result<ConnectorRoster, ReadError> {
    Ok(ConnectorRoster {
        chain_id,
        v2: fetch_v2_discovery_rows_on_conn(connection, chain_id)?,
        v3: fetch_connector_v3_rows_on_conn(connection, chain_id)?,
        v4: fetch_v4_discovery_rows_on_conn(connection, chain_id)?,
        unsupported: fetch_unsupported_pool_addresses_on_conn(connection, chain_id)?,
    })
}
