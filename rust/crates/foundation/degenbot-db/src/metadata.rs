//! The metadata-only write capability: one write-capable connection, the
//! database's shared maintenance participation, and exactly one token-metadata
//! update.
//!
//! A bot boot reads its state from one frozen
//! [`HeldRead`][crate::held_read::HeldRead] cut and backfills exactly one thing
//! from chain: an `erc20_tokens` row fetched with `NULL` metadata gets the
//! `name` / `symbol` / `decimals` the token reports. That backfill is a
//! metadata write, not a projection write — it moves no cursor, starts no run,
//! records no lifecycle or health, and takes no projection fence — so it gets a
//! capability that can do that and nothing else.
//!
//! [`MetadataWriter`] is that capability. It holds one write-capable connection
//! and one [`ParticipantGuard`] (the ADR-112 D9 shared hold every participant
//! takes) for its whole lifetime: exclusive maintenance is refused while it
//! lives, it is refused while maintenance is exclusive, and held reads and other
//! shared participants coexist with it. A later writer commit never invalidates
//! a held read's frozen cut, so the two never have to take turns.
//!
//! The connection never escapes, and no general write door exists on the type:
//!
//! ```compile_fail
//! use degenbot_db::metadata::MetadataWriter;
//!
//! fn raw(writer: &MetadataWriter) {
//!     let _connection = writer.connection();
//! }
//! ```
//!
//! ```compile_fail
//! use degenbot_db::metadata::MetadataWriter;
//!
//! fn general(writer: &MetadataWriter) {
//!     writer.get_or_create_erc20_token(1, "0x0", None, None, None);
//! }
//! ```
//!
//! # Why this is not behind the `writer` feature
//!
//! The ADR-070 fence keeps the general write substrate (the `write` module, the
//! write-capable `DegenbotDb` constructors, and every `get_or_create_*` /
//! `process_*` arm) out of a bot's build. This capability is not that substrate:
//! its one door is the metadata update the construction choreography needs, over
//! its own connection, under shared participation. A bot crate can name this
//! type and still cannot name a write-capable `DegenbotDb`, a `Transaction`, or
//! a general write arm.

use std::path::{Path, PathBuf};

use parking_lot::Mutex;
use rusqlite::{params, Connection};

use crate::connection::DegenbotDb;
use crate::error::DbError;
use crate::maintenance::ParticipantGuard;
use crate::ops::canonical_database_path;

/// The `SQLite` path an in-memory database opens under.
const IN_MEMORY: &str = ":memory:";

/// The one metadata write: set `name` / `symbol` / `decimals` on the
/// `(chain, address)` row, each `None` writing `NULL`.
///
/// A miss is refused: the caller only reaches the write-back when it fetched
/// that row, so an UPDATE matching zero rows means the row vanished (or the
/// wrong identity was named) and the metadata was not persisted.
///
/// # Errors
///
/// [`DbError::Sqlite`] on a query failure (including a read-only connection),
/// and [`DbError::MissingRow`] when the UPDATE matches no row.
pub(crate) fn update_erc20_token_metadata_on_conn(
    conn: &Connection,
    chain: i64,
    address: &str,
    name: Option<&str>,
    symbol: Option<&str>,
    decimals: Option<i64>,
) -> Result<(), DbError> {
    let updated = conn.execute(
        "UPDATE erc20_tokens SET name = ?3, symbol = ?4, decimals = ?5 \
         WHERE chain = ?1 AND address = ?2",
        params![chain, address, name, symbol, decimals],
    )?;
    if updated == 0 {
        return Err(DbError::MissingRow(format!(
            "erc20_tokens chain {chain} address {address} (metadata update)"
        )));
    }
    Ok(())
}

/// The token-metadata write capability: one write-capable connection plus the
/// database's shared maintenance participation for its whole lifetime.
///
/// See this module's documentation for what it deliberately has no access to;
/// the type is the boundary, not a convention.
pub struct MetadataWriter {
    connection: Mutex<Connection>,
    database: PathBuf,
    _participation: Option<ParticipantGuard>,
}

impl MetadataWriter {
    /// Open the metadata capability over `path`.
    ///
    /// The shared participation hold is taken BEFORE the connection is opened,
    /// so a database maintenance is reshaping is never opened for a write, and
    /// the hold lives exactly as long as the capability does. An in-memory
    /// database has no file to fence, so it takes no participation — the same
    /// shape [`HeldRead::open_in_memory`][crate::HeldRead::open_in_memory] uses.
    ///
    /// # Errors
    ///
    /// [`DbError::MaintenanceHeld`] when exclusive maintenance holds the
    /// database's fence, [`DbError::Io`] when the fence or the file cannot be
    /// opened, [`DbError::Sqlite`] on a PRAGMA/DDL failure, and
    /// [`DbError::UnrecognizedSchema`] / [`DbError::MigrationRequired`] /
    /// [`DbError::SchemaAhead`] for a file this binary will not write.
    pub fn open(path: &Path) -> Result<Self, DbError> {
        let in_memory = path == Path::new(IN_MEMORY);
        let participation = if in_memory {
            None
        } else {
            Some(ParticipantGuard::acquire(path)?)
        };
        let database = if in_memory {
            Path::new(IN_MEMORY).to_path_buf()
        } else {
            canonical_database_path(path)?
        };
        let (connection, _state) = DegenbotDb::open_metadata_connection(path)?;
        Ok(Self {
            connection: Mutex::new(connection),
            database,
            _participation: participation,
        })
    }

    /// The canonical database this capability writes: a write through it reaches
    /// that file and no other.
    #[must_use]
    pub fn database(&self) -> &Path {
        &self.database
    }

    /// Write an ERC-20 token row's metadata (`name` / `symbol` / `decimals`) by
    /// `(chain, address)`. Each `None` field writes `NULL`.
    ///
    /// # Errors
    ///
    /// See [`update_erc20_token_metadata_on_conn`].
    pub fn update_erc20_token_metadata(
        &self,
        chain: i64,
        address: &str,
        name: Option<&str>,
        symbol: Option<&str>,
        decimals: Option<i64>,
    ) -> Result<(), DbError> {
        update_erc20_token_metadata_on_conn(
            &self.connection.lock(),
            chain,
            address,
            name,
            symbol,
            decimals,
        )
    }
}

#[cfg(test)]
#[expect(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn metadata_update_that_matches_no_row_is_refused() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE erc20_tokens (chain INTEGER, address TEXT, name TEXT, \
             symbol TEXT, decimals INTEGER);",
        )
        .unwrap();
        let err = update_erc20_token_metadata_on_conn(
            &conn,
            1,
            "0xmissing",
            Some("Name"),
            Some("SYM"),
            Some(18),
        )
        .unwrap_err();
        assert!(
            matches!(err, DbError::MissingRow(_)),
            "a zero-row metadata UPDATE must not report success: got {err:?}"
        );
    }
}
