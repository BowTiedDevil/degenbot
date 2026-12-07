//! The coherent token catalog one chain's read transaction sees.

use hashbrown::HashMap;

use alloy::primitives::Address;
use rusqlite::Connection;

use crate::pathfinding::fetch_native_sentinel_token_ids_on_conn;
use crate::read::fetch_tokens_for_chain_on_conn;
use crate::read_session::{Observe, ReadError, ReadSession};
use crate::rows::Erc20TokenRow;

/// Every `erc20_tokens` row on one chain, with the two indirections a caller
/// resolves against it: id → row, and address → id.
///
/// The catalog is one value because the three facts are one snapshot: a token
/// row, the id a pool's FK column names, and the address the chain uses for the
/// same asset. The protocol sentinel rows (the V4 `address(0)` currency and the
/// Curve all-Es coin) are carried as their own ids in protocol order — the
/// database never coalesces them (ADR-097 D4), so neither does the catalog.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TokenCatalog {
    chain_id: i64,
    tokens: Vec<Erc20TokenRow>,
    ids: HashMap<Address, u64>,
    native_sentinels: Vec<u64>,
}

impl TokenCatalog {
    pub(super) fn new(
        chain_id: i64,
        tokens: Vec<Erc20TokenRow>,
        native_sentinels: Vec<u64>,
    ) -> Self {
        let ids = tokens
            .iter()
            .filter_map(|token| u64::try_from(token.id).ok().map(|id| (token.address, id)))
            .collect();
        Self {
            chain_id,
            tokens,
            ids,
            native_sentinels,
        }
    }

    /// The chain this catalog was read for.
    #[must_use]
    pub const fn chain_id(&self) -> i64 {
        self.chain_id
    }

    /// Every token row, ordered by `erc20_tokens.id`.
    #[must_use]
    pub fn tokens(&self) -> &[Erc20TokenRow] {
        &self.tokens
    }

    /// How many token rows the chain stores.
    #[must_use]
    pub fn len(&self) -> usize {
        self.tokens.len()
    }

    /// Whether the chain stores no token rows.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.tokens.is_empty()
    }

    /// The row a token id names, when the catalog carries it.
    #[must_use]
    pub fn token(&self, token_id: u64) -> Option<&Erc20TokenRow> {
        let id = crate::integer_column::integer_column(token_id).ok()?;
        self.tokens
            .binary_search_by_key(&id, |token| token.id)
            .ok()
            .map(|index| &self.tokens[index])
    }

    /// The token id an address names, when the chain stores it.
    #[must_use]
    pub fn token_id(&self, address: &Address) -> Option<u64> {
        self.ids.get(address).copied()
    }

    /// The chain's protocol-sentinel token rows in protocol order (V4, Curve),
    /// one id per row that exists.
    #[must_use]
    pub fn native_sentinel_ids(&self) -> &[u64] {
        &self.native_sentinels
    }
}

impl ReadSession<'_, Observe> {
    /// The coherent token catalog of `chain_id`: every token row, the address
    /// index over them, and the chain's protocol-sentinel ids, all from one
    /// transaction.
    ///
    /// # Errors
    ///
    /// [`ReadError::Db`] when a query fails or a stored column does not decode.
    pub fn token_catalog(&self, chain_id: i64) -> Result<TokenCatalog, ReadError> {
        token_catalog_on(&self.transaction, chain_id)
    }
}

/// The one `TokenCatalog` body shared by both read classes.
///
/// # Errors
///
/// [`ReadError::Db`] when a query fails or a stored column does not decode.
pub(crate) fn token_catalog_on(
    connection: &Connection,
    chain_id: i64,
) -> Result<TokenCatalog, ReadError> {
    let tokens = fetch_tokens_for_chain_on_conn(connection, chain_id)?;
    let native_sentinels = fetch_native_sentinel_token_ids_on_conn(connection, chain_id)?;
    Ok(TokenCatalog::new(chain_id, tokens, native_sentinels))
}
