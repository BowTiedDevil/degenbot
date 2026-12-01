//! The versioned Aave market checkpoint payload: streaming capture of one
//! market's relational children and the transactional restore of those same
//! bytes (ADR-111 D5).
//!
//! A continuous market's checkpoint is the recovery base its later frames and
//! deltas replay from, so the payload must reproduce the market's children
//! exactly rather than approximately. [`capture_market_checkpoint`] streams the
//! rows of the digest relations into an [`AAVE_MARKET_CHECKPOINT_VERSION`]
//! document and cross-checks the market, chain, and anchor facts against the
//! [`CheckpointMetadata`] the record is stored under.
//!
//! [`capture_market_checkpoint_over`] is that same stream captured one block
//! ahead of the market's stored cursors: a chunk's apply has already written the
//! block's relational rows while the frame, the branch cursor, the numeric
//! mirror, and the status are still the commit's to write, so the exact anchor
//! the database holds is the parent the capture names.
//!
//! [`MarketCheckpointSnapshot`] decodes those bytes into typed rows, and
//! [`MarketCheckpointSnapshot::restore_on`] replaces only that market's children
//! inside the caller's write transaction.
//!
//! # One encoding, one closed vocabulary
//!
//! Table names come from [`CheckpointTable`], a closed enum, and each table's
//! columns are that enum's declared list: no payload-provided identifier is
//! interpolated into SQL, and a payload naming a table or column outside the
//! vocabulary is refused. A cell is `NULL`, `INTEGER`, or `TEXT`; a `REAL` or
//! `BLOB` is not a value these tables hold and is refused in both directions.
//! Rows carry every column an exact restore needs, surrogate ids included. The
//! market row carries its identity columns only, because the cursor, origin, and
//! eligibility columns are the continuous commit's own state.
//!
//! # Selection
//!
//! A market's children are selected through the relationships that own them,
//! never by scanning the database: assets, contracts, e-mode categories, and
//! users by `market_id`; asset configurations and positions through the rows that
//! reference this market's assets and users; and GHO rows only when one of their
//! token identities is one of this market's underlying or variable-debt tokens
//! and no other market's asset claims those tokens too.
//!
//! # Restore
//!
//! [`MarketCheckpointSnapshot::restore_on`] deletes this market's current rows
//! children-first, rewrites the market row's identity columns, and inserts the
//! snapshot parents-first, all inside the transaction it is handed.
//! It commits nothing and performs no I/O of its own: a decode, constraint, or
//! write failure leaves the caller's transaction to roll back.

#![cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "the typed continuous recovery writer is the capture and restore caller"
    )
)]

use std::collections::HashSet;
use std::fmt::Write as _;

use alloy::primitives::B256;
use rusqlite::types::{Value, ValueRef};
use rusqlite::{params, params_from_iter, Connection, OptionalExtension, Transaction};
use serde::Deserialize;

use super::evidence::parse_hash;
use super::{BranchCursor, CheckpointMetadata, CheckpointRecord, EvidenceError};
use crate::digest::push_json_string;

/// The payload's encoding version, stamped on both the checkpoint row's
/// `encoding_version` column and the document itself.
pub const AAVE_MARKET_CHECKPOINT_VERSION: &str = "aave.market-checkpoint/v1";

/// The market columns a checkpoint deliberately does not carry: the continuous
/// commit's cursor mirror, its origin, and its eligibility observation.
const MUTABLE_MARKET_COLUMNS: [&str; 6] = [
    "continuous_observed_at_ms",
    "continuous_observed_finalized",
    "continuous_eligibility",
    "cursor_origin",
    "last_update_block",
    "last_update_block_hash",
];

/// One relation a checkpoint carries, keyed by its table name.
///
/// The variants are the closed vocabulary the payload may name, in the
/// completed-market digest's table order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CheckpointTable {
    /// The GHO rows related to this market's asset tokens.
    GhoTokens,
    /// Every reserve configuration of the market's assets.
    AssetConfigs,
    /// The market's reserves.
    Assets,
    /// Collateral positions of the market's users.
    CollateralPositions,
    /// The market's warm-boot contract rows.
    Contracts,
    /// Debt positions of the market's users.
    DebtPositions,
    /// The market's e-mode categories.
    EmodeCategories,
    /// The market row's identity columns.
    Markets,
    /// Collateral configurations of the market's users.
    UserCollateralConfigs,
    /// The market's users.
    Users,
}

impl CheckpointTable {
    /// Every covered relation, in the canonical payload order.
    pub const ALL: [Self; 10] = [
        Self::GhoTokens,
        Self::AssetConfigs,
        Self::Assets,
        Self::CollateralPositions,
        Self::Contracts,
        Self::DebtPositions,
        Self::EmodeCategories,
        Self::Markets,
        Self::UserCollateralConfigs,
        Self::Users,
    ];

    /// The children-first order a restore deletes in, each table before the
    /// parents its rows reference. The market row is updated in place rather
    /// than deleted, so it is absent here.
    pub(crate) const DELETE_ORDER: [Self; 9] = [
        Self::GhoTokens,
        Self::UserCollateralConfigs,
        Self::CollateralPositions,
        Self::DebtPositions,
        Self::AssetConfigs,
        Self::Users,
        Self::Assets,
        Self::Contracts,
        Self::EmodeCategories,
    ];

    /// The parents-first order a restore inserts in, the inverse of
    /// [`Self::DELETE_ORDER`].
    pub(crate) const INSERT_ORDER: [Self; 9] = [
        Self::EmodeCategories,
        Self::Assets,
        Self::AssetConfigs,
        Self::Contracts,
        Self::Users,
        Self::CollateralPositions,
        Self::DebtPositions,
        Self::UserCollateralConfigs,
        Self::GhoTokens,
    ];

    /// The table's stored name.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::GhoTokens => "aave_gho_tokens",
            Self::AssetConfigs => "aave_v3_asset_configs",
            Self::Assets => "aave_v3_assets",
            Self::CollateralPositions => "aave_v3_collateral_positions",
            Self::Contracts => "aave_v3_contracts",
            Self::DebtPositions => "aave_v3_debt_positions",
            Self::EmodeCategories => "aave_v3_emode_categories",
            Self::Markets => "aave_v3_markets",
            Self::UserCollateralConfigs => "aave_v3_user_collateral_configs",
            Self::Users => "aave_v3_users",
        }
    }

    /// The columns the payload carries for this table, in schema order.
    #[must_use]
    pub const fn columns(self) -> &'static [&'static str] {
        match self {
            Self::GhoTokens => &[
                "id",
                "token_id",
                "v_token_id",
                "v_gho_discount_rate_strategy",
                "v_gho_discount_token",
            ],
            Self::AssetConfigs => &[
                "id",
                "asset_id",
                "ltv",
                "liquidation_threshold",
                "liquidation_bonus",
                "e_mode_category_id",
                "borrowing_enabled",
                "stable_borrowing_enabled",
                "flash_loan_enabled",
                "isolation_mode",
                "borrowable_in_isolation",
                "debt_ceiling",
            ],
            Self::Assets => &[
                "id",
                "market_id",
                "underlying_asset_id",
                "a_token_id",
                "a_token_revision",
                "v_token_id",
                "v_token_revision",
                "e_mode_category_id",
                "price_source",
                "last_update_block",
                "liquidity_index",
                "liquidity_rate",
                "borrow_index",
                "borrow_rate",
            ],
            Self::CollateralPositions | Self::DebtPositions => {
                &["id", "user_id", "asset_id", "balance", "last_index"]
            }
            Self::Contracts => &["id", "market_id", "name", "address", "revision"],
            Self::EmodeCategories => &[
                "id",
                "market_id",
                "category_id",
                "label",
                "ltv",
                "liquidation_threshold",
                "liquidation_bonus",
                "price_source",
            ],
            Self::Markets => &["id", "chain_id", "name", "active"],
            Self::UserCollateralConfigs => &["id", "user_id", "asset_id", "enabled"],
            Self::Users => &[
                "id",
                "market_id",
                "address",
                "e_mode",
                "gho_discount",
                "stk_aave_balance",
                "isolation_mode_collateral_asset_id",
                "isolation_mode_debt",
            ],
        }
    }

    /// The variant a payload's table name states, if the vocabulary holds it.
    #[must_use]
    pub(crate) fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|known| known.name() == name)
    }

    /// The predicate selecting this market's rows of the table.
    ///
    /// Every predicate binds the market id as `?1`; none of them is
    /// payload-derived, so no caller's string ever reaches the SQL.
    const fn scope(self) -> &'static str {
        match self {
            Self::Markets => "t.id = ?1",
            Self::Assets | Self::Contracts | Self::EmodeCategories | Self::Users => {
                "t.market_id = ?1"
            }
            Self::AssetConfigs => {
                "t.asset_id IN (SELECT a.id FROM aave_v3_assets AS a WHERE a.market_id = ?1)"
            }
            Self::CollateralPositions | Self::DebtPositions | Self::UserCollateralConfigs => {
                "t.user_id IN (SELECT u.id FROM aave_v3_users AS u WHERE u.market_id = ?1)"
            }
            Self::GhoTokens => GHO_SCOPE,
        }
    }

    /// The statement streaming this market's rows of the table, in surrogate-id
    /// order.
    fn select_sql(self) -> String {
        format!(
            "SELECT {} FROM {} AS t WHERE {} ORDER BY t.\"id\" ASC",
            quoted_list(self.columns()),
            self.name(),
            self.scope()
        )
    }

    /// The statement deleting this market's rows of the table.
    fn delete_sql(self) -> String {
        format!("DELETE FROM {} AS t WHERE {}", self.name(), self.scope())
    }

    /// The statement inserting one row of the table.
    fn insert_sql(self) -> String {
        let placeholders = (1..=self.columns().len())
            .map(|index| format!("?{index}"))
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "INSERT INTO {} ({}) VALUES ({placeholders})",
            self.name(),
            quoted_list(self.columns())
        )
    }
}

/// The GHO rows related to this market's asset tokens and to no other market's.
///
/// A GHO row is related when either of its token identities is one of this
/// market's underlying or variable-debt tokens. A row whose token identities
/// another market's asset also names belongs to both markets, so it is neither
/// captured nor deleted here: one market's restore cannot take it away.
const GHO_SCOPE: &str = "((t.token_id IN (SELECT a.underlying_asset_id FROM aave_v3_assets AS a WHERE a.market_id = ?1) \
OR t.token_id IN (SELECT a.v_token_id FROM aave_v3_assets AS a WHERE a.market_id = ?1) \
OR t.v_token_id IN (SELECT a.underlying_asset_id FROM aave_v3_assets AS a WHERE a.market_id = ?1) \
OR t.v_token_id IN (SELECT a.v_token_id FROM aave_v3_assets AS a WHERE a.market_id = ?1)) \
AND NOT EXISTS (SELECT 1 FROM aave_v3_assets AS a WHERE a.market_id <> ?1 \
AND (a.underlying_asset_id IN (t.token_id, t.v_token_id) \
OR a.v_token_id IN (t.token_id, t.v_token_id))))";

/// The market row's identity columns, restated from the snapshot without
/// touching the cursor, origin, or eligibility columns beside them.
const MARKET_IDENTITY_UPDATE: &str =
    "UPDATE aave_v3_markets SET chain_id = ?1, name = ?2, active = ?3 WHERE id = ?4";

/// The market's exact branch position.
const BRANCH_ANCHOR_READ: &str =
    "SELECT block_number, block_hash FROM aave_v3_continuous_cursor WHERE market_id = ?1";

/// The market's numeric mirror, the anchor a forward-only market stores.
const MIRROR_ANCHOR_READ: &str =
    "SELECT last_update_block, last_update_block_hash FROM aave_v3_markets WHERE id = ?1";

/// One cell of a checkpoint row, typed by the storage class it round trips.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CheckpointValue {
    Null,
    Integer(i64),
    Text(String),
}

impl CheckpointValue {
    /// The cell this value states.
    fn to_sql(&self) -> Value {
        match self {
            Self::Null => Value::Null,
            Self::Integer(integer) => Value::Integer(*integer),
            Self::Text(text) => Value::Text(text.clone()),
        }
    }

    fn as_integer(&self) -> Option<i64> {
        match self {
            Self::Integer(integer) => Some(*integer),
            Self::Null | Self::Text(_) => None,
        }
    }
}

/// One table's captured rows, in the payload's column order.
#[derive(Debug, Clone, PartialEq, Eq)]
struct TableRows {
    table: CheckpointTable,
    rows: Vec<Vec<CheckpointValue>>,
}

/// A decoded checkpoint: the market it belongs to, its exact anchor, and every
/// covered row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MarketCheckpointSnapshot {
    market_id: i64,
    chain_id: i64,
    anchor: MarketAnchor,
    tables: Vec<TableRows>,
}

impl MarketCheckpointSnapshot {
    /// Decode a payload [`capture_market_checkpoint`] wrote.
    ///
    /// The decode is strict: the document must carry exactly this codec's keys
    /// and version, every covered table exactly once with its declared columns,
    /// cells that are `NULL`, `INTEGER`, or `TEXT`, distinct surrogate ids, one
    /// market row naming the payload's market, and only rows whose parents the
    /// payload itself carries.
    ///
    /// # Errors
    ///
    /// [`CheckpointError`] naming the first refusal: a malformed document, a
    /// foreign version, an unknown or repeated table, a missing table, a column
    /// or cell outside the codec, a repeated row, or a row outside the
    /// checkpoint market's scope.
    pub(crate) fn decode(payload: &str) -> Result<Self, CheckpointError> {
        let document: PayloadDocument =
            serde_json::from_str(payload).map_err(|error| CheckpointError::Malformed {
                detail: error.to_string(),
            })?;
        if document.version != AAVE_MARKET_CHECKPOINT_VERSION {
            return Err(CheckpointError::Version {
                stated: document.version,
            });
        }
        let anchor = decode_anchor(&document.anchor)?;
        let mut slots: Vec<Option<TableRows>> = vec![None; CheckpointTable::ALL.len()];
        for entry in document.tables {
            let table = CheckpointTable::from_name(&entry.table).ok_or_else(|| {
                CheckpointError::UnknownTable {
                    name: entry.table.clone(),
                }
            })?;
            let slot = CheckpointTable::ALL
                .iter()
                .position(|known| *known == table)
                .ok_or_else(|| CheckpointError::UnknownTable {
                    name: entry.table.clone(),
                })?;
            if slots[slot].is_some() {
                return Err(CheckpointError::DuplicateTable { name: entry.table });
            }
            slots[slot] = Some(TableRows {
                table,
                rows: decode_rows(table, &entry.columns, entry.rows)?,
            });
        }

        let mut tables = Vec::with_capacity(CheckpointTable::ALL.len());
        let mut missing: Vec<&'static str> = Vec::new();
        for (slot, table) in slots.into_iter().zip(CheckpointTable::ALL) {
            match slot {
                Some(rows) => tables.push(rows),
                None => missing.push(table.name()),
            }
        }
        if !missing.is_empty() {
            return Err(CheckpointError::Incomplete {
                missing: missing.join(", "),
            });
        }

        let market_rows = rows_of(&tables, CheckpointTable::Markets);
        let [market_row] = market_rows else {
            return Err(CheckpointError::Malformed {
                detail: format!(
                    "the payload carries {} aave_v3_markets rows; a checkpoint carries exactly one",
                    market_rows.len()
                ),
            });
        };
        let row_market = integer_cell(market_row, CheckpointTable::Markets, "id")?;
        if row_market != document.market.id {
            return Err(CheckpointError::Scope {
                detail: format!(
                    "the market row names market {row_market}, not the payload's {}",
                    document.market.id
                ),
            });
        }
        let row_chain = integer_cell(market_row, CheckpointTable::Markets, "chain_id")?;
        if row_chain != document.market.chain_id {
            return Err(CheckpointError::Scope {
                detail: format!(
                    "the market row names chain {row_chain}, not the payload's {}",
                    document.market.chain_id
                ),
            });
        }
        validate_scope(&tables, document.market.id)?;

        Ok(Self {
            market_id: document.market.id,
            chain_id: document.market.chain_id,
            anchor,
            tables,
        })
    }

    /// Replace this checkpoint market's children with the snapshot's rows.
    ///
    /// The restore runs inside the transaction it is handed: it deletes the
    /// market's current rows children-first, restates the market row's identity
    /// columns, and inserts the snapshot's rows parents-first. Surrogate ids and
    /// global rows are preserved, the market's cursor/origin/eligibility columns
    /// are left to the continuous commit, and the frame, delta, and checkpoint
    /// evidence tables are untouched.
    ///
    /// # Errors
    ///
    /// [`CheckpointError::Anchor`] when the database holds no row for the
    /// checkpoint market, and [`CheckpointError::Sqlite`] for a constraint,
    /// foreign-key, or write failure — in every case the caller's transaction is
    /// the only thing that can commit, so nothing partial survives.
    pub(crate) fn restore_on(&self, transaction: &Transaction<'_>) -> Result<(), CheckpointError> {
        let held: bool = transaction
            .query_row(
                "SELECT 1 FROM aave_v3_markets WHERE id = ?1",
                [self.market_id],
                |_row| Ok(true),
            )
            .optional()?
            .unwrap_or(false);
        if !held {
            return Err(CheckpointError::Anchor {
                detail: format!(
                    "the database holds no aave_v3_markets row {}",
                    self.market_id
                ),
            });
        }

        for table in CheckpointTable::DELETE_ORDER {
            transaction.execute(&table.delete_sql(), [self.market_id])?;
        }

        let [market_row] = rows_of(&self.tables, CheckpointTable::Markets) else {
            return Err(CheckpointError::Malformed {
                detail: "the snapshot carries no market row".to_string(),
            });
        };
        let rewritten = transaction.execute(
            MARKET_IDENTITY_UPDATE,
            params![
                integer_cell(market_row, CheckpointTable::Markets, "chain_id")?,
                text_cell(market_row, CheckpointTable::Markets, "name")?,
                integer_cell(market_row, CheckpointTable::Markets, "active")?,
                self.market_id,
            ],
        )?;
        if rewritten != 1 {
            return Err(CheckpointError::Anchor {
                detail: format!(
                    "the market row {} was rewritten as {rewritten} rows",
                    self.market_id
                ),
            });
        }

        for table in CheckpointTable::INSERT_ORDER {
            let rows = rows_of(&self.tables, table);
            if rows.is_empty() {
                continue;
            }
            let mut statement = transaction.prepare(&table.insert_sql())?;
            for row in rows {
                statement.execute(params_from_iter(row.iter().map(CheckpointValue::to_sql)))?;
            }
        }
        for table in CheckpointTable::INSERT_ORDER {
            let Some(restored_max) = rows_of(&self.tables, table)
                .iter()
                .filter_map(|row| row.first().and_then(CheckpointValue::as_integer))
                .max()
            else {
                continue;
            };
            crate::identity::reserve_identity_id_on_conn(transaction, table.name(), restored_max)
                .map_err(rusqlite::Error::from)?;
        }
        Ok(())
    }

    /// The market this snapshot belongs to.
    #[must_use]
    pub(crate) const fn market_id(&self) -> i64 {
        self.market_id
    }

    /// The chain the checkpointed market trades on.
    #[must_use]
    pub(crate) const fn chain_id(&self) -> i64 {
        self.chain_id
    }

    /// The snapshot's exact block height.
    #[must_use]
    pub(crate) const fn anchor_height(&self) -> u64 {
        self.anchor.height
    }

    /// The snapshot's exact block hash.
    #[must_use]
    pub(crate) const fn anchor_hash(&self) -> B256 {
        self.anchor.hash
    }
}

/// Capture one market's checkpoint payload, cross-checked against `metadata`.
///
/// Rows stream from the market's own relations into the versioned document; the
/// market's stored anchor (its branch cursor, or its numeric mirror) must be the
/// anchor `metadata` states, and the market row it names must exist. This is the
/// baseline capture: the rows are the state the market's own cursor names.
///
/// # Errors
///
/// [`CheckpointError::Version`] when `metadata` states another encoding version,
/// [`CheckpointError::Anchor`] when the market row or its exact anchor is
/// missing or is not `metadata`'s, [`CheckpointError::Columns`] when a covered
/// table declares a column this codec does not carry, and
/// [`CheckpointError::Value`] for a cell that is not `NULL`, `INTEGER`, or
/// `TEXT`.
pub(crate) fn capture_market_checkpoint(
    connection: &Connection,
    metadata: &CheckpointMetadata,
) -> Result<CheckpointRecord, CheckpointError> {
    require_encoding(metadata)?;
    let anchor = stored_market_anchor(connection, metadata.market_id())?;
    if anchor.height != metadata.height() {
        return Err(CheckpointError::Anchor {
            detail: format!(
                "the market's stored anchor is block {}, not the checkpoint's {}",
                anchor.height,
                metadata.height()
            ),
        });
    }
    if anchor.hash != metadata.hash() {
        return Err(CheckpointError::Anchor {
            detail: format!(
                "the market's stored anchor hash is {}, not the checkpoint's {}",
                alloy::hex::encode_prefixed(anchor.hash),
                alloy::hex::encode_prefixed(metadata.hash())
            ),
        });
    }
    encode_market_checkpoint(connection, metadata)
}

/// Capture one market's rows as the checkpoint at `metadata`'s terminal block,
/// from inside the chunk that already applied that block.
///
/// The rows this capture streams are the chunk's own post-apply state, while the
/// market's cursors still name the parent the chunk extends: a frame's cursor,
/// mirror, and branch are the commit's to write, after this capture. So the
/// anchor the market stores is `parent`, and both halves of it — the continuous
/// branch cursor and the numeric mirror beside it — must be exactly that.
///
/// # Errors
///
/// [`CheckpointError::Version`] when `metadata` states another encoding
/// version, [`CheckpointError::Anchor`] when `metadata` names another market,
/// when the market row, its branch cursor, or its numeric mirror is missing, or
/// when either stored anchor is not `parent`, [`CheckpointError::Columns`] for
/// a covered table whose declared columns drifted, and
/// [`CheckpointError::Value`] for a cell that is not `NULL`, `INTEGER`, or
/// `TEXT`.
pub(crate) fn capture_market_checkpoint_over(
    connection: &Connection,
    metadata: &CheckpointMetadata,
    parent: BranchCursor,
) -> Result<CheckpointRecord, CheckpointError> {
    require_encoding(metadata)?;
    let market_id = parent.market_id();
    if metadata.market_id() != market_id {
        return Err(CheckpointError::Anchor {
            detail: format!(
                "the checkpoint names market {}, not the parent anchor's {market_id}",
                metadata.market_id()
            ),
        });
    }
    let branch =
        stored_branch_anchor(connection, market_id)?.ok_or_else(|| CheckpointError::Anchor {
            detail: format!(
                "market {market_id} stores no continuous branch cursor to capture over"
            ),
        })?;
    require_stored_anchor(branch, parent, "the market's stored branch anchor")?;
    let mirror =
        stored_mirror_anchor(connection, market_id)?.ok_or_else(|| CheckpointError::Anchor {
            detail: format!("market {market_id} stores no numeric anchor to capture over"),
        })?;
    require_stored_anchor(mirror, parent, "the market's stored numeric anchor")?;
    encode_market_checkpoint(connection, metadata)
}

/// Render one market's rows into `metadata`'s document: the market, chain, and
/// anchor the checkpoint states, and every covered relation's rows as the
/// transaction holds them now.
fn encode_market_checkpoint(
    connection: &Connection,
    metadata: &CheckpointMetadata,
) -> Result<CheckpointRecord, CheckpointError> {
    let market_id = metadata.market_id();
    let chain_id = stored_market_chain(connection, market_id)?;
    let mut payload = String::with_capacity(1024);
    payload.push_str("{\"version\":");
    push_json_string(&mut payload, AAVE_MARKET_CHECKPOINT_VERSION);
    let _ = write!(
        payload,
        ",\"market\":{{\"id\":{market_id},\"chain_id\":{chain_id}}},\"anchor\":{{\"block_number\":{},\"block_hash\":",
        metadata.height()
    );
    push_json_string(&mut payload, &alloy::hex::encode_prefixed(metadata.hash()));
    payload.push_str("},\"tables\":[");
    for (position, table) in CheckpointTable::ALL.into_iter().enumerate() {
        if position > 0 {
            payload.push(',');
        }
        write_table(connection, market_id, table, &mut payload)?;
    }
    payload.push_str("]}");

    Ok(CheckpointRecord::new(metadata.clone(), payload)?)
}

/// Refuse a metadata that states another encoding version than this codec's.
fn require_encoding(metadata: &CheckpointMetadata) -> Result<(), CheckpointError> {
    if metadata.encoding_version() == AAVE_MARKET_CHECKPOINT_VERSION {
        return Ok(());
    }
    Err(CheckpointError::Version {
        stated: metadata.encoding_version().to_string(),
    })
}

/// Refuse a stored anchor that is not `parent`.
fn require_stored_anchor(
    stored: MarketAnchor,
    parent: BranchCursor,
    described: &str,
) -> Result<(), CheckpointError> {
    if stored.height != parent.height() {
        return Err(CheckpointError::Anchor {
            detail: format!(
                "{described} is block {}, not the parent block {}",
                stored.height,
                parent.height()
            ),
        });
    }
    if stored.hash != parent.hash() {
        return Err(CheckpointError::Anchor {
            detail: format!(
                "{described} hash is {}, not the parent block's {}",
                alloy::hex::encode_prefixed(stored.hash),
                alloy::hex::encode_prefixed(parent.hash())
            ),
        });
    }
    Ok(())
}

/// The market's exact anchor: its branch cursor when it has one, else its
/// numeric mirror.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct MarketAnchor {
    height: u64,
    hash: B256,
}

/// The payload document this codec reads.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PayloadDocument {
    version: String,
    market: MarketDocument,
    anchor: AnchorDocument,
    tables: Vec<TableDocument>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MarketDocument {
    id: i64,
    chain_id: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AnchorDocument {
    block_number: i64,
    block_hash: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TableDocument {
    table: String,
    columns: Vec<String>,
    rows: Vec<Vec<serde_json::Value>>,
}

/// Why a payload or the market it names cannot be a checkpoint of this codec.
#[derive(Debug, thiserror::Error)]
pub enum CheckpointError {
    /// The payload or the metadata states another encoding version.
    #[error("checkpoint version {stated:?} is not {AAVE_MARKET_CHECKPOINT_VERSION:?}")]
    Version {
        /// The version that was stated.
        stated: String,
    },

    /// The payload is not this codec's document shape.
    #[error("checkpoint payload is malformed: {detail}")]
    Malformed {
        /// What the document got wrong.
        detail: String,
    },

    /// The payload names a table outside [`CheckpointTable`].
    #[error("checkpoint payload names unknown table {name:?}")]
    UnknownTable {
        /// The unrecognized table name.
        name: String,
    },

    /// The payload carries one table more than once.
    #[error("checkpoint payload states table {name:?} twice")]
    DuplicateTable {
        /// The repeated table name.
        name: String,
    },

    /// The payload omits a table every checkpoint carries.
    #[error("checkpoint payload is missing the required tables {missing}")]
    Incomplete {
        /// The missing table names.
        missing: String,
    },

    /// A table's column list is not the one [`CheckpointTable::columns`]
    /// declares.
    #[error("checkpoint table {table} does not carry its declared columns: {detail}")]
    Columns {
        /// The table whose columns disagree.
        table: String,
        /// The disagreement.
        detail: String,
    },

    /// One row repeats a surrogate id an earlier row states.
    #[error("checkpoint table {table} carries surrogate id {id} twice")]
    DuplicateRow {
        /// The table holding the repeat.
        table: String,
        /// The repeated surrogate id.
        id: i64,
    },

    /// A cell is not a value these tables hold.
    #[error("checkpoint table {table} carries an invalid cell: {detail}")]
    Value {
        /// The table holding the cell.
        table: String,
        /// What the cell states instead.
        detail: String,
    },

    /// A row names a market, user, asset, or category the payload does not
    /// carry: the payload is not this market's own children.
    #[error("checkpoint payload carries a row outside the checkpoint market: {detail}")]
    Scope {
        /// The row that leaves the market's scope.
        detail: String,
    },

    /// The market row or its exact anchor is missing, or names another position.
    #[error("checkpoint anchor: {detail}")]
    Anchor {
        /// The missing or disagreeing anchor.
        detail: String,
    },

    /// The checkpoint record's own identity refused the metadata or payload.
    #[error(transparent)]
    Evidence(#[from] EvidenceError),

    /// The `SQLite` statement failed.
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
}

/// Quote one identifier from the closed column vocabulary.
fn quoted_list(columns: &[&str]) -> String {
    columns
        .iter()
        .map(|column| format!("\"{column}\""))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The market's stored chain, refusing a market the database does not hold.
fn stored_market_chain(connection: &Connection, market_id: i64) -> Result<i64, CheckpointError> {
    connection
        .query_row(
            "SELECT chain_id FROM aave_v3_markets WHERE id = ?1",
            [market_id],
            |row| row.get(0),
        )
        .optional()?
        .ok_or_else(|| CheckpointError::Anchor {
            detail: format!("the database holds no aave_v3_markets row {market_id}"),
        })
}

/// The market's stored anchor, from its branch cursor or its numeric mirror.
fn stored_market_anchor(
    connection: &Connection,
    market_id: i64,
) -> Result<MarketAnchor, CheckpointError> {
    if let Some(branch) = stored_branch_anchor(connection, market_id)? {
        return Ok(branch);
    }
    stored_mirror_anchor(connection, market_id)?.ok_or_else(|| CheckpointError::Anchor {
        detail: format!(
            "market {market_id} stores no exact anchor: no branch cursor and no numeric mirror"
        ),
    })
}

/// The market's continuous branch cursor, when it stores one.
fn stored_branch_anchor(
    connection: &Connection,
    market_id: i64,
) -> Result<Option<MarketAnchor>, CheckpointError> {
    let branch: Option<(i64, String)> = connection
        .query_row(BRANCH_ANCHOR_READ, [market_id], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .optional()?;
    branch
        .map(|(height, hash)| anchor_from_columns(height, &hash))
        .transpose()
}

/// The market's numeric mirror, when the row carries both halves.
fn stored_mirror_anchor(
    connection: &Connection,
    market_id: i64,
) -> Result<Option<MarketAnchor>, CheckpointError> {
    let mirror: Option<(Option<i64>, Option<String>)> = connection
        .query_row(MIRROR_ANCHOR_READ, [market_id], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .optional()?;
    match mirror {
        Some((Some(height), Some(hash))) => Ok(Some(anchor_from_columns(height, &hash)?)),
        _ => Ok(None),
    }
}

/// The anchor a stored `(block_number, block_hash)` pair states.
fn anchor_from_columns(height: i64, hash: &str) -> Result<MarketAnchor, CheckpointError> {
    let height = u64::try_from(height).map_err(|_| CheckpointError::Anchor {
        detail: format!("the stored anchor height {height} is not a chain height"),
    })?;
    Ok(MarketAnchor {
        height,
        hash: parse_hash("checkpoint anchor", hash)?,
    })
}

/// The anchor a payload document states.
fn decode_anchor(anchor: &AnchorDocument) -> Result<MarketAnchor, CheckpointError> {
    let height = u64::try_from(anchor.block_number).map_err(|_| CheckpointError::Malformed {
        detail: format!(
            "the anchor block number {} is not a chain height",
            anchor.block_number
        ),
    })?;
    let hash = parse_hash("checkpoint anchor", &anchor.block_hash).map_err(|error| {
        CheckpointError::Malformed {
            detail: error.to_string(),
        }
    })?;
    Ok(MarketAnchor { height, hash })
}

/// Stream one table's rows into the payload.
fn write_table(
    connection: &Connection,
    market_id: i64,
    table: CheckpointTable,
    out: &mut String,
) -> Result<(), CheckpointError> {
    validate_declared_columns(connection, table)?;
    out.push_str("{\"table\":");
    push_json_string(out, table.name());
    out.push_str(",\"columns\":[");
    for (position, column) in table.columns().iter().enumerate() {
        if position > 0 {
            out.push(',');
        }
        push_json_string(out, column);
    }
    out.push_str("],\"rows\":[");
    let mut statement = connection.prepare(&table.select_sql())?;
    let mut rows = statement.query([market_id])?;
    let mut first = true;
    while let Some(row) = rows.next()? {
        if !first {
            out.push(',');
        }
        first = false;
        out.push('[');
        for (position, column) in table.columns().iter().enumerate() {
            if position > 0 {
                out.push(',');
            }
            write_cell(out, row.get_ref(position)?, table.name(), column)?;
        }
        out.push(']');
    }
    out.push_str("]}");
    Ok(())
}

/// Stream one cell into the payload as the storage class it states.
fn write_cell(
    out: &mut String,
    cell: ValueRef<'_>,
    table: &str,
    column: &str,
) -> Result<(), CheckpointError> {
    match cell {
        ValueRef::Null => out.push_str("null"),
        ValueRef::Integer(integer) => {
            let _ = write!(out, "{integer}");
        }
        ValueRef::Text(text) => {
            let text = std::str::from_utf8(text).map_err(|_| CheckpointError::Value {
                table: table.to_string(),
                detail: format!("column {column} carries TEXT that is not UTF-8"),
            })?;
            push_json_string(out, text);
        }
        ValueRef::Real(_) => {
            return Err(CheckpointError::Value {
                table: table.to_string(),
                detail: format!("column {column} carries a REAL value"),
            });
        }
        ValueRef::Blob(_) => {
            return Err(CheckpointError::Value {
                table: table.to_string(),
                detail: format!("column {column} carries a BLOB value"),
            });
        }
    }
    Ok(())
}

/// Refuse a table whose declared columns drifted from the carried ones, so an
/// exact restore cannot silently drop a column a migration added.
fn validate_declared_columns(
    connection: &Connection,
    table: CheckpointTable,
) -> Result<(), CheckpointError> {
    let mut statement = connection.prepare(&format!("PRAGMA table_info(\"{}\")", table.name()))?;
    let mut rows = statement.query([])?;
    let mut declared: Vec<String> = Vec::new();
    while let Some(row) = rows.next()? {
        declared.push(row.get(1)?);
    }
    let expected: Vec<String> = match table {
        CheckpointTable::Markets => declared
            .iter()
            .filter(|column| !MUTABLE_MARKET_COLUMNS.contains(&column.as_str()))
            .cloned()
            .collect(),
        _ => declared,
    };
    let carried: Vec<String> = table
        .columns()
        .iter()
        .map(|column| (*column).to_string())
        .collect();
    if expected != carried {
        return Err(CheckpointError::Columns {
            table: table.name().to_string(),
            detail: format!("declared {expected:?}, carried {carried:?}"),
        });
    }
    Ok(())
}

/// Decode one table's rows, refusing a column list or cell outside the codec.
fn decode_rows(
    table: CheckpointTable,
    columns: &[String],
    rows: Vec<Vec<serde_json::Value>>,
) -> Result<Vec<Vec<CheckpointValue>>, CheckpointError> {
    let declared = table.columns();
    let same = columns.len() == declared.len()
        && columns
            .iter()
            .zip(declared)
            .all(|(carried, expected)| carried == expected);
    if !same {
        return Err(CheckpointError::Columns {
            table: table.name().to_string(),
            detail: format!("carried {columns:?}, declared {declared:?}"),
        });
    }

    let mut decoded: Vec<Vec<CheckpointValue>> = Vec::with_capacity(rows.len());
    for row in rows {
        if row.len() != declared.len() {
            return Err(CheckpointError::Value {
                table: table.name().to_string(),
                detail: format!(
                    "a row carries {} cells for {} columns",
                    row.len(),
                    declared.len()
                ),
            });
        }
        let mut cells = Vec::with_capacity(declared.len());
        for (cell, column) in row.into_iter().zip(declared) {
            cells.push(decode_cell(table, column, cell)?);
        }
        decoded.push(cells);
    }

    let mut seen: HashSet<i64> = HashSet::with_capacity(decoded.len());
    for row in &decoded {
        let id = integer_cell(row, table, "id")?;
        if !seen.insert(id) {
            return Err(CheckpointError::DuplicateRow {
                table: table.name().to_string(),
                id,
            });
        }
    }
    Ok(decoded)
}

/// Decode one cell as the storage class it states.
fn decode_cell(
    table: CheckpointTable,
    column: &str,
    cell: serde_json::Value,
) -> Result<CheckpointValue, CheckpointError> {
    let value = match cell {
        serde_json::Value::Null => CheckpointValue::Null,
        serde_json::Value::String(text) => CheckpointValue::Text(text),
        serde_json::Value::Number(number) => {
            let integer = number.as_i64().ok_or_else(|| CheckpointError::Value {
                table: table.name().to_string(),
                detail: format!("column {column} carries {number}, not a SQLite INTEGER"),
            })?;
            CheckpointValue::Integer(integer)
        }
        other => {
            return Err(CheckpointError::Value {
                table: table.name().to_string(),
                detail: format!("column {column} carries {other}, not NULL, INTEGER, or TEXT"),
            });
        }
    };
    Ok(value)
}

/// Refuse rows that reference parents the payload does not carry, rows of a
/// market the payload does not name, and GHO rows no checkpoint asset token
/// relates to.
fn validate_scope(tables: &[TableRows], market_id: i64) -> Result<(), CheckpointError> {
    validate_market_rows(tables, market_id)?;
    validate_asset_rows(tables)?;
    validate_position_rows(tables)?;
    validate_gho_rows(tables)
}

/// Refuse a row naming another market than the checkpoint's.
fn validate_market_rows(tables: &[TableRows], market_id: i64) -> Result<(), CheckpointError> {
    for table in [
        CheckpointTable::Assets,
        CheckpointTable::Contracts,
        CheckpointTable::EmodeCategories,
        CheckpointTable::Users,
    ] {
        for row in rows_of(tables, table) {
            let named = integer_cell(row, table, "market_id")?;
            if named != market_id {
                return Err(CheckpointError::Scope {
                    detail: format!(
                        "{} carries a row for market {named}, not the checkpoint's {market_id}",
                        table.name()
                    ),
                });
            }
        }
    }
    Ok(())
}

/// Refuse an asset, asset configuration, or user naming a parent the payload does
/// not carry.
fn validate_asset_rows(tables: &[TableRows]) -> Result<(), CheckpointError> {
    let asset_ids = surrogate_ids(rows_of(tables, CheckpointTable::Assets));
    let emode_ids = surrogate_ids(rows_of(tables, CheckpointTable::EmodeCategories));

    for row in rows_of(tables, CheckpointTable::Assets) {
        let category = optional_integer_cell(row, CheckpointTable::Assets, "e_mode_category_id")?;
        if let Some(category) = category {
            if !emode_ids.contains(&category) {
                return Err(CheckpointError::Scope {
                    detail: format!(
                        "aave_v3_assets references e-mode category {category}, which the payload does not carry"
                    ),
                });
            }
        }
    }

    for row in rows_of(tables, CheckpointTable::AssetConfigs) {
        let asset = integer_cell(row, CheckpointTable::AssetConfigs, "asset_id")?;
        if !asset_ids.contains(&asset) {
            return Err(CheckpointError::Scope {
                detail: format!(
                    "aave_v3_asset_configs references asset {asset}, which the payload does not carry"
                ),
            });
        }
        let category =
            optional_integer_cell(row, CheckpointTable::AssetConfigs, "e_mode_category_id")?;
        if let Some(category) = category {
            if !emode_ids.contains(&category) {
                return Err(CheckpointError::Scope {
                    detail: format!(
                        "aave_v3_asset_configs references e-mode category {category}, which the payload does not carry"
                    ),
                });
            }
        }
    }

    for row in rows_of(tables, CheckpointTable::Users) {
        let asset = optional_integer_cell(
            row,
            CheckpointTable::Users,
            "isolation_mode_collateral_asset_id",
        )?;
        if let Some(asset) = asset {
            if !asset_ids.contains(&asset) {
                return Err(CheckpointError::Scope {
                    detail: format!(
                        "aave_v3_users references collateral asset {asset}, which the payload does not carry"
                    ),
                });
            }
        }
    }
    Ok(())
}

/// Refuse a position or collateral configuration naming a user the payload does
/// not carry.
fn validate_position_rows(tables: &[TableRows]) -> Result<(), CheckpointError> {
    let user_ids = surrogate_ids(rows_of(tables, CheckpointTable::Users));
    let asset_ids = surrogate_ids(rows_of(tables, CheckpointTable::Assets));
    for table in [
        CheckpointTable::CollateralPositions,
        CheckpointTable::DebtPositions,
        CheckpointTable::UserCollateralConfigs,
    ] {
        for row in rows_of(tables, table) {
            let user = integer_cell(row, table, "user_id")?;
            if !user_ids.contains(&user) {
                return Err(CheckpointError::Scope {
                    detail: format!(
                        "{} references user {user}, which the payload does not carry",
                        table.name()
                    ),
                });
            }
            let asset = integer_cell(row, table, "asset_id")?;
            if !asset_ids.contains(&asset) {
                return Err(CheckpointError::Scope {
                    detail: format!(
                        "{} references asset {asset}, which the payload does not carry",
                        table.name()
                    ),
                });
            }
        }
    }
    Ok(())
}

/// Refuse a GHO row no checkpoint asset token relates to.
fn validate_gho_rows(tables: &[TableRows]) -> Result<(), CheckpointError> {
    let asset_tokens = asset_token_identities(rows_of(tables, CheckpointTable::Assets))?;
    for row in rows_of(tables, CheckpointTable::GhoTokens) {
        let token = integer_cell(row, CheckpointTable::GhoTokens, "token_id")?;
        let variable = optional_integer_cell(row, CheckpointTable::GhoTokens, "v_token_id")?;
        let related = asset_tokens.contains(&token)
            || variable.is_some_and(|token| asset_tokens.contains(&token));
        if !related {
            return Err(CheckpointError::Scope {
                detail: format!(
                    "aave_gho_tokens row names tokens {token} and {variable:?}, none of which is one of the checkpoint's asset tokens"
                ),
            });
        }
    }
    Ok(())
}

/// One table's rows in the canonical table order.
fn rows_of(tables: &[TableRows], table: CheckpointTable) -> &[Vec<CheckpointValue>] {
    tables
        .iter()
        .find(|entry| entry.table == table)
        .map_or(&[], |entry| entry.rows.as_slice())
}

/// The surrogate ids a table's rows carry.
fn surrogate_ids(rows: &[Vec<CheckpointValue>]) -> HashSet<i64> {
    rows.iter()
        .filter_map(|row| row.first())
        .filter_map(CheckpointValue::as_integer)
        .collect()
}

/// The underlying and variable-debt token identities the checkpoint's assets
/// name: the set a GHO row must relate to.
fn asset_token_identities(rows: &[Vec<CheckpointValue>]) -> Result<HashSet<i64>, CheckpointError> {
    let mut tokens = HashSet::with_capacity(rows.len() * 2);
    for row in rows {
        tokens.insert(integer_cell(
            row,
            CheckpointTable::Assets,
            "underlying_asset_id",
        )?);
        tokens.insert(integer_cell(row, CheckpointTable::Assets, "v_token_id")?);
    }
    Ok(tokens)
}

/// One named cell of a row.
fn cell<'a>(
    row: &'a [CheckpointValue],
    table: CheckpointTable,
    column: &str,
) -> Option<&'a CheckpointValue> {
    table
        .columns()
        .iter()
        .position(|known| *known == column)
        .and_then(|position| row.get(position))
}

/// One cell that must be a `SQLite` `INTEGER`.
fn integer_cell(
    row: &[CheckpointValue],
    table: CheckpointTable,
    column: &str,
) -> Result<i64, CheckpointError> {
    match cell(row, table, column) {
        Some(CheckpointValue::Integer(integer)) => Ok(*integer),
        _ => Err(CheckpointError::Value {
            table: table.name().to_string(),
            detail: format!("column {column} is not a SQLite INTEGER"),
        }),
    }
}

/// One cell that is either `NULL` or a `SQLite` `INTEGER`.
fn optional_integer_cell(
    row: &[CheckpointValue],
    table: CheckpointTable,
    column: &str,
) -> Result<Option<i64>, CheckpointError> {
    match cell(row, table, column) {
        Some(CheckpointValue::Null) => Ok(None),
        Some(CheckpointValue::Integer(integer)) => Ok(Some(*integer)),
        _ => Err(CheckpointError::Value {
            table: table.name().to_string(),
            detail: format!("column {column} is neither NULL nor a SQLite INTEGER"),
        }),
    }
}

/// One cell that must be `SQLite` `TEXT`.
fn text_cell(
    row: &[CheckpointValue],
    table: CheckpointTable,
    column: &str,
) -> Result<String, CheckpointError> {
    match cell(row, table, column) {
        Some(CheckpointValue::Text(text)) => Ok(text.clone()),
        _ => Err(CheckpointError::Value {
            table: table.name().to_string(),
            detail: format!("column {column} is not SQLite TEXT"),
        }),
    }
}

#[cfg(test)]
mod tests;
