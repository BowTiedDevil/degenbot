//! The seed steps two Aave seed capabilities run: the rows a seed states once
//! its own schema has named them.
//!
//! Two capabilities seed an Aave harness market — the synthetic seed
//! (`AaveSeedWriter`, whose market row this crate creates directly) and the
//! cassette seed (`degenbot_aave::fixture_seed::AaveCassetteSeedWriter`, whose
//! market is activated through production's own substrate) — and the rows BELOW
//! the activation are the same rows either way: the `Forward` claim's exact
//! triple, the warm-boot contract rows, and one reserve's three token rows with
//! its GHO link and `aave_v3_assets` row. They exist here once, over the
//! borrowed connection both callers hold, so the two schemas cannot drift apart.
//!
//! What is deliberately NOT here is what the schemas genuinely differ on: which
//! row activates the market, and which token a seed's GHO link names — see
//! [`seed_reserve`], whose caller states it.

use alloy::primitives::Address;
use rusqlite::{params, Connection, OptionalExtension};

use super::{AaveContractSeed, AaveForwardClaim, AaveReserveSeed};
use crate::connection::DegenbotDb;
use crate::error::DbError;

/// State a market's `Forward` resume claim — the numeric range end, its terminal
/// hash, and the origin — in one statement, the triple shape the continuation
/// writers' own cursor write names.
const FORWARD_CURSOR_CLAIM: &str =
    "UPDATE aave_v3_markets SET last_update_block = ?1, last_update_block_hash = ?2, \
     cursor_origin = 'forward' WHERE id = ?3";

/// The triple a claim wrote, read back so the seed proves what it stated.
const FORWARD_CURSOR_READ: &str =
    "SELECT last_update_block, last_update_block_hash, cursor_origin \
     FROM aave_v3_markets WHERE id = ?1";

/// A seed the capability cannot state: refused before any row is written.
#[must_use]
pub fn unstatable_seed(message: String) -> DbError {
    DbError::Io(std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        message,
    ))
}

/// The warm-boot contract rows, each stored EIP-55 checksummed.
///
/// # Errors
///
/// [`DbError::Sqlite`] when a row cannot be written.
pub fn seed_contracts(
    conn: &Connection,
    market_id: i64,
    contracts: &[AaveContractSeed<'_>],
) -> Result<(), DbError> {
    for contract in contracts {
        DegenbotDb::apply_contract_inserted_if_absent_on_conn(
            conn,
            market_id,
            contract.name,
            &contract.address.to_checksum(None),
            contract.revision.map(i64::from),
        )?;
    }
    Ok(())
}

/// State the `Forward` claim and prove the stored triple is exactly the one the
/// seed named: the height, the terminal hash at that height, and the `forward`
/// origin.
///
/// # Errors
///
/// [`DbError::MissingRow`] when the claim matched no market row,
/// [`DbError::Sqlite`] when the statement cannot run, and [`DbError::Decode`]
/// when the stored triple is not the one claimed.
pub fn claim_forward_cursor(
    conn: &Connection,
    market_id: i64,
    claim: AaveForwardClaim,
) -> Result<(), DbError> {
    let hash = claim.hash_hex();
    let changed = conn.execute(
        FORWARD_CURSOR_CLAIM,
        params![claim.height(), hash, market_id],
    )?;
    if changed != 1 {
        return Err(DbError::MissingRow(format!(
            "market {market_id} took no Forward claim ({changed} rows)"
        )));
    }
    let stored: Option<(Option<i64>, Option<String>, String)> = conn
        .query_row(FORWARD_CURSOR_READ, params![market_id], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .optional()?;
    match stored {
        Some((Some(height), Some(stored_hash), origin))
            if height == claim.height() && stored_hash == hash && origin == "forward" =>
        {
            Ok(())
        }
        other => Err(DbError::Decode(format!(
            "market {market_id} stores {other:?} instead of the claimed Forward triple \
             ({}, {hash}, forward)",
            claim.height()
        ))),
    }
}

/// One reserve: its three token rows, the optional GHO-vToken link, and the
/// `aave_v3_assets` row tying them to the market.
///
/// `gho_token` is the token the reserve's GHO link names when it states one, and
/// the caller states it because the schemas own that fact differently: the
/// cassette seed names its market's discount asset (and refuses a reserve whose
/// link contradicts it, so the link can never name an asset the market does
/// not), while the synthetic seed's schema states no market-level GHO token, so
/// a GHO reserve's own underlying is the token its link names. The step states
/// what its caller states and invents no rule of its own.
///
/// # Errors
///
/// [`DbError::Sqlite`] when a row cannot be written.
pub fn seed_reserve(
    conn: &Connection,
    chain_id: i64,
    market_id: i64,
    gho_token: Address,
    reserve: &AaveReserveSeed<'_>,
) -> Result<(), DbError> {
    let underlying = reserve.underlying.to_checksum(None);
    let metadata = reserve.underlying_metadata;
    let underlying_id = DegenbotDb::get_or_create_erc20_token_on_conn(
        conn,
        chain_id,
        &underlying,
        metadata.map(|meta| meta.name),
        metadata.map(|meta| meta.symbol),
        metadata.map(|meta| meta.decimals),
    )?;
    let a_token_id = DegenbotDb::get_or_create_erc20_token_on_conn(
        conn,
        chain_id,
        &reserve.a_token.to_checksum(None),
        None,
        None,
        None,
    )?;
    let v_token_id = DegenbotDb::get_or_create_erc20_token_on_conn(
        conn,
        chain_id,
        &reserve.v_token.to_checksum(None),
        None,
        None,
        None,
    )?;
    let gho_link = if reserve.gho_link {
        Some(DegenbotDb::get_or_create_gho_token_on_conn(
            conn,
            chain_id,
            &gho_token.to_checksum(None),
        )?)
    } else {
        None
    };
    DegenbotDb::apply_reserve_initialized_on_conn(
        conn,
        market_id,
        underlying_id,
        a_token_id,
        i64::from(reserve.a_token_revision),
        v_token_id,
        i64::from(reserve.v_token_revision),
        None,
        gho_link,
    )?;
    Ok(())
}
