//! Aave Pool-event direct writers: reserve data/init, upgrades, contract rows.

use super::util::existing_row_id;
use super::{params, DbError, DegenbotDb, OptionalExtension};
use crate::identity::{create_identity_row_on_conn, IdentityTable};

/// Lookup `aave_v3_assets.id` by the `(market_id, underlying_asset_id)`
/// natural key. The `ReserveInitialized` get-or-create path's existing-row
/// probe.
fn existing_aave_v3_asset(
    conn: &rusqlite::Connection,
    market_id: i64,
    underlying_asset_id: i64,
) -> Result<Option<i64>, DbError> {
    existing_row_id(
        conn,
        "SELECT id FROM aave_v3_assets \
         WHERE market_id = ?1 AND underlying_asset_id = ?2",
        params![market_id, underlying_asset_id],
    )
}
impl DegenbotDb {
    /// Set the `aave_v3_markets.last_update_block` stamp for `market_id`.
    /// This is the Aave-updater chunk loop's end-of-chunk stamp, the mirror of
    /// [`DegenbotDb::set_exchange_last_update_block_on_conn`] for the pool
    /// loop. Callable on the chunk's `Transaction` (the write-module
    /// connection seam) so on rollback the stamp does NOT advance and a
    /// restart re-processes the chunk clean.
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] on a query failure.
    pub(crate) fn set_market_last_update_block_on_conn(
        conn: &rusqlite::Connection,
        market_id: i64,
        block: i64,
    ) -> Result<(), DbError> {
        conn.execute(
            "UPDATE aave_v3_markets SET last_update_block = ?1 WHERE id = ?2",
            params![block, market_id],
        )?;
        Ok(())
    }

    /// Stamp `market_id`'s deployment block AND establish the cold-boot cursor
    /// triple: `cursor_origin = 'cold_boot'`, no terminal hash, and the
    /// continuous observation cleared.
    ///
    /// This is the activation/reset write, never a chunk write: a chunk advances a
    /// Forward cursor through the backfill capability, so it must not move the
    /// origin. A cold-boot row claims no completeness — the forward driver's start
    /// is the deployment block itself — and this triple is what makes a freshly
    /// activated or reset market usable.
    ///
    /// The numeric column keeps the deployment stamp as the "activated here" marker
    /// the operator surface reads; it is not a completeness claim.
    ///
    /// # Errors
    ///
    /// Returns [`DbError::MissingRow`] when no market row matches, or
    /// [`DbError::Sqlite`] on a query failure.
    pub(crate) fn set_market_cold_boot_cursor_on_conn(
        conn: &rusqlite::Connection,
        market_id: i64,
        deployment_block: i64,
    ) -> Result<(), DbError> {
        let updated = conn.execute(
            "UPDATE aave_v3_markets SET last_update_block = ?1, last_update_block_hash = NULL, \
             cursor_origin = 'cold_boot', continuous_eligibility = 'not_evaluated', \
             continuous_observed_finalized = NULL, continuous_observed_at_ms = NULL \
             WHERE id = ?2",
            params![deployment_block, market_id],
        )?;
        if updated == 0 {
            return Err(DbError::MissingRow(format!(
                "aave_v3_markets id={market_id} (cold-boot cursor)"
            )));
        }
        Ok(())
    }

    // ── Pool-event direct writer ──────────────────────────────
    //
    // The one Aave V3 Pool event that writes a DB row directly:
    // `ReserveInitialized` (asset row seed). The other Pool events
    // (Supply/Borrow/Repay/Withdraw/LiquidationCall/MintedToTreasury/
    // DeficitCreated) do NOT write DB rows directly — the parser consumes them
    // to GROUP ScaledToken events, whose balance mutations the canonical delta
    // writer owns; `ReserveDataUpdated`'s index/rate writes ride the chunk
    // substrate's batched flush.

    conn_writer! {
        /// Seed the `aave_v3_assets` row for a freshly-initialized reserve.
        /// Get-or-create on `(market_id, underlying_asset_id)`:
        /// - **create** — insert `a_token_id`/`a_token_revision`/`v_token_id`/
        ///   `v_token_revision`/`price_source` + the zero defaults
        ///   (`liquidity_index='0'`/`liquidity_rate='0'`/`borrow_index='0'`/
        ///   `borrow_rate='0'`, matching the Python `AaveV3Asset` constructor's
        ///   zero defaults).
        /// - **existing** — `UPDATE` `a_token_id`/`a_token_revision`/`v_token_id`/
        ///   `v_token_revision`/`price_source` to the event's current values (a
        ///   reserve can be re-initialized across a Pool revision upgrade; the
        ///   Python path re-runs `get_or_create` + mutates on the existing row).
        ///   A `None` price source states nothing about the source, and the
        ///   UPDATE keeps the row's already-resolved source rather than erasing
        ///   it: a reserve re-initialization without an oracle answer must not
        ///   destroy a source an earlier resolution proved. The two facts `None`
        ///   could conflate never reach this writer — an unreadable oracle answer
        ///   refuses the chunk upstream, and the zero-address source is a value
        ///   (the zero-address checksum).
        ///
        /// The RPC-resolved revisions (`ATOKEN_REVISION()`/`DEBT_TOKEN_REVISION()`
        /// via the EIP-1967 implementation slot) + `price_source`
        /// (`getSourceOfAsset`) happen in the orchestrator; the apply fn
        /// takes pre-resolved fields (the apply core is pure substrate, no RPC).
        /// The GHO cross-link setup when the asset IS the GHO token is a
        /// separate concern, NOT this fn's.
        ///
        /// Returns the asset row `id`.
        ///
        /// # Errors
        ///
        /// Returns [`DbError::Sqlite`] on a query failure.
        #[expect(clippy::too_many_arguments)]
        fn apply_reserve_initialized, apply_reserve_initialized_on_conn(
            conn: &rusqlite::Connection,
            market_id: i64,
            underlying_asset_id: i64,
            a_token_id: i64,
            a_token_revision: i64,
            v_token_id: i64,
            v_token_revision: i64,
            price_source: Option<&str>,
            gho_link_token_id: Option<i64>,
        ) -> Result<i64, DbError>;
        #[expect(clippy::too_many_arguments)]
        {
            if let Some(id) = existing_aave_v3_asset(conn, market_id, underlying_asset_id)? {
                // UPDATE the fields the Python `_process_asset_initialization_event`
                // mutates on the existing row (the constructor overwrites
                // a_token_id/a_token_revision/v_token_id/v_token_revision + the
                // RPC-resolved price_source; the index/rate fields are left alone
                // on existing rows — the chunk substrate's reserve-data flush owns
                // them).
                conn.execute(
                    "UPDATE aave_v3_assets SET \
                        a_token_id = ?1, a_token_revision = ?2, \
                        v_token_id = ?3, v_token_revision = ?4, \
                        price_source = COALESCE(?5, price_source) \
                     WHERE id = ?6",
                    params![
                        a_token_id,
                        a_token_revision,
                        v_token_id,
                        v_token_revision,
                        price_source,
                        id,
                    ],
                )?;
                return Ok(id);
            }
            // CREATE — matches the Python `AaveV3Asset(...)` constructor's zero
            // defaults for the index/rate fields.
            let asset_id = create_identity_row_on_conn(conn, IdentityTable::Assets, |id| {
                conn.execute(
                    "INSERT INTO aave_v3_assets \
                        (id, market_id, underlying_asset_id, a_token_id, a_token_revision, \
                         v_token_id, v_token_revision, price_source, \
                         liquidity_index, liquidity_rate, borrow_index, borrow_rate) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, '0', '0', '0', '0')",
                    params![
                        id,
                        market_id,
                        underlying_asset_id,
                        a_token_id,
                        a_token_revision,
                        v_token_id,
                        v_token_revision,
                        price_source,
                    ],
                )?;
                Ok(())
            })?;
            // The GHO-vToken-FK link: when the new asset's underlying IS
            // the GHO token, set `aave_gho_tokens.v_token_id` to the new vToken's
            // erc20 id. The FK is the precondition for the emitter guard
            // (resolved via `gho_asset.v_token_address`). `None` for a regular
            // reserve (no link).
            if let Some(gho_id) = gho_link_token_id {
                conn.execute(
                    "UPDATE aave_gho_tokens SET v_token_id = ?1 WHERE id = ?2",
                    params![v_token_id, gho_id],
                )?;
            }
            Ok(asset_id)
        }
    }

    // ── the 6 missing-variant config-event apply fns ──────────

    /// Apply an `Upgraded` event: set the aToken or vToken revision on the
    /// `aave_v3_assets` row + conditionally fire the GHO-discount-deprecation
    /// side effect. Port of `_process_scaled_token_upgrade_event`.
    ///
    /// When `is_a_token` is `true`, updates `a_token_revision`; otherwise
    /// `v_token_revision`. When `deprecated_gho_token_id` is `Some(id)`, also
    /// clears `aave_gho_tokens.v_gho_discount_token`/
    /// `v_gho_discount_rate_strategy` + bulk-resets all users' `gho_discount`
    /// to 0 in the asset's market (the protocol deprecated the discount).
    ///
    /// # Parity gate (`docs/architecture/parity-gate.md`)
    ///
    /// The Python's `_process_scaled_token_upgrade_event` updates the
    /// attribute on the `SQLAlchemy` record + (on deprecation) sets
    /// `gho_asset.v_gho_discount_token = None`,
    /// `v_gho_discount_rate_strategy = None`, + iterates every
    /// `AaveV3User` in the market with `gho_discount != 0` → `0`. The bulk
    /// `UPDATE ... WHERE market_id = ? AND gho_discount != 0` is the SQL
    /// equivalent (the Python's loop bodies a per-row
    /// `session.commit()`-tracked update).
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] on a query failure, or
    /// [`DbError::MissingRow`] if the `aave_v3_assets` row + the `aave_gho_tokens`
    /// row (on deprecation) don't match the given ids.
    pub(crate) fn apply_upgraded_on_conn(
        conn: &rusqlite::Connection,
        asset_id: i64,
        is_a_token: bool,
        new_revision: i64,
        deprecated_gho_token_id: Option<i64>,
    ) -> Result<(), DbError> {
        let column = if is_a_token {
            "a_token_revision"
        } else {
            "v_token_revision"
        };
        let sql = format!("UPDATE aave_v3_assets SET {column} = ?1 WHERE id = ?2");
        let updated = conn.execute(&sql, params![new_revision, asset_id])?;
        if updated == 0 {
            return Err(DbError::MissingRow(format!(
                "aave_v3_assets id={asset_id} (Upgraded apply target)"
            )));
        }
        if let Some(gho_id) = deprecated_gho_token_id {
            // Clear the GHO discount config.
            let cleared = conn.execute(
                "UPDATE aave_gho_tokens \
                 SET v_gho_discount_token = NULL, v_gho_discount_rate_strategy = NULL \
                 WHERE id = ?1",
                params![gho_id],
            )?;
            if cleared == 0 {
                return Err(DbError::MissingRow(format!(
                    "aave_gho_tokens id={gho_id} (Upgraded GHO-deprecation clear target)"
                )));
            }
            // Bulk-reset all non-zero GHO discounts on the asset's market.
            let _bulk = conn.execute(
                "UPDATE aave_v3_users SET gho_discount = 0 \
                 WHERE market_id = (SELECT market_id FROM aave_v3_assets WHERE id = ?1) \
                 AND gho_discount != 0",
                params![asset_id],
            )?;
        }
        Ok(())
    }

    /// Apply a `PoolUpdated`/`PoolConfiguratorUpdated` event: set the
    /// `aave_v3_contracts` row's `revision` (looked up by `market_id` +
    /// `contract_name`). Port of `_update_contract_revision`.
    ///
    /// # Parity gate (`docs/architecture/parity-gate.md`)
    ///
    /// The Python updates ONLY `revision` — NOT `address` (the proxy address is
    /// stable; the `new_address` is used only for the `*_REVISION()` RPC call).
    /// The apply mirrors this exactly (no `address` param). The Python
    /// `assert contract is not None`; this returns `MissingRow` if no row
    /// matches (a non-fatal `Err` the transaction rolls back).
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] on a query failure, or
    /// [`DbError::MissingRow`] if no `aave_v3_contracts` row matches
    /// `(market_id, contract_name)`.
    pub(crate) fn apply_contract_revision_updated_on_conn(
        conn: &rusqlite::Connection,
        market_id: i64,
        contract_name: &str,
        new_revision: i64,
    ) -> Result<(), DbError> {
        let updated = conn.execute(
            "UPDATE aave_v3_contracts SET revision = ?1 \
             WHERE market_id = ?2 AND name = ?3",
            params![new_revision, market_id, contract_name],
        )?;
        if updated == 0 {
            return Err(DbError::MissingRow(format!(
                "aave_v3_contracts (market_id={market_id}, name='{contract_name}') \
                 (ContractRevisionUpdated apply target)"
            )));
        }
        Ok(())
    }

    /// Apply a `PoolDataProviderUpdated(old, new)` event: INSERT the
    /// `POOL_DATA_PROVIDER` contract row when `old_address` is `None` (the event's
    /// `old` is zero), else UPDATE the existing row's `address` (looked up by
    /// the old address). Port of `_process_pool_data_provider_updated_event`.
    /// Pure substrate — no RPC.
    ///
    /// The registration arm is idempotent by its `(market_id, name, address)`
    /// identity: a re-encountered registration is the same logical row.
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] on a query failure, or
    /// [`DbError::MissingRow`] if the UPDATE path finds no row matching
    /// `old_address` (the Python `assert pool_data_provider is not None`).
    pub(crate) fn apply_pool_data_provider_updated_on_conn(
        conn: &rusqlite::Connection,
        market_id: i64,
        old_address: Option<&str>,
        new_address: &str,
    ) -> Result<(), DbError> {
        match old_address {
            None => {
                // The INSERT path (old == ZERO_ADDRESS): one row per
                // `(market, name, address)` identity, so a re-encountered
                // registration is the same logical row rather than a duplicate.
                let existing: Option<i64> = conn
                    .query_row(
                        "SELECT id FROM aave_v3_contracts \
                         WHERE market_id = ?1 AND name = 'POOL_DATA_PROVIDER' AND address = ?2",
                        params![market_id, new_address],
                        |row| row.get(0),
                    )
                    .optional()?;
                if existing.is_none() {
                    create_identity_row_on_conn(conn, IdentityTable::Contracts, |id| {
                        conn.execute(
                            "INSERT INTO aave_v3_contracts (id, market_id, name, address, revision) \
                             VALUES (?1, ?2, 'POOL_DATA_PROVIDER', ?3, NULL)",
                            params![id, market_id, new_address],
                        )?;
                        Ok(())
                    })?;
                }
            }
            Some(old) => {
                // The UPDATE-by-old-address path.
                let updated = conn.execute(
                    "UPDATE aave_v3_contracts SET address = ?1 WHERE address = ?2",
                    params![new_address, old],
                )?;
                if updated == 0 {
                    return Err(DbError::MissingRow(format!(
                        "aave_v3_contracts address='{old}' \
                         (PoolDataProviderUpdated UPDATE path target)"
                    )));
                }
            }
        }
        Ok(())
    }

    /// Apply an `AddressSet` address-CHANGE event (`old != ZERO_ADDRESS`):
    /// update the existing `aave_v3_contracts` row's `address` from
    /// `old_address` to `new_address`, IN PLACE — the same disposition
    /// [`Self::apply_pool_data_provider_updated_on_conn`] applies to a
    /// `PoolDataProviderUpdated` rotation, and the same in-place mutation the
    /// revision updates use (a contract row is keyed by `(market_id, name)`
    /// and its columns are replaced, never superseded by a duplicate row). The
    /// Python reference (`_process_address_set_event`) only ever asserted
    /// `old == ZERO_ADDRESS`, so the schema convention arbitrates the change
    /// arm. The row's `revision` is left untouched (an address rotation does
    /// not change it).
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] on a query failure, or
    /// [`DbError::MissingRow`] when no `aave_v3_contracts` row matches
    /// `(market_id, name, old_address)` — the loud abort the repo's shape rule
    /// demands for an unexpected target.
    pub(crate) fn apply_contract_address_changed_on_conn(
        conn: &rusqlite::Connection,
        market_id: i64,
        name: &str,
        old_address: &str,
        new_address: &str,
    ) -> Result<(), DbError> {
        let updated = conn.execute(
            "UPDATE aave_v3_contracts SET address = ?1 \
             WHERE market_id = ?2 AND name = ?3 AND address = ?4",
            params![new_address, market_id, name, old_address],
        )?;
        if updated == 0 {
            return Err(DbError::MissingRow(format!(
                "aave_v3_contracts (market_id={market_id}, name='{name}', \
                 address='{old_address}') (AddressSet address-change apply target)"
            )));
        }
        Ok(())
    }

    /// Apply an `AddressSet`/`ProxyCreated` event: INSERT a contract row.
    /// Port of `_process_address_set_event` + `_process_proxy_creation_event`.
    /// For `AddressSet`, `revision` is `None`; for `ProxyCreated`, `revision` is
    /// the RPC-fetched `POOL_REVISION()`/`CONFIGURATOR_REVISION()`.
    ///
    /// One `(market_id, name, address)` identity is one logical row: a
    /// re-encountered registration leaves the first row canonical (the row the
    /// Python's UNIQUE constraint would have protected), so the identity the
    /// evidence carries is the row the event created and never a duplicate of
    /// it.
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] on a query failure.
    pub(crate) fn apply_contract_inserted_on_conn(
        conn: &rusqlite::Connection,
        market_id: i64,
        name: &str,
        address: &str,
        revision: Option<i64>,
    ) -> Result<(), DbError> {
        let existing: Option<i64> = conn
            .query_row(
                "SELECT id FROM aave_v3_contracts \
                 WHERE market_id = ?1 AND name = ?2 AND address = ?3",
                params![market_id, name, address],
                |row| row.get(0),
            )
            .optional()?;
        if existing.is_some() {
            return Ok(());
        }
        create_identity_row_on_conn(conn, IdentityTable::Contracts, |id| {
            conn.execute(
                "INSERT INTO aave_v3_contracts (id, market_id, name, address, revision) \
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![id, market_id, name, address, revision],
            )?;
            Ok(())
        })?;
        Ok(())
    }

    /// Idempotent variant of [`Self::apply_contract_inserted_on_conn`]: INSERT
    /// the contract row ONLY if no row with the same `(market_id, name,
    /// address)` already exists. Returns `true` if a row was inserted, `false`
    /// if a matching row pre-existed (no-op). A pre-existing row's `revision`
    /// is NOT overwritten (the row from the first `ProxyCreated` event is
    /// canonical, mirroring the Python `_process_proxy_creation_event`, which
    /// appends unconditionally but is fed each `ProxyCreated` exactly once).
    ///
    /// # Why this exists (cold-boot)
    ///
    /// The Rust `run_aave_update` bootstrap pass fetches `ProxyCreated` events
    /// over `[from_block, from_block + BOOTSTRAP_WINDOW]` + applies them BEFORE
    /// `build_fetch_spec`. The chunk loop then re-processes `[from_block,
    /// to_block]` (overlapping the bootstrap window) + the chunk dispatcher's
    /// `ContractInserted` arm re-encounters the same `ProxyCreated(POOL)` /
    /// `ProxyCreated(POOL_CONFIGURATOR)` events. Without idempotency, the
    /// re-encounter would insert a duplicate row. The chunk arm routes ONLY
    /// `name ∈ {"POOL", "POOL_CONFIGURATOR"}` through this idempotent variant;
    /// all other `ContractInserted` names (`POOL_DATA_PROVIDER`, `PRICE_ORACLE`,
    /// `AddressSet`-decoded names) keep the unconditional
    /// [`Self::apply_contract_inserted_on_conn`] (parity with the Python which
    /// also unconditional-appends them).
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] on a query failure.
    pub(crate) fn apply_contract_inserted_if_absent_on_conn(
        conn: &rusqlite::Connection,
        market_id: i64,
        name: &str,
        address: &str,
        revision: Option<i64>,
    ) -> Result<bool, DbError> {
        let existing: Option<i64> = conn
            .query_row(
                "SELECT id FROM aave_v3_contracts \
                 WHERE market_id = ?1 AND name = ?2 AND address = ?3",
                params![market_id, name, address],
                |row| row.get(0),
            )
            .optional()?;
        if existing.is_some() {
            return Ok(false);
        }
        create_identity_row_on_conn(conn, IdentityTable::Contracts, |id| {
            conn.execute(
                "INSERT INTO aave_v3_contracts (id, market_id, name, address, revision) \
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![id, market_id, name, address, revision],
            )?;
            Ok(())
        })?;
        Ok(true)
    }

    /// Resolve the Pool contract revision (the `_get_pool_revision` port).
    /// Read once per tx at parse-start; mid-tx `PoolUpdated` config events are
    /// the orchestrator's concern.
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] on a query failure.
    pub(crate) fn lookup_pool_revision_on_conn(
        conn: &rusqlite::Connection,
        market_id: i64,
        contract_name: &str,
    ) -> Result<Option<u32>, DbError> {
        // `revision` is NULL-able; the row may also be missing. `.optional()` on
        // the `QueryResult` converts a no-row case to `Ok(None)`; `.flatten()`
        // then collapses the NULL column.
        let rev: Option<Option<i64>> = conn
            .query_row(
                "SELECT revision FROM aave_v3_contracts WHERE market_id = ?1 AND name = ?2",
                params![market_id, contract_name],
                |r| r.get::<_, Option<i64>>(0),
            )
            .optional()?;
        Ok(rev.flatten().map(|v| u32::try_from(v).unwrap_or(0)))
    }
}
