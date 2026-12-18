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
    /// The row id of each entry in `tokens`, parallel by construction.
    row_ids: Vec<u64>,
    ids: HashMap<Address, u64>,
    native_sentinels: Vec<u64>,
}

impl TokenCatalog {
    pub(super) fn new(
        chain_id: i64,
        tokens: Vec<Erc20TokenRow>,
        native_sentinels: Vec<u64>,
    ) -> Result<Self, crate::DbError> {
        let mut ids = HashMap::with_capacity(tokens.len());
        let mut row_ids = Vec::with_capacity(tokens.len());
        for token in &tokens {
            let id = u64::try_from(token.id).map_err(|_| {
                crate::DbError::Decode(format!(
                    "erc20_tokens id {} on chain {chain_id} is outside the u64 token-id range",
                    token.id
                ))
            })?;
            if ids.insert(token.address, id).is_some() {
                return Err(crate::DbError::Decode(format!(
                    "erc20_tokens chain {chain_id} repeats address {}",
                    token.address
                )));
            }
            row_ids.push(id);
        }
        Ok(Self {
            chain_id,
            tokens,
            row_ids,
            ids,
            native_sentinels,
        })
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

    /// Every token row paired with its id from one iteration, so a boundary
    /// projection never derives an id through a second lookup that could
    /// silently miss.
    pub fn tokens_with_ids(&self) -> impl Iterator<Item = (&Erc20TokenRow, u64)> + '_ {
        self.tokens.iter().zip(self.row_ids.iter().copied())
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

#[cfg(test)]
#[expect(clippy::expect_used, reason = "tests assert on known-valid fixtures")]
#[expect(clippy::items_after_test_module)]
mod tests {
    use alloy::primitives::Address;

    use super::TokenCatalog;
    use crate::rows::Erc20TokenRow;

    fn row(id: i64, address_byte: u8) -> Erc20TokenRow {
        Erc20TokenRow {
            id,
            chain: 1,
            address: Address::repeat_byte(address_byte),
            name: None,
            symbol: None,
            decimals: None,
        }
    }

    /// The catalog's row list and address index are one snapshot: every row
    /// carries its own id, so an unrepresentable id refuses at construction
    /// instead of silently shrinking the boundary token map.
    #[test]
    fn token_catalog_refuses_a_row_whose_id_cannot_be_projected() {
        let error = TokenCatalog::new(1, vec![row(-1, 0x11)], Vec::new())
            .expect_err("a negative token id is outside the u64 id domain");
        let message = error.to_string();
        assert!(
            message.contains("erc20_tokens id -1") && message.contains("chain 1"),
            "the refusal names the row id and chain: {message}"
        );
    }

    #[test]
    fn token_catalog_refuses_a_duplicate_chain_address() {
        let error = TokenCatalog::new(1, vec![row(1, 0x11), row(2, 0x11)], Vec::new())
            .expect_err("one chain address names one token id");
        assert!(error.to_string().contains("repeats address"), "{error}");
    }

    #[test]
    fn tokens_with_ids_pairs_every_row_with_its_address_lookup() {
        let catalog = TokenCatalog::new(1, vec![row(3, 0x11), row(4, 0x22)], Vec::new())
            .expect("valid tokens");
        let pairs: Vec<(Address, u64)> = catalog
            .tokens_with_ids()
            .map(|(token, id)| (token.address, id))
            .collect();
        assert_eq!(pairs.len(), catalog.len());
        for (address, id) in pairs {
            assert_eq!(catalog.token_id(&address), Some(id));
        }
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
    Ok(TokenCatalog::new(chain_id, tokens, native_sentinels)?)
}
