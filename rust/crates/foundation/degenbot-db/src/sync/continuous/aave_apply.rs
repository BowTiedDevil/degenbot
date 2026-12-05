//! The typed half of one uncommitted Aave chunk: the relational surface a
//! chunk's apply writes through, owned beside the continuous writer that mints it.

use rusqlite::Connection;

use crate::connection::DegenbotDb;
use crate::error::DbError;

/// One uncommitted Aave chunk's relational surface: the typed half of the chunk
/// its apply closure may write through.
///
/// [`CatchUpChunkTx::commit`](crate::sync::CatchUpChunkTx) and the continuous
/// chunk commit mint this value after the fence reconciliation, the
/// authoritative-cursor validation, and the registry mirror preflight have
/// passed, over the same transaction the capability is about to commit. It has
/// no constructor, no connection or transaction accessor, and no SQL door, so a
/// protocol's apply can write the chunk's asset, configuration, GHO and position
/// rows, read the state those rows key, and look up the identities they name —
/// and can move no cursor, no mirror, and no fence.
#[derive(Debug)]
pub struct AaveChunkApply<'tx> {
    pub(crate) transaction: &'tx Connection,
}

// Every door below is the write substrate's: its `DegenbotDb` body carries
// `cfg(any(test, feature = "writer"))`, so a read-only build keeps this type and
// the commit signatures beside it and compiles only the doors its own build has.
#[cfg(any(test, feature = "writer"))]
impl AaveChunkApply<'_> {
    /// Persist one configuration-family delta's collateral bitmap onto the
    /// asset's config row.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::apply_collateral_configuration_changed_on_conn`].
    pub fn apply_collateral_configuration_changed(
        &self,
        asset_id: i64,
        config_bitmap: alloy::primitives::U256,
    ) -> Result<i64, DbError> {
        DegenbotDb::apply_collateral_configuration_changed_on_conn(
            self.transaction,
            asset_id,
            config_bitmap,
        )
    }

    /// Create or update the market's isolation-mode category row.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::apply_e_mode_category_added_on_conn`].
    #[expect(clippy::too_many_arguments)]
    pub fn apply_e_mode_category_added(
        &self,
        market_id: i64,
        category_id: i64,
        ltv: u64,
        liquidation_threshold: u64,
        liquidation_bonus: u64,
        price_source: Option<&str>,
        label: &str,
    ) -> Result<i64, DbError> {
        DegenbotDb::apply_e_mode_category_added_on_conn(
            self.transaction,
            market_id,
            category_id,
            ltv,
            liquidation_threshold,
            liquidation_bonus,
            price_source,
            label,
        )
    }

    /// Re-point an asset's e-mode category.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::apply_emode_asset_category_changed_on_conn`].
    pub fn apply_emode_asset_category_changed(
        &self,
        asset_id: i64,
        new_category_id: i64,
    ) -> Result<i64, DbError> {
        DegenbotDb::apply_emode_asset_category_changed_on_conn(
            self.transaction,
            asset_id,
            new_category_id,
        )
    }

    /// Move an asset in or out of its e-mode category's collateral set.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::apply_asset_collateral_in_emode_changed_on_conn`].
    pub fn apply_asset_collateral_in_emode_changed(
        &self,
        asset_id: i64,
        category_id: i64,
        is_collateral: bool,
    ) -> Result<i64, DbError> {
        DegenbotDb::apply_asset_collateral_in_emode_changed_on_conn(
            self.transaction,
            asset_id,
            category_id,
            is_collateral,
        )
    }

    /// Enable or disable one user's use of an asset as collateral, upserting the
    /// config row.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::apply_reserve_used_as_collateral_on_conn`].
    pub fn apply_reserve_used_as_collateral(
        &self,
        user_id: i64,
        asset_id: i64,
        enabled: bool,
    ) -> Result<i64, DbError> {
        DegenbotDb::apply_reserve_used_as_collateral_on_conn(
            self.transaction,
            user_id,
            asset_id,
            enabled,
        )
    }

    /// The same flag write against a config row the chunk already holds the id
    /// for: one UPDATE, no probe and no read-back.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::set_reserve_used_as_collateral_enabled_on_conn`].
    pub fn set_reserve_used_as_collateral_enabled(
        &self,
        user_id: i64,
        asset_id: i64,
        enabled: bool,
    ) -> Result<(), DbError> {
        DegenbotDb::set_reserve_used_as_collateral_enabled_on_conn(
            self.transaction,
            user_id,
            asset_id,
            enabled,
        )
    }

    /// Set one user's e-mode category.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::apply_user_e_mode_set_on_conn`].
    pub fn apply_user_e_mode_set(&self, user_id: i64, e_mode: i64) -> Result<i64, DbError> {
        DegenbotDb::apply_user_e_mode_set_on_conn(self.transaction, user_id, e_mode)
    }

    /// Re-point the market's price oracle.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::apply_price_oracle_updated_on_conn`].
    pub fn apply_price_oracle_updated(
        &self,
        market_id: i64,
        new_oracle_address: &str,
    ) -> Result<i64, DbError> {
        DegenbotDb::apply_price_oracle_updated_on_conn(
            self.transaction,
            market_id,
            new_oracle_address,
        )
    }

    /// Re-point one reserve's price source.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::apply_asset_source_updated_on_conn`].
    pub fn apply_asset_source_updated(
        &self,
        asset_id: i64,
        source_address: &str,
    ) -> Result<i64, DbError> {
        DegenbotDb::apply_asset_source_updated_on_conn(self.transaction, asset_id, source_address)
    }

    /// Create or re-point a reserve's asset row and its token bindings.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::apply_reserve_initialized_on_conn`].
    #[expect(clippy::too_many_arguments)]
    pub fn apply_reserve_initialized(
        &self,
        market_id: i64,
        underlying_asset_id: i64,
        a_token_id: i64,
        a_token_revision: i64,
        v_token_id: i64,
        v_token_revision: i64,
        price_source: Option<&str>,
        gho_link_token_id: Option<i64>,
    ) -> Result<i64, DbError> {
        DegenbotDb::apply_reserve_initialized_on_conn(
            self.transaction,
            market_id,
            underlying_asset_id,
            a_token_id,
            a_token_revision,
            v_token_id,
            v_token_revision,
            price_source,
            gho_link_token_id,
        )
    }

    /// Persist one user's GHO discount percent.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::apply_gho_discount_percent_updated_on_conn`].
    pub fn apply_gho_discount_percent_updated(
        &self,
        user_id: i64,
        new_discount_percent: i64,
    ) -> Result<(), DbError> {
        DegenbotDb::apply_gho_discount_percent_updated_on_conn(
            self.transaction,
            user_id,
            new_discount_percent,
        )
    }

    /// Re-point the GHO row's discount rate strategy.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::apply_gho_discount_rate_strategy_updated_on_conn`].
    pub fn apply_gho_discount_rate_strategy_updated(
        &self,
        gho_token_id: i64,
        new_strategy: Option<&str>,
    ) -> Result<(), DbError> {
        DegenbotDb::apply_gho_discount_rate_strategy_updated_on_conn(
            self.transaction,
            gho_token_id,
            new_strategy,
        )
    }

    /// Re-point the GHO row's discount token, invalidating the cached stkAAVE
    /// balances an actual generation change orphans.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::apply_gho_discount_token_updated_on_conn`].
    pub fn apply_gho_discount_token_updated(
        &self,
        gho_token_id: i64,
        new_discount_token: Option<&str>,
    ) -> Result<(), DbError> {
        DegenbotDb::apply_gho_discount_token_updated_on_conn(
            self.transaction,
            gho_token_id,
            new_discount_token,
        )
    }

    /// Apply one stkAAVE `Transfer`'s two legs.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::apply_stk_aave_transfer_on_conn`].
    pub fn apply_stk_aave_transfer(
        &self,
        from_user_id: Option<i64>,
        to_user_id: Option<i64>,
        amount: alloy::primitives::U256,
    ) -> Result<(), DbError> {
        DegenbotDb::apply_stk_aave_transfer_on_conn(
            self.transaction,
            from_user_id,
            to_user_id,
            amount,
        )
    }

    /// Settle one `RewardsClaimed` event, which writes nothing.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::apply_rewards_claimed_on_conn`].
    pub fn apply_rewards_claimed(
        &self,
        user_id: i64,
        reward_token_id: i64,
        claimer_id: i64,
        claimed_amount: alloy::primitives::U256,
    ) -> Result<(), DbError> {
        DegenbotDb::apply_rewards_claimed_on_conn(
            self.transaction,
            user_id,
            reward_token_id,
            claimer_id,
            claimed_amount,
        )
    }

    /// Bump one scaled token's revision, clearing the GHO discount config when
    /// the upgrade deprecates it.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::apply_upgraded_on_conn`].
    pub fn apply_upgraded(
        &self,
        asset_id: i64,
        is_a_token: bool,
        new_revision: i64,
        deprecated_gho_token_id: Option<i64>,
    ) -> Result<(), DbError> {
        DegenbotDb::apply_upgraded_on_conn(
            self.transaction,
            asset_id,
            is_a_token,
            new_revision,
            deprecated_gho_token_id,
        )
    }

    /// Bump one tracked contract's revision.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::apply_contract_revision_updated_on_conn`].
    pub fn apply_contract_revision_updated(
        &self,
        market_id: i64,
        contract_name: &str,
        new_revision: i64,
    ) -> Result<(), DbError> {
        DegenbotDb::apply_contract_revision_updated_on_conn(
            self.transaction,
            market_id,
            contract_name,
            new_revision,
        )
    }

    /// Re-point the market's pool data provider row.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::apply_pool_data_provider_updated_on_conn`].
    pub fn apply_pool_data_provider_updated(
        &self,
        market_id: i64,
        old_address: Option<&str>,
        new_address: &str,
    ) -> Result<(), DbError> {
        DegenbotDb::apply_pool_data_provider_updated_on_conn(
            self.transaction,
            market_id,
            old_address,
            new_address,
        )
    }

    /// Insert one tracked contract row.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::apply_contract_inserted_on_conn`].
    pub fn apply_contract_inserted(
        &self,
        market_id: i64,
        name: &str,
        address: &str,
        revision: Option<i64>,
    ) -> Result<(), DbError> {
        DegenbotDb::apply_contract_inserted_on_conn(
            self.transaction,
            market_id,
            name,
            address,
            revision,
        )
    }

    /// Insert one tracked contract row unless the same `(market, name, address)`
    /// row already exists, reporting whether it wrote.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::apply_contract_inserted_if_absent_on_conn`].
    pub fn apply_contract_inserted_if_absent(
        &self,
        market_id: i64,
        name: &str,
        address: &str,
        revision: Option<i64>,
    ) -> Result<bool, DbError> {
        DegenbotDb::apply_contract_inserted_if_absent_on_conn(
            self.transaction,
            market_id,
            name,
            address,
            revision,
        )
    }

    /// Re-point one tracked contract's address in place.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::apply_contract_address_changed_on_conn`].
    pub fn apply_contract_address_changed(
        &self,
        market_id: i64,
        name: &str,
        old_address: &str,
        new_address: &str,
    ) -> Result<(), DbError> {
        DegenbotDb::apply_contract_address_changed_on_conn(
            self.transaction,
            market_id,
            name,
            old_address,
            new_address,
        )
    }

    /// Apply one scaled-balance movement against the state the chunk already
    /// holds, returning the state it wrote so the caller can record it.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::apply_scaled_token_balance_delta_with_current_on_conn`].
    pub fn apply_scaled_token_balance_delta_with_current(
        &self,
        position: crate::schema::ScaledTokenPosition,
        position_id: i64,
        current_balance: alloy::primitives::U256,
        current_index: Option<alloy::primitives::U256>,
        balance_delta: alloy::primitives::I256,
        new_index: alloy::primitives::U256,
    ) -> Result<(alloy::primitives::U256, Option<alloy::primitives::U256>), DbError> {
        DegenbotDb::apply_scaled_token_balance_delta_with_current_on_conn(
            self.transaction,
            position,
            position_id,
            current_balance,
            current_index,
            balance_delta,
            new_index,
        )
    }

    /// Reset a bad-debt position to zero against the `last_index` the chunk
    /// already holds, returning the index it wrote.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::reset_debt_position_to_zero_with_current_on_conn`].
    pub fn reset_debt_position_to_zero_with_current(
        &self,
        position_id: i64,
        current_index: Option<alloy::primitives::U256>,
        new_index: alloy::primitives::U256,
    ) -> Result<Option<alloy::primitives::U256>, DbError> {
        DegenbotDb::reset_debt_position_to_zero_with_current_on_conn(
            self.transaction,
            position_id,
            current_index,
            new_index,
        )
    }

    /// Overwrite one user's cached stkAAVE balance.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::set_user_stk_aave_balance_on_conn`].
    pub fn set_user_stk_aave_balance(
        &self,
        user_id: i64,
        balance: alloy::primitives::U256,
    ) -> Result<(), DbError> {
        DegenbotDb::set_user_stk_aave_balance_on_conn(self.transaction, user_id, balance)
    }

    /// Delete the market's burned-down position rows.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::delete_zero_balance_positions_on_conn`].
    pub fn delete_zero_balance_positions(&self, market_id: i64) -> Result<usize, DbError> {
        DegenbotDb::delete_zero_balance_positions_on_conn(self.transaction, market_id)
    }

    /// Write buffered `ReserveDataUpdated` values as one multi-row UPDATE per
    /// slice of `rows`, in the order given.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::apply_reserve_data_updates_on_conn`].
    pub fn apply_reserve_data_updates(
        &self,
        rows: &[crate::write::AaveReserveDataUpdate],
    ) -> Result<(), DbError> {
        DegenbotDb::apply_reserve_data_updates_on_conn(self.transaction, rows)
    }

    /// Get or create the `erc20_tokens` row one reserve names.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::get_or_create_erc20_token_on_conn`].
    pub fn get_or_create_erc20_token(
        &self,
        chain: i64,
        address: &str,
        name: Option<&str>,
        symbol: Option<&str>,
        decimals: Option<i64>,
    ) -> Result<i64, DbError> {
        DegenbotDb::get_or_create_erc20_token_on_conn(
            self.transaction,
            chain,
            address,
            name,
            symbol,
            decimals,
        )
    }

    /// Get or create one user's collateral position row.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::get_or_create_collateral_position_on_conn`].
    pub fn get_or_create_collateral_position(
        &self,
        user_id: i64,
        asset_id: i64,
    ) -> Result<i64, DbError> {
        DegenbotDb::get_or_create_collateral_position_on_conn(self.transaction, user_id, asset_id)
    }

    /// Get or create one user's debt position row.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::get_or_create_debt_position_on_conn`].
    pub fn get_or_create_debt_position(&self, user_id: i64, asset_id: i64) -> Result<i64, DbError> {
        DegenbotDb::get_or_create_debt_position_on_conn(self.transaction, user_id, asset_id)
    }

    /// A position's stored `balance`/`last_index` columns, or `None` when the id
    /// has no row.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::lookup_position_state_raw_on_conn`].
    pub fn position_state(
        &self,
        position: crate::schema::ScaledTokenPosition,
        position_id: i64,
    ) -> Result<Option<crate::write::PositionStateColumns>, DbError> {
        DegenbotDb::lookup_position_state_raw_on_conn(self.transaction, position, position_id)
    }

    /// Whether the chunk's asset row exists.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::asset_row_exists_on_conn`].
    pub fn asset_row_exists(&self, asset_id: i64) -> Result<bool, DbError> {
        DegenbotDb::asset_row_exists_on_conn(self.transaction, asset_id)
    }

    /// An asset's full row (token bindings and revisions), when it exists.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::lookup_asset_row_on_conn`].
    pub fn asset_row(&self, asset_id: i64) -> Result<Option<crate::write::AssetRow>, DbError> {
        DegenbotDb::lookup_asset_row_on_conn(self.transaction, asset_id)
    }

    /// The verification pass's position rows on the chunk's own transaction.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::verification_position_rows_on_conn`].
    pub fn verification_position_rows(
        &self,
        market_id: i64,
        position: crate::schema::ScaledTokenPosition,
        user_addresses: Option<&[alloy::primitives::Address]>,
    ) -> Result<Vec<crate::write::AaveVerificationPositionRow>, DbError> {
        DegenbotDb::verification_position_rows_on_conn(
            self.transaction,
            market_id,
            position,
            user_addresses,
        )
    }

    /// The stkAAVE balance check's user rows on the chunk's own transaction.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::stk_aave_holder_rows_on_conn`].
    pub fn stk_aave_holder_rows(
        &self,
        market_id: i64,
        user_addresses: Option<&[alloy::primitives::Address]>,
    ) -> Result<Vec<crate::write::AaveStkAaveHolderRow>, DbError> {
        DegenbotDb::stk_aave_holder_rows_on_conn(self.transaction, market_id, user_addresses)
    }

    /// The GHO discount check's user rows on the chunk's own transaction.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::gho_discount_holder_rows_on_conn`].
    pub fn gho_discount_holder_rows(
        &self,
        market_id: i64,
        v_token_id: i64,
        user_addresses: Option<&[alloy::primitives::Address]>,
    ) -> Result<Vec<crate::write::AaveGhoDiscountHolderRow>, DbError> {
        DegenbotDb::gho_discount_holder_rows_on_conn(
            self.transaction,
            market_id,
            v_token_id,
            user_addresses,
        )
    }

    /// The GHO vToken revision the discount mechanism's applicability turns on.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::lookup_asset_v_token_revision_on_conn`].
    pub fn asset_v_token_revision(
        &self,
        market_id: i64,
        v_token_id: i64,
    ) -> Result<Option<i64>, DbError> {
        DegenbotDb::lookup_asset_v_token_revision_on_conn(self.transaction, market_id, v_token_id)
    }
}

// The GHO row read is the read substrate's rather than the writer's, so a
// read-only build keeps this door beside the commits that mint the apply.
impl AaveChunkApply<'_> {
    /// The chain's GHO row, read from the chunk's own view of `aave_gho_tokens`.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::fetch_aave_gho_asset_on_conn`].
    pub fn gho_asset(&self, chain_id: i64) -> Result<Option<crate::aave::AaveGhoAsset>, DbError> {
        DegenbotDb::fetch_aave_gho_asset_on_conn(self.transaction, chain_id)
    }
}

/// The fixture-only raw view of the transaction an [`AaveChunkApply`] was minted
/// over: this crate's own adversarial chunk fixtures write directly to the
/// transaction to prove a mid-apply cursor move, origin move, mirror move, or
/// fence replacement rolls the chunk back. No production build carries it.
#[cfg(test)]
impl AaveChunkApply<'_> {
    /// The fixture's raw view of the apply's transaction.
    pub(crate) fn fixture_connection(&self) -> &Connection {
        self.transaction
    }
}

/// The typed apply over one chunk's own transaction: the mint every capability
/// that owns its transaction composes, so no caller outside a chunk commit can
/// hand a protocol's apply this surface.
impl<'tx> AaveChunkApply<'tx> {
    pub(crate) const fn over(transaction: &'tx Connection) -> Self {
        Self { transaction }
    }
}

/// The fixture-only mint of an [`AaveChunkApply`] over a caller's transaction.
///
/// Compiled only for this crate's own tests and the `sql-ledger` fixture build,
/// so no production build carries a way to mint the apply outside
/// [`CatchUpChunkTx::commit`](crate::sync::CatchUpChunkTx). A fixture that
/// drives the chunk apply without a committed chunk (the per-effect atomicity
/// fixtures) uses this door; the production boundary is the chunk commit.
#[cfg(any(test, feature = "sql-ledger"))]
impl<'tx> AaveChunkApply<'tx> {
    /// Mint the apply over `transaction` for a fixture.
    #[must_use]
    pub const fn fixture_over(transaction: &'tx Connection) -> Self {
        Self { transaction }
    }
}
