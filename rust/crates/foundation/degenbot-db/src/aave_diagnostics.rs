//! The Aave operational read boundary: the diagnostic doors a completed market
//! is inspected through (ADR-112 D2/D4, M1.8l).
//!
//! An operator's read of a committed Aave market is never one statement. The
//! console's arms resolve a market by its natural key, count what a purge would
//! remove across eleven relations, hash ten tables into one record, or resolve an
//! account and then its positions — and each of those is one fact about one
//! market state. Read as independent handles they are facts from independent
//! instants, so a purge plan can count one market's rows under another market's
//! identity and a position report can pair a user row with another instant's
//! balances.
//!
//! Every door below is one operation on [`AaveUpdaterDb`], and each owns ONE
//! deferred `SQLite` read transaction for its whole body
//! ([`AaveUpdaterDb::read_snapshot`]): the multi-query bodies run their
//! statements against one snapshot, and the transaction is rolled back before the
//! door returns, so no caller holds a transaction, a connection, or a snapshot.
//! The bodies are the reads the substrate already owns — the market row, the
//! active catalog, the purge plan and the row it counts for, the completed-market
//! digest, and the account position reads — so a typed answer and a raw one
//! cannot drift.
//!
//! No door acquires an `Observation`, builds a provider, or reads the chain: these
//! are reads of committed local state, so the console's lazy behavior (an RPC
//! transport is built only by the arms that write) is unchanged.
//!
//! # What these doors deliberately have no door to
//!
//! A multi-query read is coherent because the transaction is the door's, not the
//! caller's. Neither spelling of a caller-owned read exists:
//!
//! ```compile_fail
//! use degenbot_db::aave_updater::AaveUpdaterDb;
//! use degenbot_db::{DbError, MarketDigest};
//! use rusqlite::Connection;
//!
//! fn digest_on_a_caller_connection(
//!     handle: &AaveUpdaterDb<'_>,
//!     connection: &Connection,
//! ) -> Result<MarketDigest, DbError> {
//!     handle.market_digest_on(connection, 1, None)
//! }
//! ```
//!
//! ```compile_fail
//! use degenbot_db::aave_updater::AaveUpdaterDb;
//!
//! fn transaction(handle: &AaveUpdaterDb<'_>) {
//!     let _transaction = handle.transaction();
//! }
//! ```
//!
//! The refusals above name absent methods rather than absent types: the
//! constructors in [`crate::aave_updater`] and the typed doors documented here
//! are the whole surface.

use rusqlite::Connection;

use crate::aave::{AaveCollateralPositionRecord, AaveDebtPositionRecord};
use crate::aave_updater::AaveUpdaterDb;
use crate::connection::DegenbotDb;
use crate::digest::{aave_market_digest_for, MarketDigest};
use crate::error::DbError;
use crate::rows::{AaveV3MarketRow, AaveV3UserRow};
#[cfg(any(test, feature = "writer"))]
use crate::write::AaveMarketPurgeCount;

/// One address's answer in one named market.
///
/// The two absences are answers, not refusals: a `(chain, name)` that names no
/// market row and a market holding no row for the address are different operator
/// facts, and the console renders them differently.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AavePositionLookup {
    /// The `(chain_id, name)` pair names no market row.
    NoMarket,
    /// The market exists; it holds no account row for the address.
    NoAccount,
    /// The account and its positions, read in one snapshot.
    Account(AaveUserPositions),
}

/// One market's purge plan: the market row the natural key named and the
/// per-relation counts a purge of it would remove, read in one snapshot.
#[cfg(any(test, feature = "writer"))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AaveMarketPurgePlan {
    market: AaveV3MarketRow,
    counts: Vec<AaveMarketPurgeCount>,
}

#[cfg(any(test, feature = "writer"))]
impl AaveMarketPurgePlan {
    /// The market row the plan purges.
    #[must_use]
    pub const fn market(&self) -> &AaveV3MarketRow {
        &self.market
    }

    /// The per-relation counts, in purge order with the GHO row last.
    #[must_use]
    pub fn counts(&self) -> &[AaveMarketPurgeCount] {
        &self.counts
    }
}

/// One Aave account's rows: the user row and the collateral and debt positions
/// its health factor is computed from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AaveUserPositions {
    user: AaveV3UserRow,
    collateral: Vec<AaveCollateralPositionRecord>,
    debt: Vec<AaveDebtPositionRecord>,
}

impl AaveUserPositions {
    /// The account's user row, carrying the market and address it was read for.
    #[must_use]
    pub const fn user(&self) -> &AaveV3UserRow {
        &self.user
    }

    /// The account's collateral positions, in row order.
    #[must_use]
    pub fn collateral(&self) -> &[AaveCollateralPositionRecord] {
        &self.collateral
    }

    /// The account's debt positions, in row order.
    #[must_use]
    pub fn debt(&self) -> &[AaveDebtPositionRecord] {
        &self.debt
    }
}

impl AaveUpdaterDb<'_> {
    /// The market row `(chain_id, name)` names, or `None` when the pair is not
    /// registered.
    ///
    /// # Errors
    ///
    /// [`DbError::Sqlite`] on a query failure.
    pub fn market(&self, chain_id: i64, name: &str) -> Result<Option<AaveV3MarketRow>, DbError> {
        self.read_snapshot(|connection| {
            DegenbotDb::fetch_aave_market_by_name_on_conn(connection, chain_id, name)
        })
    }

    /// Every active market whose name contains `aave`, ordered by
    /// `(chain_id, id)`: the update walk's worklist.
    ///
    /// # Errors
    ///
    /// [`DbError::Sqlite`] on a query failure.
    pub fn active_markets(&self) -> Result<Vec<AaveV3MarketRow>, DbError> {
        self.read_snapshot(DegenbotDb::fetch_active_aave_markets_on_conn)
    }

    /// The purge plan of the market `(chain_id, name)` names: the market row and
    /// the per-relation row counts a purge of it would remove, in purge order
    /// with the GHO row last — the `--dry-run` plan.
    ///
    /// `None` when the pair names no market row. The counts are the purge plan's
    /// own, so they live beside the plan in the write substrate; the row resolves
    /// first and every `COUNT` afterwards counts for THAT market, all of it in
    /// this door's one snapshot, so a purge plan can neither count another
    /// market's rows nor straddle two instants.
    ///
    /// # Errors
    ///
    /// [`DbError::Sqlite`] on a query failure.
    #[cfg(any(test, feature = "writer"))]
    pub fn purge_plan(
        &self,
        chain_id: i64,
        name: &str,
    ) -> Result<Option<AaveMarketPurgePlan>, DbError> {
        self.read_snapshot(|connection| {
            let Some(market) =
                DegenbotDb::fetch_aave_market_by_name_on_conn(connection, chain_id, name)?
            else {
                return Ok(None);
            };
            let counts = DegenbotDb::count_aave_market_rows_on_conn(connection, market.id)?;
            Ok(Some(AaveMarketPurgePlan { market, counts }))
        })
    }

    /// The completed-market record of `market_name` on `chain_id`: the market
    /// facts plus the ten table digests, read in one snapshot.
    ///
    /// `None` selects the chain's only market, and refuses [`DbError::Decode`]
    /// when the chain registers several, exactly as the digest writer does.
    ///
    /// # Errors
    ///
    /// [`DbError::MissingRow`] when no market row matches the selection,
    /// [`DbError::Decode`] when it matches several or a table's canonical
    /// serialization does not define a column's type, and [`DbError::Sqlite`] on
    /// query failures.
    pub fn market_digest(
        &self,
        chain_id: i64,
        market_name: Option<&str>,
    ) -> Result<MarketDigest, DbError> {
        self.read_snapshot(|connection| {
            aave_market_digest_for(connection, Some(chain_id), market_name)
        })
    }

    /// One address's positions in the market `(chain_id, market_name)` names,
    /// read in one snapshot: the market row, the account row, and the account's
    /// collateral and debt positions cannot straddle two instants.
    ///
    /// The address is compared against the stored (checksummed) string, as the
    /// substrate's read does.
    ///
    /// # Errors
    ///
    /// [`DbError::Sqlite`] on a query failure.
    pub fn account_positions(
        &self,
        chain_id: i64,
        market_name: &str,
        user_address: &str,
    ) -> Result<AavePositionLookup, DbError> {
        self.read_snapshot(|connection| {
            account_positions_on(connection, chain_id, market_name, user_address)
        })
    }
}

/// The one account-lookup body: the market resolves first, then the account, and
/// every later read is for that resolved account.
///
/// # Errors
///
/// [`DbError::Sqlite`] on a query failure.
fn account_positions_on(
    connection: &Connection,
    chain_id: i64,
    market_name: &str,
    user_address: &str,
) -> Result<AavePositionLookup, DbError> {
    let Some(market) =
        DegenbotDb::fetch_aave_market_by_name_on_conn(connection, chain_id, market_name)?
    else {
        return Ok(AavePositionLookup::NoMarket);
    };
    let Some(user) =
        DegenbotDb::fetch_aave_user_by_address_on_conn(connection, market.id, user_address)?
    else {
        return Ok(AavePositionLookup::NoAccount);
    };
    Ok(AavePositionLookup::Account(AaveUserPositions {
        collateral: DegenbotDb::fetch_aave_collateral_positions_on_conn(connection, user.id)?,
        debt: DegenbotDb::fetch_aave_debt_positions_on_conn(connection, user.id)?,
        user,
    }))
}

#[cfg(test)]
#[expect(clippy::unwrap_used, clippy::panic)]
mod tests {
    use std::path::Path;

    use rusqlite::params;
    use tempfile::TempDir;

    use super::*;

    const ACCOUNT: &str = "0x1111111111111111111111111111111111111111";
    const MARKET: &str = "Aave Ethereum Market";

    /// Three committed markets and one funded account: market 1 is the ETF
    /// market an operator inspects, market 2 is the same chain's inactive
    /// second market, market 3 is another chain's active market, and market 4 is
    /// an ACTIVE market that is not an Aave market at all.
    fn seed(path: &Path) {
        let (db, _state) = DegenbotDb::open_for_writes(path).unwrap();
        let conn = db.lock();
        conn.execute(
            "INSERT INTO aave_v3_markets (id, chain_id, name, active, last_update_block) \
             VALUES (1, 1, ?1, 1, 500), \
                    (2, 1, 'Aave Second Market', 0, NULL), \
                    (3, 2, 'Aave Polygon Market', 1, 700), \
                    (4, 1, 'Compound Market', 1, 100)",
            params![MARKET],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO erc20_tokens (id, chain, address, symbol) \
             VALUES (1, 1, '0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48', 'USDC')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO aave_v3_assets (id, market_id, underlying_asset_id, a_token_id, \
              a_token_revision, v_token_id, v_token_revision, liquidity_index, \
              liquidity_rate, borrow_index, borrow_rate) \
             VALUES (1, 1, 1, 1, 0, 1, 0, '1', '0', '1', '0')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO aave_v3_users (id, market_id, address, e_mode, gho_discount, \
              stk_aave_balance, isolation_mode_collateral_asset_id, isolation_mode_debt) \
             VALUES (1, 1, ?1, 0, 0, NULL, NULL, '0')",
            params![ACCOUNT],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO aave_v3_collateral_positions (id, user_id, asset_id, balance, last_index) \
             VALUES (1, 1, 1, '1000', '1')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO aave_v3_debt_positions (id, user_id, asset_id, balance, last_index) \
             VALUES (1, 1, 1, '500', '1')",
            [],
        )
        .unwrap();
    }

    fn fixture() -> (TempDir, std::path::PathBuf) {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("diagnostics.db");
        seed(&path);
        (dir, path)
    }

    #[test]
    fn the_market_lookup_answers_its_row_and_misses_every_other_key() {
        let (_dir, path) = fixture();
        let (handle, _state) = AaveUpdaterDb::open_read_only(&path).unwrap();

        let market = handle.market(1, MARKET).unwrap().unwrap();
        assert_eq!(market.id, 1);
        assert_eq!(market.chain_id, 1);
        assert!(market.active);
        assert_eq!(market.last_update_block, Some(500));

        assert!(
            handle.market(2, MARKET).unwrap().is_none(),
            "the lookup keys on the chain as well as the name"
        );
        assert!(
            handle.market(1, "Aave Absent Market").unwrap().is_none(),
            "an unregistered name is an answer, not a refusal"
        );
    }

    #[test]
    fn the_active_catalog_keeps_only_active_aave_markets_in_catalog_order() {
        let (_dir, path) = fixture();
        let (handle, _state) = AaveUpdaterDb::open_read_only(&path).unwrap();

        let catalog: Vec<(i64, i64)> = handle
            .active_markets()
            .unwrap()
            .into_iter()
            .map(|market| (market.chain_id, market.id))
            .collect();
        assert_eq!(
            catalog,
            vec![(1, 1), (2, 3)],
            "inactive and non-Aave markets are not the update walk's worklist"
        );
    }

    #[test]
    fn the_purge_plan_answers_the_market_and_its_counts_together() {
        let (_dir, path) = fixture();
        let (handle, _state) = AaveUpdaterDb::open_read_only(&path).unwrap();
        let (db, _state) = DegenbotDb::open(&path).unwrap();

        let plan = handle.purge_plan(1, MARKET).unwrap().unwrap();
        assert_eq!(
            *plan.market(),
            handle.market(1, MARKET).unwrap().unwrap(),
            "the plan carries the row it counted for"
        );
        assert_eq!(
            plan.counts(),
            db.count_aave_market_rows(plan.market().id).unwrap(),
            "the typed plan is the purge's own counts, relation for relation"
        );
        assert_eq!(
            plan.counts()
                .iter()
                .find(|count| count.table == "aave_v3_collateral_positions")
                .map(|count| count.rows),
            Some(1)
        );
        assert_eq!(
            plan.counts().last().map(|count| count.table),
            Some("aave_gho_tokens"),
            "the GHO clear is the plan's last relation"
        );
        assert!(
            handle
                .purge_plan(1, "Aave Absent Market")
                .unwrap()
                .is_none(),
            "an unregistered market has no plan"
        );
        assert!(
            handle.lock().is_autocommit(),
            "the plan's one read transaction is closed before it answers"
        );
    }

    #[test]
    fn the_market_digest_is_the_substrates_digest() {
        let (_dir, path) = fixture();
        let (handle, _state) = AaveUpdaterDb::open_read_only(&path).unwrap();
        let (db, _state) = DegenbotDb::open(&path).unwrap();

        let typed = handle.market_digest(1, Some(MARKET)).unwrap();
        let raw = aave_market_digest_for(&db.lock(), Some(1), Some(MARKET)).unwrap();
        assert_eq!(
            typed, raw,
            "the digest bytes, the table order, and the natural-key ordering are the writer's"
        );
        assert_eq!(typed.market.name, MARKET);
        assert_eq!(typed.tables.len(), 10);

        assert!(
            matches!(handle.market_digest(1, None), Err(DbError::Decode(_))),
            "a chain with several markets needs the market named"
        );
        assert!(matches!(
            handle.market_digest(9, Some(MARKET)),
            Err(DbError::MissingRow(_))
        ));
    }

    #[test]
    fn an_account_lookup_answers_its_positions_in_one_snapshot() {
        let (_dir, path) = fixture();
        let (handle, _state) = AaveUpdaterDb::open_read_only(&path).unwrap();

        let AavePositionLookup::Account(account) =
            handle.account_positions(1, MARKET, ACCOUNT).unwrap()
        else {
            panic!("the seeded market holds the seeded account");
        };
        assert_eq!(account.user().id, 1);
        assert_eq!(account.user().market_id, 1);
        assert_eq!(
            account
                .collateral()
                .iter()
                .map(|position| {
                    (
                        position.underlying_symbol.as_deref(),
                        position.balance.to_string(),
                    )
                })
                .collect::<Vec<_>>(),
            vec![(Some("USDC"), "1000".to_string())]
        );
        assert_eq!(
            account
                .debt()
                .iter()
                .map(|position| position.balance.to_string())
                .collect::<Vec<_>>(),
            vec!["500".to_string()]
        );
    }

    #[test]
    fn the_two_absences_are_distinct_answers() {
        let (_dir, path) = fixture();
        let (handle, _state) = AaveUpdaterDb::open_read_only(&path).unwrap();

        assert_eq!(
            handle
                .account_positions(1, "Aave Absent Market", ACCOUNT)
                .unwrap(),
            AavePositionLookup::NoMarket
        );
        assert_eq!(
            handle
                .account_positions(1, MARKET, "0x2222222222222222222222222222222222222222")
                .unwrap(),
            AavePositionLookup::NoAccount
        );
    }

    #[test]
    fn a_diagnostic_read_releases_its_snapshot_before_it_returns() {
        let (_dir, path) = fixture();
        let (handle, _state) = AaveUpdaterDb::open(&path).unwrap();

        handle.market_digest(1, Some(MARKET)).unwrap();
        handle.account_positions(1, MARKET, ACCOUNT).unwrap();
        handle.purge_plan(1, MARKET).unwrap();

        assert!(
            handle.lock().is_autocommit(),
            "each door rolls its one read transaction back before it answers"
        );
    }
}
