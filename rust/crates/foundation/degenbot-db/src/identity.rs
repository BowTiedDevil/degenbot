//! Durable monotonic surrogate identity allocation and the identity-creation
//! journal (card LPRXIO, ADR-111 D12).
//!
//! A surrogate row id is a LOGICAL identity: one id names exactly one logical
//! row for all time. Two mechanisms make that true and they are both explicit
//! rather than `SQLite`'s default rowid behavior:
//!
//! - the durable sequence (`aave_v3_identity_sequences`) allocates every
//!   identity-row id and is never rewound by a deletion, so zero-balance
//!   cleanup and market purges cannot hand a dead id to a different logical
//!   row;
//! - the identity-creation journal (`aave_v3_identity_creations`) records every
//!   identity-row creation with the row exactly as it was inserted, in the
//!   transaction that created it, so continuous recovery can recreate the row
//!   at its exact id before the retained deltas that name it apply.
//!
//! The journal is written only in continuous mode — a backfill, forward, or
//! fixture write never creates a journal row — and by the chunk commit that
//! owns the creations: a continuous chunk attaches the pending rows bound to
//! its frame's parent to that frame (so a chunk that refuses and is retried
//! over the same parent, or a process that restarts between preparation and
//! commit, still carries every identity its deltas name), and a commit whose
//! parent replaced that branch discards the stale pending rows. The recovery's
//! abandon-delete and the reaper clear pending rows under the same binding. A
//! checkpoint restore and a recovery replay reserve their explicit ids in the
//! sequence and write no journal entry: the rows they insert are the base's,
//! not a creation the replay must reproduce.

use rusqlite::{params, Connection, OptionalExtension};

use crate::error::DbError;

/// The schema tag of one journaled creation row's encoding.
pub const IDENTITY_CREATION_ENCODING: &str = "aave.identity-creation/v1";

/// One identity relation whose surrogate ids the evidence names.
///
/// The column sets are the checkpoint codec's own row shapes (`id` first), so
/// a journaled creation and a checkpoint row state the same row vocabulary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IdentityTable {
    /// `aave_v3_users`.
    Users,
    /// `aave_v3_collateral_positions`.
    CollateralPositions,
    /// `aave_v3_debt_positions`.
    DebtPositions,
    /// `aave_v3_user_collateral_configs`.
    UserCollateralConfigs,
    /// `aave_v3_asset_configs`.
    AssetConfigs,
    /// `aave_v3_emode_categories`.
    EmodeCategories,
    /// `aave_v3_contracts`.
    Contracts,
    /// `aave_v3_assets`.
    Assets,
}

impl IdentityTable {
    /// Every journaled relation, in schema order.
    pub const ALL: &'static [Self] = &[
        Self::CollateralPositions,
        Self::DebtPositions,
        Self::UserCollateralConfigs,
        Self::AssetConfigs,
        Self::EmodeCategories,
        Self::Contracts,
        Self::Assets,
        Self::Users,
    ];

    /// The relation a stored `table_name` states.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|table| table.name() == name)
    }

    /// The relation's stored table name.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Users => "aave_v3_users",
            Self::CollateralPositions => "aave_v3_collateral_positions",
            Self::DebtPositions => "aave_v3_debt_positions",
            Self::UserCollateralConfigs => "aave_v3_user_collateral_configs",
            Self::AssetConfigs => "aave_v3_asset_configs",
            Self::EmodeCategories => "aave_v3_emode_categories",
            Self::Contracts => "aave_v3_contracts",
            Self::Assets => "aave_v3_assets",
        }
    }

    /// The row's columns in stored order, `id` first.
    #[must_use]
    pub const fn columns(self) -> &'static [&'static str] {
        match self {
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
            Self::CollateralPositions | Self::DebtPositions => {
                &["id", "user_id", "asset_id", "balance", "last_index"]
            }
            Self::UserCollateralConfigs => &["id", "user_id", "asset_id", "enabled"],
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
            Self::Contracts => &["id", "market_id", "name", "address", "revision"],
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
        }
    }

    /// The columns naming the row's stable natural key, in column order: the
    /// key one logical row holds for all time. `None` for a relation whose
    /// key columns move (`aave_v3_contracts.address` rotates in place), whose
    /// identity is therefore proved by the id alone.
    #[must_use]
    pub const fn natural_key(self) -> Option<&'static [&'static str]> {
        match self {
            Self::Users => Some(&["market_id", "address"]),
            Self::CollateralPositions | Self::DebtPositions | Self::UserCollateralConfigs => {
                Some(&["user_id", "asset_id"])
            }
            Self::AssetConfigs => Some(&["asset_id"]),
            Self::EmodeCategories => Some(&["market_id", "category_id"]),
            Self::Contracts => None,
            Self::Assets => Some(&["market_id", "underlying_asset_id"]),
        }
    }

    /// The columns whose values a creation probe matches a row by: the key the
    /// create branch's own get-or-create probe reads.
    #[must_use]
    pub const fn creation_key(self) -> &'static [&'static str] {
        match self {
            Self::Users => &["market_id", "address"],
            Self::CollateralPositions | Self::DebtPositions | Self::UserCollateralConfigs => {
                &["user_id", "asset_id"]
            }
            Self::AssetConfigs => &["asset_id"],
            Self::EmodeCategories => &["market_id", "category_id"],
            Self::Contracts => &["market_id", "name", "address"],
            Self::Assets => &["market_id", "underlying_asset_id"],
        }
    }
}

/// One stored row cell, typed by the storage class it round trips.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdentityCell {
    /// `NULL`.
    Null,
    /// An `INTEGER` cell.
    Integer(i64),
    /// A `TEXT` cell.
    Text(String),
}

impl IdentityCell {
    fn to_sql(&self) -> rusqlite::types::Value {
        match self {
            Self::Null => rusqlite::types::Value::Null,
            Self::Integer(value) => rusqlite::types::Value::Integer(*value),
            Self::Text(value) => rusqlite::types::Value::Text(value.clone()),
        }
    }

    fn to_json(&self) -> serde_json::Value {
        match self {
            Self::Null => serde_json::Value::Null,
            Self::Integer(value) => serde_json::json!(value),
            Self::Text(value) => serde_json::json!(value),
        }
    }

    fn from_json(value: &serde_json::Value) -> Option<Self> {
        match value {
            serde_json::Value::Null => Some(Self::Null),
            serde_json::Value::Number(number) => number.as_i64().map(Self::Integer),
            serde_json::Value::String(text) => Some(Self::Text(text.clone())),
            _ => None,
        }
    }

    /// The cell as a stored `INTEGER`, when it is one.
    #[must_use]
    pub fn as_integer(&self) -> Option<i64> {
        match self {
            Self::Integer(value) => Some(*value),
            Self::Null | Self::Text(_) => None,
        }
    }
}

/// Why a journaled creation row could not be decoded or replayed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum IdentityCreationError {
    /// The encoding is not this codec's document.
    #[error("identity creation {table} id={id} is not {IDENTITY_CREATION_ENCODING}: {detail}")]
    Malformed {
        /// The relation the row names.
        table: String,
        /// The row id the journal states.
        id: i64,
        /// What the decoder refused.
        detail: String,
    },
    /// The row is not one the relation declares.
    #[error("identity creation {table} id={id} does not state its declared columns: {detail}")]
    Shape {
        /// The relation the row names.
        table: String,
        /// The row id the journal states.
        id: i64,
        /// What the decoder refused.
        detail: String,
    },
    /// The replay's state disagrees with the creation's identity: the natural
    /// key is occupied by another id, or the id exists as another logical row.
    /// The evidence cannot name one logical row, so the replay refuses instead
    /// of writing the wrong one.
    #[error("identity creation {table} id={id} disagrees with the replayed state: {detail}")]
    Disagreement {
        /// The relation the row names.
        table: String,
        /// The row id the journal states.
        id: i64,
        /// The two identities the state and the evidence name.
        detail: String,
    },
}

/// The relations whose surrogate ids the durable sequence allocates: every
/// journaled relation plus the three chain-scoped identities whose rows a
/// checkpoint restore does not carry (`erc20_tokens`, `aave_gho_tokens`, and
/// the market row itself).
const SEQUENCED_TABLES: [&str; 11] = [
    "aave_v3_users",
    "aave_v3_collateral_positions",
    "aave_v3_debt_positions",
    "aave_v3_user_collateral_configs",
    "aave_v3_asset_configs",
    "aave_v3_emode_categories",
    "aave_v3_contracts",
    "aave_v3_assets",
    "aave_gho_tokens",
    "aave_v3_markets",
    "erc20_tokens",
];

/// One identity row's creation: the relation, and the row exactly as the
/// creating `INSERT` wrote it, `id` first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdentityCreation {
    table: IdentityTable,
    row: Vec<IdentityCell>,
}

impl IdentityCreation {
    /// The creation of `row` in `table`, in the relation's column order.
    ///
    /// # Errors
    ///
    /// [`IdentityCreationError::Shape`] when the row does not state exactly the
    /// relation's columns, or its `id` is not a positive integer.
    pub fn new(
        table: IdentityTable,
        row: Vec<IdentityCell>,
    ) -> Result<Self, IdentityCreationError> {
        let stated_id = row
            .first()
            .and_then(IdentityCell::as_integer)
            .unwrap_or_default();
        let detail = |detail: String| IdentityCreationError::Shape {
            table: table.name().to_string(),
            id: stated_id,
            detail,
        };
        if row.len() != table.columns().len() {
            return Err(detail(format!(
                "{} cells for {} declared columns",
                row.len(),
                table.columns().len()
            )));
        }
        if row.first().and_then(IdentityCell::as_integer).is_none() {
            return Err(detail("the id cell is not an integer".to_string()));
        }
        if stated_id <= 0 {
            return Err(detail(format!("id {stated_id} is not a positive identity")));
        }
        Ok(Self { table, row })
    }

    /// The relation the row belongs to.
    #[must_use]
    pub const fn table(&self) -> IdentityTable {
        self.table
    }

    /// The row's exact surrogate id.
    #[must_use]
    pub fn id(&self) -> i64 {
        self.row
            .first()
            .and_then(IdentityCell::as_integer)
            .unwrap_or_default()
    }

    /// The row's cells in the relation's column order.
    #[must_use]
    pub fn cells(&self) -> &[IdentityCell] {
        &self.row
    }

    /// The cell one declared column states.
    #[must_use]
    pub fn cell(&self, column: &str) -> Option<&IdentityCell> {
        self.table
            .columns()
            .iter()
            .position(|declared| *declared == column)
            .and_then(|index| self.row.get(index))
    }

    /// The versioned encoding the journal stores.
    #[must_use]
    pub fn encode(&self) -> String {
        serde_json::json!({
            "encoding": IDENTITY_CREATION_ENCODING,
            "row": self.row.iter().map(IdentityCell::to_json).collect::<Vec<_>>(),
        })
        .to_string()
    }

    /// The creation one stored `row_encoding` states for `table`.
    ///
    /// # Errors
    ///
    /// [`IdentityCreationError::Malformed`] for a foreign or malformed
    /// document, and [`IdentityCreationError::Shape`] for a row that does not
    /// state the relation's columns.
    pub fn decode(
        table: IdentityTable,
        row_id: i64,
        encoding: &str,
    ) -> Result<Self, IdentityCreationError> {
        let malformed = |detail: String| IdentityCreationError::Malformed {
            table: table.name().to_string(),
            id: row_id,
            detail,
        };
        let document: serde_json::Value =
            serde_json::from_str(encoding).map_err(|error| malformed(error.to_string()))?;
        let stated = document
            .get("encoding")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| malformed("the document states no encoding tag".to_string()))?;
        if stated != IDENTITY_CREATION_ENCODING {
            return Err(malformed(format!("encoding tag {stated}")));
        }
        let cells = document
            .get("row")
            .and_then(serde_json::Value::as_array)
            .ok_or_else(|| malformed("the document states no row".to_string()))?;
        let row = cells
            .iter()
            .map(|cell| {
                IdentityCell::from_json(cell)
                    .ok_or_else(|| malformed("a cell is not null, integer, or text".to_string()))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let creation = Self::new(table, row)?;
        if creation.id() != row_id {
            return Err(malformed(format!(
                "the row states id {}, not the journal's {row_id}",
                creation.id()
            )));
        }
        Ok(creation)
    }
}

// ── the durable sequence ──────────────────────────────────────────────────

/// Allocate the next surrogate id of `table` from the durable sequence.
///
/// The sequence is monotonic across deletions, restores, and restarts: an id
/// once allocated is never handed out again, so a deleted row's id can never
/// name a different logical row.
///
/// # Errors
///
/// Returns [`DbError::Sqlite`] when the sequence cannot be advanced.
pub fn next_identity_id_on_conn(conn: &Connection, table: &str) -> Result<i64, DbError> {
    conn.execute(
        &format!(
            "INSERT INTO aave_v3_identity_sequences (table_name, next_id) \
             VALUES (?1, (SELECT COALESCE(MAX(id), 0) + 1 FROM {table})) \
             ON CONFLICT(table_name) DO UPDATE \
             SET next_id = max(aave_v3_identity_sequences.next_id + 1, \
                              (SELECT COALESCE(MAX(id), 0) + 1 FROM {table}))"
        ),
        params![table],
    )?;
    Ok(conn.query_row(
        "SELECT next_id FROM aave_v3_identity_sequences WHERE table_name = ?1",
        params![table],
        |row| row.get(0),
    )?)
}

/// Reserve `id` as allocated for `table`: the explicit-id INSERT's own
/// sequence discipline (a checkpoint restore and a recovery replay insert rows
/// whose ids history already handed out, and the sequence must never fall
/// behind them).
///
/// # Errors
///
/// Returns [`DbError::Sqlite`] when the sequence cannot be raised.
pub fn reserve_identity_id_on_conn(conn: &Connection, table: &str, id: i64) -> Result<(), DbError> {
    conn.execute(
        "INSERT INTO aave_v3_identity_sequences (table_name, next_id) VALUES (?1, ?2) \
         ON CONFLICT(table_name) DO UPDATE SET next_id = max(aave_v3_identity_sequences.next_id, ?2)",
        params![table, id],
    )?;
    Ok(())
}

/// Seed every sequence at its table's stored maximum: the v13 migration's
/// adoption of an existing database, and the fresh head's idempotent assertion.
///
/// # Errors
///
/// Returns [`DbError::Sqlite`] on a query failure.
pub fn seed_identity_sequences_on_conn(conn: &Connection) -> Result<(), DbError> {
    for table in SEQUENCED_TABLES {
        let stored_max: i64 = conn.query_row(
            &format!("SELECT COALESCE(MAX(id), 0) FROM {table}"),
            [],
            |row| row.get(0),
        )?;
        reserve_identity_id_on_conn(conn, table, stored_max)?;
    }
    Ok(())
}

// ── the identity-creation journal ─────────────────────────────────────────

/// The declared column's position in the relation's column order.
fn column_index(table: IdentityTable, column: &str) -> Result<usize, DbError> {
    table
        .columns()
        .iter()
        .position(|declared| *declared == column)
        .ok_or_else(|| {
            DbError::Decode(format!(
                "{} does not declare its own column {column}",
                table.name()
            ))
        })
}

/// One row's cells in the relation's column order, or `None` when the id has
/// no row.
fn identity_row_cells(
    conn: &Connection,
    table: IdentityTable,
    id: i64,
) -> Result<Option<Vec<IdentityCell>>, DbError> {
    let columns = table.columns().join(", ");
    let sql = format!("SELECT {columns} FROM {} WHERE id = ?1", table.name());
    Ok(conn
        .query_row(&sql, params![id], |row| {
            let mut cells = Vec::with_capacity(table.columns().len());
            for index in 0..table.columns().len() {
                cells.push(match row.get_ref(index)? {
                    rusqlite::types::ValueRef::Null => IdentityCell::Null,
                    rusqlite::types::ValueRef::Integer(value) => IdentityCell::Integer(value),
                    rusqlite::types::ValueRef::Real(_) => {
                        return Err(rusqlite::Error::InvalidColumnType(
                            index,
                            table.columns()[index].to_string(),
                            rusqlite::types::Type::Real,
                        ))
                    }
                    rusqlite::types::ValueRef::Text(value) => {
                        let text = std::str::from_utf8(value).map_err(|_| {
                            rusqlite::Error::InvalidColumnType(
                                index,
                                table.columns()[index].to_string(),
                                rusqlite::types::Type::Text,
                            )
                        })?;
                        IdentityCell::Text(text.to_owned())
                    }
                    rusqlite::types::ValueRef::Blob(_) => {
                        return Err(rusqlite::Error::InvalidColumnType(
                            index,
                            table.columns()[index].to_string(),
                            rusqlite::types::Type::Blob,
                        ))
                    }
                });
            }
            Ok(cells)
        })
        .optional()?)
}

/// The row exactly as the creating `INSERT` wrote it, read back inside the
/// creating transaction.
///
/// # Errors
///
/// Returns [`DbError::MissingRow`] when the insert left no row, and
/// [`DbError::Sqlite`] on a query failure.
fn read_identity_row(
    conn: &Connection,
    table: IdentityTable,
    id: i64,
) -> Result<Vec<IdentityCell>, DbError> {
    identity_row_cells(conn, table, id)?.ok_or_else(|| {
        DbError::MissingRow(format!(
            "{} id={id} (identity creation read-back)",
            table.name()
        ))
    })
}

/// The market a journaled row belongs to: the `market_id` column where the
/// relation states one, otherwise the owning user's or asset's market.
///
/// # Errors
///
/// Returns [`DbError::MissingRow`] when the owning row cannot be read, and
/// [`DbError::Sqlite`] on a query failure.
fn creation_market_id(conn: &Connection, creation: &IdentityCreation) -> Result<i64, DbError> {
    let direct = |column: &str| -> Result<i64, DbError> {
        creation
            .cell(column)
            .and_then(IdentityCell::as_integer)
            .ok_or_else(|| {
                DbError::Decode(format!(
                    "{} id={} states no {column}",
                    creation.table().name(),
                    creation.id()
                ))
            })
    };
    let owned_by = |owner_table: &str, column: &str| -> Result<i64, DbError> {
        let owner = creation
            .cell(column)
            .and_then(IdentityCell::as_integer)
            .ok_or_else(|| {
                DbError::Decode(format!(
                    "{} id={} states no {column}",
                    creation.table().name(),
                    creation.id()
                ))
            })?;
        conn.query_row(
            &format!("SELECT market_id FROM {owner_table} WHERE id = ?1"),
            params![owner],
            |row| row.get(0),
        )
        .optional()?
        .ok_or_else(|| {
            DbError::MissingRow(format!(
                "{owner_table} id={owner} (identity creation owner)"
            ))
        })
    };
    match creation.table() {
        IdentityTable::Users
        | IdentityTable::EmodeCategories
        | IdentityTable::Contracts
        | IdentityTable::Assets => direct("market_id"),
        IdentityTable::CollateralPositions
        | IdentityTable::DebtPositions
        | IdentityTable::UserCollateralConfigs => owned_by("aave_v3_users", "user_id"),
        IdentityTable::AssetConfigs => owned_by("aave_v3_assets", "asset_id"),
    }
}

/// Record one identity-row creation in the journal, in the transaction that
/// created the row.
///
/// # Errors
///
/// Returns [`DbError::Sqlite`] when the journal write fails.
pub fn journal_identity_creation_on_conn(
    conn: &Connection,
    market_id: i64,
    branch_parent: &str,
    creation: &IdentityCreation,
) -> Result<(), DbError> {
    let order: i64 = conn.query_row(
        "SELECT COALESCE(MAX(creation_order), -1) + 1 FROM aave_v3_identity_creations \
         WHERE market_id = ?1",
        params![market_id],
        |row| row.get(0),
    )?;
    conn.execute(
        "INSERT INTO aave_v3_identity_creations \
             (market_id, creation_order, table_name, row_id, row_encoding, branch_parent) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            market_id,
            order,
            creation.table().name(),
            creation.id(),
            creation.encode(),
            branch_parent,
        ],
    )?;
    Ok(())
}

/// Create one identity row at a sequence-allocated id and journal its creation
/// in the same transaction when the owning market is in continuous mode:
/// `insert` receives the allocated id and writes the row, and the journal
/// records the row exactly as inserted, bound to the continuous branch's
/// current parent hash.
///
/// A backfill, forward, or fixture write emits NO creation-journal statement or
/// row (ADR-111 D12): only the mode that retains replay evidence pays for it.
/// The sequence allocation is unconditional, so ids are never reused in any
/// mode.
///
/// # Errors
///
/// [`DbError::MissingRow`] when the insert left no row, and the allocation,
/// insert, read-back, and journal refusals each propagate unchanged.
pub fn create_identity_row_on_conn(
    conn: &Connection,
    table: IdentityTable,
    insert: impl FnOnce(i64) -> Result<(), DbError>,
) -> Result<i64, DbError> {
    let id = next_identity_id_on_conn(conn, table.name())?;
    insert(id)?;
    let row = read_identity_row(conn, table, id)?;
    let creation =
        IdentityCreation::new(table, row).map_err(|error| DbError::Decode(error.to_string()))?;
    let market_id = creation_market_id(conn, &creation)?;
    if let Some(branch_parent) = continuous_branch_parent(conn, market_id)? {
        journal_identity_creation_on_conn(conn, market_id, &branch_parent, &creation)?;
    }
    Ok(id)
}

/// The continuous branch's current parent hash when the owning market is in
/// continuous mode, and `None` when it is not: the market's `cursor_origin` and
/// its branch cursor are the one discriminator the journal exists under.
fn continuous_branch_parent(conn: &Connection, market_id: i64) -> Result<Option<String>, DbError> {
    Ok(conn
        .query_row(
            "SELECT c.block_hash FROM aave_v3_markets m \
             JOIN aave_v3_continuous_cursor c ON c.market_id = m.id \
             WHERE m.id = ?1 AND m.cursor_origin = 'continuous'",
            params![market_id],
            |row| row.get(0),
        )
        .optional()?)
}

/// The journaled creations one frame carries, in their creation order.
///
/// # Errors
///
/// Returns [`DbError::Decode`] for a journal row whose relation or encoding
/// the codec does not hold, and [`DbError::Sqlite`] on a query failure.
pub fn identity_creation_rows_on_conn(
    conn: &Connection,
    market_id: i64,
    frame_hash: &str,
) -> Result<Vec<IdentityCreation>, DbError> {
    read_creations(
        conn,
        "SELECT table_name, row_id, row_encoding FROM aave_v3_identity_creations \
         WHERE market_id = ?1 AND frame_hash = ?2 ORDER BY creation_order ASC",
        params![market_id, frame_hash],
    )
}

/// Attach the pending journal rows bound to one frame's parent to that frame:
/// the chunk commit's drain, so a frame carries every identity created over its
/// own parent — its preparation's interning, its apply's upserts, and the rows
/// a same-parent refused attempt left behind.
///
/// Only rows whose recorded `branch_parent` equals the committing frame's
/// parent attach. Pending rows bound to another parent are stale work of a
/// branch the commit replaced (a crash followed by a reorg), and are discarded
/// here rather than attaching to an unrelated frame.
///
/// Returns the rows attached.
///
/// # Errors
///
/// Returns [`DbError::Sqlite`] when the attach or the discard fails.
pub fn attach_identity_creations_on_conn(
    conn: &Connection,
    market_id: i64,
    frame_hash: &str,
    branch_parent: &str,
) -> Result<usize, DbError> {
    let attached = conn.execute(
        "UPDATE aave_v3_identity_creations SET frame_hash = ?2 \
         WHERE market_id = ?1 AND frame_hash IS NULL AND branch_parent = ?3",
        params![market_id, frame_hash, branch_parent],
    )?;
    conn.execute(
        "DELETE FROM aave_v3_identity_creations \
         WHERE market_id = ?1 AND frame_hash IS NULL AND branch_parent != ?2",
        params![market_id, branch_parent],
    )?;
    Ok(attached)
}

/// Drop the market's pending journal rows: the recovery's cleanup of whatever a
/// crashed attempt left bound to a branch the recovery is discarding.
///
/// Returns the rows discarded.
///
/// # Errors
///
/// Returns [`DbError::Sqlite`] when the delete fails.
pub fn discard_identity_creations_on_conn(
    conn: &Connection,
    market_id: i64,
) -> Result<usize, DbError> {
    Ok(conn.execute(
        "DELETE FROM aave_v3_identity_creations WHERE market_id = ?1 AND frame_hash IS NULL",
        params![market_id],
    )?)
}

/// Delete the journal rows of every frame at or below `height`, and the pending
/// rows still bound to a parent at or below it: the reaper's and the recovery's
/// abandonment delete, run while the frame rows still name their hashes.
///
/// Returns the rows deleted.
///
/// # Errors
///
/// Returns [`DbError::Sqlite`] when the delete fails.
pub fn delete_identity_creations_through_on_conn(
    conn: &Connection,
    market_id: i64,
    height: u64,
) -> Result<usize, DbError> {
    let height = crate::integer_column::integer_column(height).map_err(|_| {
        DbError::Decode(format!(
            "identity-creation prune height {height} is not a chain height"
        ))
    })?;
    Ok(conn.execute(
        "DELETE FROM aave_v3_identity_creations \
         WHERE market_id = ?1 AND ( \
             frame_hash IN (SELECT block_hash FROM aave_v3_continuous_frames \
                            WHERE market_id = ?1 AND block_number <= ?2) \
             OR (frame_hash IS NULL \
                 AND branch_parent IN (SELECT block_hash FROM aave_v3_continuous_frames \
                                       WHERE market_id = ?1 AND block_number <= ?2)))",
        params![market_id, height],
    )?)
}

fn read_creations(
    conn: &Connection,
    sql: &str,
    params: &[&dyn rusqlite::ToSql],
) -> Result<Vec<IdentityCreation>, DbError> {
    let mut statement = conn.prepare(sql)?;
    let rows = statement.query_map(params, |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, String>(2)?,
        ))
    })?;
    let mut creations = Vec::new();
    for row in rows {
        let (table_name, row_id, encoding) = row?;
        let table = IdentityTable::from_name(&table_name).ok_or_else(|| {
            DbError::Decode(format!(
                "identity creation names unknown relation {table_name}"
            ))
        })?;
        creations.push(
            IdentityCreation::decode(table, row_id, &encoding)
                .map_err(|error| DbError::Decode(error.to_string()))?,
        );
    }
    Ok(creations)
}

// ── the replay ────────────────────────────────────────────────────────────

/// What one journaled creation did when it was replayed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CreationReplay {
    /// The row did not exist and was created at its exact id.
    Created,
    /// The row already existed as the same logical identity (it predates the
    /// recovery base, or an earlier frame created it), so nothing was written.
    AlreadyPresent,
}

/// Recreate one journaled row before the deltas that name it apply.
///
/// The row is inserted at its exact id when the state holds no row under it.
/// A row already under that id is the same logical identity (ids are never
/// reused), so the replay writes nothing; for a relation with a stable natural
/// key the two are proved to name one row. A natural key occupied by ANOTHER
/// id is the ambiguity the evidence exists to prevent, and is a typed refusal
/// rather than a write of the wrong row.
///
/// # Errors
///
/// [`DbError::IdentityAmbiguity`] when the evidence and the replayed state
/// name two identities, and [`DbError::Sqlite`] on a query failure.
pub fn replay_identity_creation_on_conn(
    conn: &Connection,
    creation: &IdentityCreation,
) -> Result<CreationReplay, DbError> {
    let table = creation.table();
    let id = creation.id();
    let disagreement = |detail: String| DbError::IdentityAmbiguity {
        table: table.name().to_string(),
        id,
        detail,
    };
    let columns = table.columns().join(", ");
    if let Some(existing) = identity_row_cells(conn, table, id)? {
        if let Some(key) = table.natural_key() {
            for column in key {
                let index = column_index(table, column)?;
                let stated = creation.cells()[index].clone();
                if existing[index] != stated {
                    return Err(disagreement(format!(
                        "id {id} is {} = {:?} in the state and {:?} in the evidence",
                        column, existing[index], stated
                    )));
                }
            }
        }
        return Ok(CreationReplay::AlreadyPresent);
    }
    let key = table.creation_key();
    let key_predicates = key
        .iter()
        .enumerate()
        .map(|(index, column)| format!("{column} = ?{}", index + 1))
        .collect::<Vec<_>>()
        .join(" AND ");
    let mut probe = conn.prepare(&format!(
        "SELECT id FROM {} WHERE {key_predicates}",
        table.name()
    ))?;
    let key_values: Vec<rusqlite::types::Value> = key
        .iter()
        .map(|column| column_index(table, column).map(|index| creation.cells()[index].to_sql()))
        .collect::<Result<Vec<_>, _>>()?;
    if let Some(occupied) = probe
        .query_row(rusqlite::params_from_iter(key_values.iter()), |row| {
            row.get::<_, i64>(0)
        })
        .optional()?
    {
        return Err(disagreement(format!(
            "the creation key is occupied by id {occupied}"
        )));
    }
    let placeholders = (1..=table.columns().len())
        .map(|index| format!("?{index}"))
        .collect::<Vec<_>>()
        .join(", ");
    conn.execute(
        &format!(
            "INSERT INTO {} ({columns}) VALUES ({placeholders})",
            table.name()
        ),
        rusqlite::params_from_iter(creation.cells().iter().map(IdentityCell::to_sql)),
    )?;
    reserve_identity_id_on_conn(conn, table.name(), id)?;
    Ok(CreationReplay::Created)
}

// ── the schema cut-over (MigrationStep 13) ─────────────────────────────────

/// The identity-evidence schema step: the durable sequence and the
/// identity-creation journal, the sequence floor every stored id already
/// occupies, and the typed outcome for retained evidence that predates the
/// identity fix.
///
/// The step shares its DDL with the schema head (the same file), so a fresh file
/// and an upgraded one cannot state different tables. Retained frames and deltas
/// written before this step name bare surrogate ids that a deletion and
/// recreation could have made ambiguous: they can never be replayed under the
/// fixed vocabulary, so every market holding some is marked
/// `continuous_reset_required` — the typed reset outcome `database status`
/// reports and the runbook resolves with an explicit Aave reset. The evidence
/// rows themselves are kept: their own encoding version refuses them at replay.
///
/// # Errors
///
/// Returns [`rusqlite::Error`] when the DDL, the sequence floor, or the
/// outcome write fails; the migration's transaction is what rolls it back.
pub fn apply_identity_evidence_step(conn: &Connection) -> Result<(), rusqlite::Error> {
    conn.execute_batch(include_str!("continuous_evidence.sql"))?;
    seed_identity_sequences_on_conn(conn).map_err(rusqlite::Error::from)?;
    conn.execute(
        "UPDATE aave_v3_markets SET continuous_eligibility = 'continuous_reset_required' \
         WHERE id IN (SELECT market_id FROM aave_v3_continuous_frames \
                      UNION SELECT market_id FROM aave_v3_continuous_deltas)",
        [],
    )?;
    Ok(())
}

#[cfg(test)]
#[expect(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn schema_db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(crate::schema::SCHEMA_HEAD).unwrap();
        conn.execute_batch("PRAGMA foreign_keys=OFF;").unwrap();
        conn.execute_batch(
            "INSERT INTO aave_v3_markets (id, chain_id, name, active) VALUES (1, 1, 'm', 1);",
        )
        .unwrap();
        conn
    }

    fn intern_user(conn: &Connection, market_id: i64, address: &str) -> i64 {
        create_identity_row_on_conn(conn, IdentityTable::Users, |id| {
            conn.execute(
                "INSERT INTO aave_v3_users \
                     (id, market_id, address, e_mode, gho_discount, stk_aave_balance, \
                      isolation_mode_collateral_asset_id, isolation_mode_debt) \
                 VALUES (?1, ?2, ?3, 0, 0, NULL, NULL, '0')",
                params![id, market_id, address],
            )?;
            Ok(())
        })
        .unwrap()
    }

    fn intern_position(conn: &Connection, user_id: i64, asset_id: i64) -> i64 {
        create_identity_row_on_conn(conn, IdentityTable::CollateralPositions, |id| {
            conn.execute(
                "INSERT INTO aave_v3_collateral_positions (id, user_id, asset_id, balance, last_index) \
                 VALUES (?1, ?2, ?3, '0', NULL)",
                params![id, user_id, asset_id],
            )?;
            Ok(())
        })
        .unwrap()
    }

    #[test]
    fn an_allocated_id_is_never_handed_out_again_after_a_deletion() {
        let conn = schema_db();
        let first = next_identity_id_on_conn(&conn, "aave_v3_users").unwrap();
        let second = next_identity_id_on_conn(&conn, "aave_v3_users").unwrap();
        assert_eq!((first, second), (1, 2));
        conn.execute(
            "DELETE FROM aave_v3_identity_sequences WHERE table_name = 'aave_v3_users'",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO aave_v3_identity_sequences (table_name, next_id) VALUES ('aave_v3_users', 2)",
            [],
        )
        .unwrap();
        let after = next_identity_id_on_conn(&conn, "aave_v3_users").unwrap();
        assert_eq!(
            after, 3,
            "the sequence advances past every id ever allocated"
        );
    }

    #[test]
    fn a_deletion_never_returns_the_dead_id_to_a_new_logical_row() {
        let conn = schema_db();
        let user = intern_user(&conn, 1, "0xAAAA");
        let first = intern_position(&conn, user, 1);
        conn.execute(
            "DELETE FROM aave_v3_collateral_positions WHERE id = ?1",
            params![first],
        )
        .unwrap();
        let second = intern_position(&conn, user, 1);
        assert_ne!(
            first, second,
            "a recreated position is a new logical identity, not the dead id"
        );
    }

    fn branch_parent() -> String {
        alloy::hex::encode_prefixed([0x77; 32])
    }

    fn continuous_db() -> Connection {
        let conn = schema_db();
        conn.execute(
            "UPDATE aave_v3_markets SET cursor_origin = 'continuous' WHERE id = 1",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO aave_v3_continuous_cursor (market_id, block_number, block_hash) \
             VALUES (1, 100, ?1)",
            params![branch_parent()],
        )
        .unwrap();
        conn
    }

    #[test]
    fn a_backfill_write_emits_no_creation_journal_row() {
        let conn = schema_db();
        intern_user(&conn, 1, "0xAAAA");
        intern_position(&conn, 1, 1);
        let rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM aave_v3_identity_creations", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(
            rows, 0,
            "a backfill, forward, or fixture write journals no creation"
        );
    }

    #[test]
    fn a_creation_journals_the_row_exactly_as_inserted() {
        let conn = continuous_db();
        let user = intern_user(&conn, 1, "0xAAAA");
        intern_position(&conn, user, 1);
        let journal: Vec<IdentityCreation> = read_creations(
            &conn,
            "SELECT table_name, row_id, row_encoding FROM aave_v3_identity_creations \
             WHERE market_id = ?1 ORDER BY creation_order ASC",
            params![1_i64],
        )
        .unwrap();
        assert_eq!(
            journal.len(),
            2,
            "the user and the position are both journaled"
        );
        assert_eq!(journal[0].table(), IdentityTable::Users);
        assert_eq!(journal[0].id(), user);
        assert_eq!(
            journal[0].cell("address"),
            Some(&IdentityCell::Text("0xAAAA".to_string()))
        );
        assert_eq!(journal[1].table(), IdentityTable::CollateralPositions);
        assert_eq!(
            journal[1].cell("balance"),
            Some(&IdentityCell::Text("0".to_string())),
            "the journal carries the at-creation row, not the row's later state"
        );
    }

    #[test]
    fn a_creation_round_trips_through_its_encoding() {
        let conn = continuous_db();
        let user = intern_user(&conn, 1, "0xAAAA");
        let journaled = read_creations(
            &conn,
            "SELECT table_name, row_id, row_encoding FROM aave_v3_identity_creations \
             WHERE market_id = ?1 ORDER BY creation_order ASC",
            params![1_i64],
        )
        .unwrap()
        .remove(0);
        let reencoded = journaled.encode();
        let decoded = IdentityCreation::decode(IdentityTable::Users, user, &reencoded).unwrap();
        assert_eq!(
            decoded, journaled,
            "the codec round trips one creation exactly"
        );
    }

    #[test]
    fn an_attach_moves_the_pending_rows_onto_one_frame() {
        let conn = continuous_db();
        intern_user(&conn, 1, "0xAAAA");
        let user = intern_user(&conn, 1, "0xBBBB");
        let frame = alloy::hex::encode_prefixed([0xaa; 32]);
        let attached =
            attach_identity_creations_on_conn(&conn, 1, &frame, &branch_parent()).unwrap();
        assert_eq!(attached, 2);
        let rows = identity_creation_rows_on_conn(&conn, 1, &frame).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1].id(), user);
        let after = discard_identity_creations_on_conn(&conn, 1).unwrap();
        assert_eq!(
            after, 0,
            "attached rows are evidence, not the cleanup's work"
        );
    }

    #[test]
    fn a_same_parent_retry_keeps_the_pending_rows_it_needs() {
        let conn = continuous_db();
        intern_user(&conn, 1, "0xAAAA");
        let frame = alloy::hex::encode_prefixed([0xaa; 32]);
        let attached =
            attach_identity_creations_on_conn(&conn, 1, &frame, &branch_parent()).unwrap();
        assert_eq!(
            attached, 1,
            "a crash and a retry over the same parent keeps its creation"
        );
    }

    #[test]
    fn a_replacement_parent_commit_discards_the_stale_pending_rows() {
        let conn = continuous_db();
        intern_user(&conn, 1, "0xAAAA");
        intern_user(&conn, 1, "0xBBBB");
        let replacement = alloy::hex::encode_prefixed([0xbb; 32]);
        let other_parent = alloy::hex::encode_prefixed([0xcc; 32]);
        let attached =
            attach_identity_creations_on_conn(&conn, 1, &replacement, &other_parent).unwrap();
        assert_eq!(
            attached, 0,
            "no stale row attaches to the replacement frame"
        );
        let stale: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM aave_v3_identity_creations WHERE frame_hash IS NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(stale, 0, "the replacement commit discarded them");
    }

    #[test]
    fn a_recovery_cleanup_drops_the_pending_rows_only() {
        let conn = continuous_db();
        intern_user(&conn, 1, "0xAAAA");
        let discarded = discard_identity_creations_on_conn(&conn, 1).unwrap();
        assert_eq!(discarded, 1);
        let left: i64 = conn
            .query_row("SELECT COUNT(*) FROM aave_v3_identity_creations", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(left, 0);
    }

    #[test]
    fn a_replayed_creation_recreates_the_row_at_its_exact_id() {
        let conn = continuous_db();
        let user = intern_user(&conn, 1, "0xAAAA");
        let position = intern_position(&conn, user, 1);
        let creation = read_creations(
            &conn,
            "SELECT table_name, row_id, row_encoding FROM aave_v3_identity_creations \
             WHERE market_id = ?1 ORDER BY creation_order ASC",
            params![1_i64],
        )
        .unwrap()
        .remove(1);
        conn.execute("DELETE FROM aave_v3_collateral_positions", [])
            .unwrap();

        assert_eq!(
            replay_identity_creation_on_conn(&conn, &creation).unwrap(),
            CreationReplay::Created
        );
        let restored: (i64, String) = conn
            .query_row(
                "SELECT id, balance FROM aave_v3_collateral_positions WHERE id = ?1",
                params![position],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(restored, (position, "0".to_string()));
    }

    #[test]
    fn a_replayed_creation_of_an_already_present_row_writes_nothing() {
        let conn = continuous_db();
        intern_user(&conn, 1, "0xAAAA");
        let creation = read_creations(
            &conn,
            "SELECT table_name, row_id, row_encoding FROM aave_v3_identity_creations \
             WHERE market_id = ?1 ORDER BY creation_order ASC",
            params![1_i64],
        )
        .unwrap()
        .remove(0);
        assert_eq!(
            replay_identity_creation_on_conn(&conn, &creation).unwrap(),
            CreationReplay::AlreadyPresent
        );
    }

    #[test]
    fn a_replayed_creation_refuses_a_natural_key_held_by_another_id() {
        let conn = continuous_db();
        let user = intern_user(&conn, 1, "0xAAAA");
        let position = intern_position(&conn, user, 1);
        let creation = read_creations(
            &conn,
            "SELECT table_name, row_id, row_encoding FROM aave_v3_identity_creations \
             WHERE market_id = ?1 ORDER BY creation_order ASC",
            params![1_i64],
        )
        .unwrap()
        .remove(1);
        conn.execute(
            "UPDATE aave_v3_collateral_positions SET id = ?1 WHERE id = ?2",
            params![position + 100, position],
        )
        .unwrap();

        let error = replay_identity_creation_on_conn(&conn, &creation).unwrap_err();
        assert!(
            matches!(error, DbError::IdentityAmbiguity { .. }),
            "{error}"
        );
    }

    #[test]
    fn a_reserve_keeps_the_sequence_above_an_explicit_restore_id() {
        let conn = schema_db();
        reserve_identity_id_on_conn(&conn, "aave_v3_users", 40_000).unwrap();
        let next = next_identity_id_on_conn(&conn, "aave_v3_users").unwrap();
        assert_eq!(next, 40_001);
    }

    #[test]
    fn the_seed_brings_an_existing_database_onto_the_sequence() {
        let conn = schema_db();
        conn.execute(
            "INSERT INTO aave_v3_users (id, market_id, address, e_mode, gho_discount, \
             stk_aave_balance, isolation_mode_collateral_asset_id, isolation_mode_debt) \
             VALUES (28_080, 1, '0xAAAA', 0, 0, NULL, NULL, '0')",
            [],
        )
        .unwrap();
        seed_identity_sequences_on_conn(&conn).unwrap();
        let next = next_identity_id_on_conn(&conn, "aave_v3_users").unwrap();
        assert_eq!(next, 28_081, "a migrated database never reuses a stored id");
    }

    #[test]
    fn a_blob_cell_is_refused_not_mangled_into_lossy_text() {
        let conn = schema_db();
        conn.execute(
            "INSERT INTO aave_v3_users (id, market_id, address, e_mode, gho_discount, \
             stk_aave_balance, isolation_mode_collateral_asset_id, isolation_mode_debt) \
             VALUES (1, 1, ?1, 0, 0, NULL, NULL, '0')",
            params![vec![0xff_u8, 0xfe_u8]],
        )
        .unwrap();
        let err = identity_row_cells(&conn, IdentityTable::Users, 1).unwrap_err();
        assert!(
            matches!(
                err,
                DbError::Sqlite(rusqlite::Error::InvalidColumnType(
                    _,
                    _,
                    rusqlite::types::Type::Blob
                ))
            ),
            "a BLOB cell must refuse rather than become lossy TEXT: got {err:?}"
        );
    }
}
