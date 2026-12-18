//! On-chain-truth position verification.
//!
//! Four verification checks:
//! 1. Collateral scaled-token balance + `last_index` (`scaledBalanceOf` +
//!    `getPreviousIndex` on each aToken).
//! 2. Debt scaled-token balance + `last_index` (same calls on each vToken).
//! 3. stkAAVE balance (`balanceOf` on the discount token).
//! 4. GHO discount percent (`getDiscountPercent` on the GHO vToken, with a
//!    revision-based skip guard — `v_token_revision >= 4` → skip).
//!
//! Plus the diagnostics path the standalone verifier reads through: a committed
//! market's rows load inside one read transaction
//! (`degenbot_db::AaveUpdaterDb::verification`), and the post-run zero-balance
//! sweep is `degenbot_db::AaveUpdaterDb::cleanup_zero_balance_positions` — no
//! caller spells a lock, a connection, or a transaction.
//!
//! The verification pass reads each position's on-chain state and reconciles it
//! against the committed rows; the `DEAD_ADDRESS` / `ZERO_ADDRESS` skip is part
//! of the contract (an address with no state has nothing to reconcile). The
//! reads are batched, not per-position: every check flattens its calls into one
//! `BlockReads::batch` per position kind, hash-pinned to the exact anchor the
//! gate states (ADR-105 D3).
//!
//! Every acquired fact is [`ReadEvidence`]: a reverted call, a payload that is
//! not the declared word, and a token that holds no code at the anchor are all
//! refusals ([`VerificationEvidenceError`]), never a zero balance. Only the
//! explicitly excluded addresses and the revision-deprecated GHO getter skip a
//! read.

use std::collections::BTreeMap;
use std::num::NonZeroU64;

use alloy::primitives::{Address, Bytes, U256};
use degenbot_db::sync::{AaveChunkApply, AavePreparationTx};
use degenbot_db::{
    AaveGhoAsset, AaveGhoDiscountHolderRow, AaveStkAaveHolderRow, AaveVerificationPositionRow,
    AaveVerificationTx, DbError, ScaledTokenPosition,
};
use degenbot_rpc::chain_evidence::{resolve_anchor_at_for_chain, BlockReads};
use degenbot_rpc::provider::AlloyProvider;
use degenbot_rpc::read_evidence::ReadEvidence;

use crate::RunError;
use degenbot_rpc::multicall3::MulticallOutcome;

/// The aToken / vToken scaled-token position kind (collateral / debt).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PositionKind {
    /// aToken scaled balance (collateral).
    Collateral,
    /// vToken scaled balance (debt).
    Debt,
}

/// Which field diverged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DivergenceField {
    /// The scaled `balance` column.
    Balance,
    /// The `last_index` column.
    LastIndex,
}

/// One named mismatch between the DB position state + the on-chain truth at
/// `block_number` (one divergence per row/column; can have up to two per
/// position if BOTH balance + index mismatch).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PositionDivergence {
    /// Collateral (aToken) or debt (vToken).
    pub kind: PositionKind,
    /// The DB surrogate `id` of the diverging position row.
    pub position_id: i64,
    /// The user's address (for human-readable reporting).
    pub user_address: Address,
    /// The aToken (collateral) or vToken (debt) address (the contract the
    /// `scaledBalanceOf` / `getPreviousIndex` was called on).
    pub token_address: Address,
    /// The block the verification was performed at.
    pub block_number: u64,
    /// Which field mismatched.
    pub field: DivergenceField,
    /// What the DB row held.
    pub expected: U256,
    /// What `scaledBalanceOf` / `getPreviousIndex` returned on-chain.
    pub actual: U256,
}

impl PositionDivergence {
    /// The operator-facing names for this divergence's kind and field.
    const fn names(&self) -> (&'static str, &'static str) {
        let kind = match self.kind {
            PositionKind::Collateral => "collateral",
            PositionKind::Debt => "debt",
        };
        let field = match self.field {
            DivergenceField::Balance => "balance",
            DivergenceField::LastIndex => "last_index",
        };
        (kind, field)
    }
}

/// The one named-mismatch line every failure surface prints: the CLI error,
/// the run record's `last_error`, and the Python seam's `AssertionError` all
/// render this same fact, so an operator sees the same words everywhere.
impl std::fmt::Display for PositionDivergence {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (kind, field) = self.names();
        write!(
            f,
            "{kind} {field} pos={}: user {:?} token {:?} expected={} actual={}",
            self.position_id, self.user_address, self.token_address, self.expected, self.actual,
        )
    }
}

/// A row loaded from the DB for the verify pass: one position, the identity the
/// on-chain read is issued for, and the DB's expectation.
#[derive(Debug, Clone, Copy)]
pub struct VerificationPosition {
    pub kind: PositionKind,
    pub position_id: i64,
    pub user_address: Address,
    pub token_address: Address,
    pub balance: U256,
    pub last_index: Option<U256>,
}

/// What one position's token reported on chain at the verify block - the
/// acquisition phase's whole product, joined to its position by identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PositionTruth {
    pub kind: PositionKind,
    pub position_id: i64,
    pub balance: U256,
    pub last_index: U256,
}

/// The position relation a verify-side `PositionKind` reads.
fn position_relation(kind: PositionKind) -> ScaledTokenPosition {
    match kind {
        PositionKind::Collateral => ScaledTokenPosition::Collateral,
        PositionKind::Debt => ScaledTokenPosition::Debt,
    }
}

/// The relational read seam every verification loader runs through: a chunk's
/// typed `AaveChunkApply` over its uncommitted transaction, a preparation
/// window's `AavePreparationTx`, or the standalone verifier's own read
/// transaction (`AaveVerificationTx`).
///
/// All three name the same SQL — every door is a write-substrate
/// `DegenbotDb` body — so a pre-commit comparison and a post-commit
/// verification read the same rows by construction.
pub trait VerificationReads {
    /// The chain's GHO row.
    ///
    /// # Errors
    ///
    /// [`DbError::Sqlite`] on a query failure.
    fn gho_asset(&self, chain_id: i64) -> Result<Option<AaveGhoAsset>, DbError>;

    /// The GHO vToken revision the discount check's applicability turns on.
    ///
    /// # Errors
    ///
    /// [`DbError::Sqlite`] on a query failure.
    fn v_token_revision(&self, market_id: i64, v_token_id: i64) -> Result<Option<i64>, DbError>;

    /// The market's position rows for `position` (optionally limited to
    /// `user_addresses`), undecoded.
    ///
    /// # Errors
    ///
    /// [`DbError::Sqlite`] on a query failure.
    fn position_rows(
        &self,
        market_id: i64,
        position: ScaledTokenPosition,
        user_addresses: Option<&[Address]>,
    ) -> Result<Vec<AaveVerificationPositionRow>, DbError>;

    /// The market's cached stkAAVE balance rows (optionally limited to
    /// `user_addresses`).
    ///
    /// # Errors
    ///
    /// [`DbError::Sqlite`] on a query failure.
    fn stk_aave_rows(
        &self,
        market_id: i64,
        user_addresses: Option<&[Address]>,
    ) -> Result<Vec<AaveStkAaveHolderRow>, DbError>;

    /// The GHO discount rows of every user holding debt on `v_token_id`.
    ///
    /// # Errors
    ///
    /// [`DbError::Sqlite`] on a query failure.
    fn gho_discount_rows(
        &self,
        market_id: i64,
        v_token_id: i64,
        user_addresses: Option<&[Address]>,
    ) -> Result<Vec<AaveGhoDiscountHolderRow>, DbError>;
}

impl VerificationReads for AaveChunkApply<'_> {
    fn gho_asset(&self, chain_id: i64) -> Result<Option<AaveGhoAsset>, DbError> {
        self.gho_asset(chain_id)
    }

    fn v_token_revision(&self, market_id: i64, v_token_id: i64) -> Result<Option<i64>, DbError> {
        self.asset_v_token_revision(market_id, v_token_id)
    }

    fn position_rows(
        &self,
        market_id: i64,
        position: ScaledTokenPosition,
        user_addresses: Option<&[Address]>,
    ) -> Result<Vec<AaveVerificationPositionRow>, DbError> {
        self.verification_position_rows(market_id, position, user_addresses)
    }

    fn stk_aave_rows(
        &self,
        market_id: i64,
        user_addresses: Option<&[Address]>,
    ) -> Result<Vec<AaveStkAaveHolderRow>, DbError> {
        self.stk_aave_holder_rows(market_id, user_addresses)
    }

    fn gho_discount_rows(
        &self,
        market_id: i64,
        v_token_id: i64,
        user_addresses: Option<&[Address]>,
    ) -> Result<Vec<AaveGhoDiscountHolderRow>, DbError> {
        self.gho_discount_holder_rows(market_id, v_token_id, user_addresses)
    }
}

impl VerificationReads for AavePreparationTx<'_> {
    fn gho_asset(&self, chain_id: i64) -> Result<Option<AaveGhoAsset>, DbError> {
        self.gho_asset(chain_id)
    }

    fn v_token_revision(&self, market_id: i64, v_token_id: i64) -> Result<Option<i64>, DbError> {
        self.asset_v_token_revision(market_id, v_token_id)
    }

    fn position_rows(
        &self,
        market_id: i64,
        position: ScaledTokenPosition,
        user_addresses: Option<&[Address]>,
    ) -> Result<Vec<AaveVerificationPositionRow>, DbError> {
        self.verification_position_rows(market_id, position, user_addresses)
    }

    fn stk_aave_rows(
        &self,
        market_id: i64,
        user_addresses: Option<&[Address]>,
    ) -> Result<Vec<AaveStkAaveHolderRow>, DbError> {
        self.stk_aave_holder_rows(market_id, user_addresses)
    }

    fn gho_discount_rows(
        &self,
        market_id: i64,
        v_token_id: i64,
        user_addresses: Option<&[Address]>,
    ) -> Result<Vec<AaveGhoDiscountHolderRow>, DbError> {
        self.gho_discount_holder_rows(market_id, v_token_id, user_addresses)
    }
}

impl VerificationReads for AaveVerificationTx<'_> {
    fn gho_asset(&self, chain_id: i64) -> Result<Option<AaveGhoAsset>, DbError> {
        self.gho_asset(chain_id)
    }

    fn v_token_revision(&self, market_id: i64, v_token_id: i64) -> Result<Option<i64>, DbError> {
        self.asset_v_token_revision(market_id, v_token_id)
    }

    fn position_rows(
        &self,
        market_id: i64,
        position: ScaledTokenPosition,
        user_addresses: Option<&[Address]>,
    ) -> Result<Vec<AaveVerificationPositionRow>, DbError> {
        self.verification_position_rows(market_id, position, user_addresses)
    }

    fn stk_aave_rows(
        &self,
        market_id: i64,
        user_addresses: Option<&[Address]>,
    ) -> Result<Vec<AaveStkAaveHolderRow>, DbError> {
        self.stk_aave_holder_rows(market_id, user_addresses)
    }

    fn gho_discount_rows(
        &self,
        market_id: i64,
        v_token_id: i64,
        user_addresses: Option<&[Address]>,
    ) -> Result<Vec<AaveGhoDiscountHolderRow>, DbError> {
        self.gho_discount_holder_rows(market_id, v_token_id, user_addresses)
    }
}

/// This module's unit fixtures seed a minimal schema on a caller's own
/// connection; they read it through the same `DegenbotDb::*_on_conn` bodies so a
/// fixture proves the production read instead of a parallel copy. Nothing
/// outside this crate's tests carries it: a production verification reads
/// through the handle's `AaveVerificationTx`.
#[cfg(test)]
impl VerificationReads for rusqlite::Connection {
    fn gho_asset(&self, chain_id: i64) -> Result<Option<AaveGhoAsset>, DbError> {
        degenbot_db::fixture::FixtureDb::fetch_aave_gho_asset_on_conn(self, chain_id)
    }

    fn v_token_revision(&self, market_id: i64, v_token_id: i64) -> Result<Option<i64>, DbError> {
        degenbot_db::fixture::FixtureDb::lookup_asset_v_token_revision_on_conn(
            self, market_id, v_token_id,
        )
    }

    fn position_rows(
        &self,
        market_id: i64,
        position: ScaledTokenPosition,
        user_addresses: Option<&[Address]>,
    ) -> Result<Vec<AaveVerificationPositionRow>, DbError> {
        degenbot_db::fixture::FixtureDb::verification_position_rows_on_conn(
            self,
            market_id,
            position,
            user_addresses,
        )
    }

    fn stk_aave_rows(
        &self,
        market_id: i64,
        user_addresses: Option<&[Address]>,
    ) -> Result<Vec<AaveStkAaveHolderRow>, DbError> {
        degenbot_db::fixture::FixtureDb::stk_aave_holder_rows_on_conn(
            self,
            market_id,
            user_addresses,
        )
    }

    fn gho_discount_rows(
        &self,
        market_id: i64,
        v_token_id: i64,
        user_addresses: Option<&[Address]>,
    ) -> Result<Vec<AaveGhoDiscountHolderRow>, DbError> {
        degenbot_db::fixture::FixtureDb::gho_discount_holder_rows_on_conn(
            self,
            market_id,
            v_token_id,
            user_addresses,
        )
    }
}

/// The positions table for `kind`.
fn positions_table(kind: PositionKind) -> &'static str {
    match kind {
        PositionKind::Collateral => "aave_v3_collateral_positions",
        PositionKind::Debt => "aave_v3_debt_positions",
    }
}

/// Load `{collateral,debt}_positions` joined to user (address) + asset →
/// aToken/vToken erc20 token address, filtered by `market_id` (+ optional
/// `user_addresses`).
///
/// # Errors
///
/// A row whose address, balance, or `last_index` column does not parse is a
/// [`DbError::Decode`] naming the table, the row id, the column, and the
/// stored value. The load refuses rather than dropping the row: the verify
/// pass would otherwise compare a position set the DB does not hold and
/// report the dropped position as green.
fn load_position_rows(
    reads: &impl VerificationReads,
    market_id: i64,
    kind: PositionKind,
    user_addresses: Option<&[Address]>,
) -> Result<Vec<VerificationPosition>, DbError> {
    let table = positions_table(kind);
    let mut rows: Vec<VerificationPosition> = Vec::new();
    for row in reads.position_rows(market_id, position_relation(kind), user_addresses)? {
        let pid = row.position_id;
        let user_address = row
            .user_address
            .parse()
            .map_err(|e| decode_position_row(table, pid, "address", &row.user_address, e))?;
        let token_address = row
            .token_address
            .parse()
            .map_err(|e| decode_position_row(table, pid, "token_address", &row.token_address, e))?;
        let balance = parse_u256(&row.balance)
            .map_err(|e| decode_position_row(table, pid, "balance", &row.balance, e))?;
        let last_index = match row.last_index.as_deref() {
            None => None,
            Some(s) => Some(
                parse_u256(s).map_err(|e| decode_position_row(table, pid, "last_index", s, e))?,
            ),
        };
        rows.push(VerificationPosition {
            kind,
            position_id: pid,
            user_address,
            token_address,
            balance,
            last_index,
        });
    }
    Ok(rows)
}

/// The typed refusal for one unparseable column of one row: the table, the row,
/// the column, and the stored value.
fn decode_position_row(
    table: &str,
    position_id: i64,
    column: &str,
    value: &str,
    why: impl std::fmt::Display,
) -> DbError {
    DbError::Decode(format!(
        "{table} id={position_id}: {column} {value:?} does not parse: {why}"
    ))
}

/// Parse a (decimal or `0x…` hex) U256 string from a DB TEXT/VARCHAR(78).
fn parse_u256(s: &str) -> Result<U256, DbError> {
    // One strict read (degenbot_core::hex_utils): a 0x/0X prefix selects hex
    // under the one-prefix rule, otherwise decimal; an empty or
    // whitespace-only body refuses — ruint reads "" as zero in every radix.
    degenbot_core::hex_utils::parse_hex_or_decimal::<U256>(s)
        .map_err(|e| DbError::Decode(format!("bad U256 {s:?}: {e}")))
}

/// keccak256("scaledBalanceOf(address)")[0..4] = `0x1da24f3e`.
const SCALED_BALANCE_OF_SELECTOR: [u8; 4] = [0x1d, 0xa2, 0x4f, 0x3e];
/// keccak256("getPreviousIndex(address)")[0..4] = `0xe0753986`.
const GET_PREVIOUS_INDEX_SELECTOR: [u8; 4] = [0xe0, 0x75, 0x39, 0x86];

/// keccak256("balanceOf(address)")[0..4] = `0x70a08231`.
const BALANCE_OF_SELECTOR: [u8; 4] = [0x70, 0xa0, 0x82, 0x31];

/// Build the 36-byte calldata `selector(4) + address(32, left-padded)`.
fn build_call_data(selector: [u8; 4], user: Address) -> Bytes {
    let mut buf = [0u8; 36];
    buf[0..4].copy_from_slice(&selector);
    buf[16..36].copy_from_slice(user.as_slice());
    Bytes::copy_from_slice(&buf)
}

const DEAD_ADDRESS: Address =
    alloy::primitives::address!("0x000000000000000000000000000000000000dEaD");
const ZERO_ADDRESS: Address = Address::ZERO;

/// The verify pass's read side: every position row the comparison will judge,
/// collateral family first then debt, dead/zero-address users dropped (no call
/// is ever issued for them). This is the SQL half and issues no RPC, so a
/// caller can load it inside a write transaction while the chain reads happened
/// earlier.
///
/// # Errors
///
/// A row whose address, balance or `last_index` column does not parse refuses
/// the load (never a dropped row).
pub fn load_verification_positions(
    reads: &impl VerificationReads,
    market_id: i64,
    user_addresses: Option<&[Address]>,
) -> Result<Vec<VerificationPosition>, DbError> {
    let mut positions: Vec<VerificationPosition> = Vec::new();
    for kind in [PositionKind::Collateral, PositionKind::Debt] {
        positions.extend(
            load_position_rows(reads, market_id, kind, user_addresses)?
                .into_iter()
                .filter(|row| row.user_address != DEAD_ADDRESS && row.user_address != ZERO_ADDRESS),
        );
    }
    Ok(positions)
}

/// Why a tracked row's on-chain truth was not acquired.
///
/// Each variant carries the read EVIDENCE — which row, which token, and what the
/// read carried instead of a value. Every one of them refuses the acquisition: a
/// reverted, short, or code-less read is not a zero balance, and comparing it
/// would report either a fabricated divergence or a fabricated green.
#[derive(Debug, thiserror::Error)]
pub enum VerificationEvidenceError {
    /// A collateral/debt position's read carried no word.
    #[error("position {position_id} ({kind:?}) {field} for {user_address} at {token_address}: {evidence}")]
    Position {
        /// Collateral (aToken) or debt (vToken).
        kind: PositionKind,
        /// The DB surrogate id of the position row.
        position_id: i64,
        /// The user the read was issued for.
        user_address: Address,
        /// The token the read was issued on.
        token_address: Address,
        /// The getter the read asked for.
        field: &'static str,
        /// What the read carried.
        evidence: ReadEvidence<U256>,
    },
    /// The stkAAVE balance check's read carried no word.
    #[error("user {user_id} ({user_address}) stkAAVE balance at {token_address}: {evidence}")]
    StkAave {
        /// The DB surrogate id of the user row.
        user_id: i64,
        /// The user the read was issued for.
        user_address: Address,
        /// The discount token the read was issued on.
        token_address: Address,
        /// What the read carried.
        evidence: ReadEvidence<U256>,
    },
    /// The GHO discount check's read carried no word.
    #[error("user {user_id} ({user_address}) GHO discount at {token_address}: {evidence}")]
    GhoDiscount {
        /// The DB surrogate id of the user row.
        user_id: i64,
        /// The user the read was issued for.
        user_address: Address,
        /// The GHO vToken the read was issued on.
        token_address: Address,
        /// What the read carried.
        evidence: ReadEvidence<U256>,
    },
    /// The position-truth batch answered a different number of outcomes than
    /// the two-per-row calls it was issued.
    #[error("position truth batch answered {actual} outcomes for {expected} requests")]
    BatchStride {
        /// The exact outcome count the calls require.
        expected: usize,
        /// The outcomes the batch answered.
        actual: usize,
    },
    /// The GHO discount read answered a word outside the stored percent column.
    #[error("user {user_id} ({user_address}) GHO discount at {token_address} = {value} does not fit a signed 64-bit percent")]
    GhoDiscountOutOfRange {
        /// The DB surrogate id of the user row.
        user_id: i64,
        /// The user the read was issued for.
        user_address: Address,
        /// The GHO vToken the read was issued on.
        token_address: Address,
        /// The word the token answered.
        value: U256,
    },
}

/// The getter the position reads ask for, as the refusal names it.
const BALANCE_GETTER: &str = "scaledBalanceOf";
/// The index getter the position reads ask for, as the refusal names it.
const LAST_INDEX_GETTER: &str = "getPreviousIndex";

/// Whether `address` holds code at the view's anchor, read once per distinct
/// token: one anchor answers for every position on the same token.
#[expect(clippy::result_large_err)]
async fn token_code_present(
    reads: &BlockReads<'_>,
    cache: &mut BTreeMap<Address, bool>,
    address: Address,
) -> Result<bool, RunError> {
    if let Some(present) = cache.get(&address) {
        return Ok(*present);
    }
    let present = reads.code_present(address).await?;
    cache.insert(address, present);
    Ok(present)
}

/// One position read's word, or the refusal naming the evidence.
#[expect(clippy::result_large_err)]
fn position_word(
    row: &VerificationPosition,
    getter: &'static str,
    code_present: bool,
    outcome: &MulticallOutcome,
) -> Result<U256, RunError> {
    match ReadEvidence::<U256>::from_outcome(row.token_address, code_present, outcome) {
        ReadEvidence::Value(word) => Ok(word),
        evidence => Err(VerificationEvidenceError::Position {
            kind: row.kind,
            position_id: row.position_id,
            user_address: row.user_address,
            token_address: row.token_address,
            field: getter,
            evidence,
        }
        .into()),
    }
}

/// The verify pass's chain half: one Multicall3 batch reading
/// `scaledBalanceOf` + `getPreviousIndex` for every position at the view's
/// exact anchor. Pure RPC - no SQL - so it runs in resolution, outside the
/// chunk's write transaction, and its product is joined back by identity.
///
/// The token's code presence is read once per distinct token, so a tracked token
/// that holds no code at the anchor is [`ReadEvidence::NoCode`] instead of an
/// empty answer read as a zero balance.
///
/// # Errors
///
/// [`RunError::VerificationEvidence`] when a read carries no word (a revert, a
/// short return, or no code), [`RunError::ExactRead`] when the node cannot serve
/// a read at the anchor. A transport fault aborts the acquisition instead of
/// reading every position as zero.
#[hotpath::measure(label = "aave.verify.touched_acquire")]
#[expect(clippy::result_large_err)]
pub async fn acquire_position_truth(
    reads: &BlockReads<'_>,
    positions: &[VerificationPosition],
) -> Result<Vec<PositionTruth>, RunError> {
    let mut code: BTreeMap<Address, bool> = BTreeMap::new();
    let mut truth: Vec<PositionTruth> = Vec::with_capacity(positions.len());
    for kind in [PositionKind::Collateral, PositionKind::Debt] {
        let rows: Vec<&VerificationPosition> =
            positions.iter().filter(|row| row.kind == kind).collect();
        if rows.is_empty() {
            continue;
        }
        // Flatten two calls per row — [scaledBalanceOf, getPreviousIndex] —
        // into one Multicall3 batch, then map the results back in stride.
        let mut calls: Vec<(Address, Bytes)> = Vec::with_capacity(rows.len() * 2);
        for row in &rows {
            calls.push((
                row.token_address,
                build_call_data(SCALED_BALANCE_OF_SELECTOR, row.user_address),
            ));
            calls.push((
                row.token_address,
                build_call_data(GET_PREVIOUS_INDEX_SELECTOR, row.user_address),
            ));
        }
        let results = reads.batch(&calls).await?;
        let (result_pairs, remainder) = results.as_chunks::<2>();
        if !remainder.is_empty() || result_pairs.len() != rows.len() {
            return Err(VerificationEvidenceError::BatchStride {
                expected: rows.len() * 2,
                actual: results.len(),
            }
            .into());
        }
        for (row, chunk) in rows.iter().zip(result_pairs) {
            let present = token_code_present(reads, &mut code, row.token_address).await?;
            truth.push(PositionTruth {
                kind,
                position_id: row.position_id,
                balance: position_word(row, BALANCE_GETTER, present, &chunk[0])?,
                last_index: position_word(row, LAST_INDEX_GETTER, present, &chunk[1])?,
            });
        }
    }
    Ok(truth)
}

/// The verify pass's comparison: the DB rows against the acquired truth. Pure -
/// no RPC - so it runs on the chunk's uncommitted transaction while the chain
/// reads finished in resolution.
///
/// A position the truth names but the rows no longer hold is a divergence: the
/// chain reported state the DB has no row for.
#[must_use]
#[hotpath::measure(label = "aave.verify.touched_compare")]
pub fn compare_position_truth(
    positions: &[VerificationPosition],
    truth: &[PositionTruth],
    block_number: u64,
) -> Vec<PositionDivergence> {
    let mut divergences: Vec<PositionDivergence> = Vec::new();
    for truth_row in truth {
        let Some(row) = positions
            .iter()
            .find(|row| row.kind == truth_row.kind && row.position_id == truth_row.position_id)
        else {
            divergences.push(PositionDivergence {
                kind: truth_row.kind,
                position_id: truth_row.position_id,
                user_address: ZERO_ADDRESS,
                token_address: ZERO_ADDRESS,
                block_number,
                field: DivergenceField::Balance,
                expected: U256::ZERO,
                actual: truth_row.balance,
            });
            continue;
        };
        if truth_row.balance != row.balance {
            divergences.push(PositionDivergence {
                kind: row.kind,
                position_id: row.position_id,
                user_address: row.user_address,
                token_address: row.token_address,
                block_number,
                field: DivergenceField::Balance,
                expected: row.balance,
                actual: truth_row.balance,
            });
        }
        let expected_index = row.last_index.unwrap_or(U256::ZERO);
        if truth_row.last_index != expected_index {
            divergences.push(PositionDivergence {
                kind: row.kind,
                position_id: row.position_id,
                user_address: row.user_address,
                token_address: row.token_address,
                block_number,
                field: DivergenceField::LastIndex,
                expected: expected_index,
                actual: truth_row.last_index,
            });
        }
    }
    divergences
}

// ── stkAAVE balance + GHO discount verification ─────────────────────────

/// keccak256("getDiscountPercent(address)")[0..4] = `0x6c53272b`.
const GET_DISCOUNT_PERCENT_SELECTOR: [u8; 4] = [0x6c, 0x53, 0x27, 0x2b];

/// A unified divergence from any of the 4 verification checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VerificationDivergence {
    /// Scaled-token position (collateral or debt) balance/index mismatch
    /// (checks 1 + 2 — the `compare_position_truth` output).
    ScaledToken(PositionDivergence),
    /// stkAAVE balance mismatch on `aave_v3_users.stk_aave_balance`
    /// (check 3 — `balanceOf` on the discount token).
    StkAaveBalance {
        user_id: i64,
        user_address: Address,
        token_address: Address,
        block_number: u64,
        expected: U256,
        actual: U256,
    },
    /// GHO discount percent mismatch on `aave_v3_users.gho_discount`
    /// (check 4 — `getDiscountPercent` on the GHO vToken).
    GhoDiscount {
        user_id: i64,
        user_address: Address,
        token_address: Address,
        block_number: u64,
        expected: i64,
        actual: i64,
    },
    /// A stored stkAAVE holder row has no acquired chain truth to compare
    /// against (check 3 join). Acquisition produces one truth per row, so a
    /// missing join is a broken acquisition/join, never a silent green match.
    StkAaveTruthMissing {
        user_id: i64,
        user_address: Address,
        token_address: Address,
        block_number: u64,
        expected: U256,
    },
    /// A stored GHO discount holder row has no acquired chain truth (check 4
    /// join) — the mirror of `StkAaveTruthMissing`.
    GhoDiscountTruthMissing {
        user_id: i64,
        user_address: Address,
        token_address: Address,
        block_number: u64,
        expected: i64,
    },
}

/// The one-line rendering of any of the 4 checks' divergences, under the same
/// words [`PositionDivergence`] uses.
impl std::fmt::Display for VerificationDivergence {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ScaledToken(divergence) => divergence.fmt(f),
            Self::StkAaveBalance {
                user_address,
                token_address,
                expected,
                actual,
                ..
            } => write!(
                f,
                "stkAAVE balance: user {user_address:?} token {token_address:?} \
                 expected={expected} actual={actual}",
            ),
            Self::GhoDiscount {
                user_address,
                token_address,
                expected,
                actual,
                ..
            } => write!(
                f,
                "gho discount: user {user_address:?} token {token_address:?} \
                 expected={expected} actual={actual}",
            ),
            Self::StkAaveTruthMissing {
                user_address,
                token_address,
                expected,
                ..
            } => write!(
                f,
                "stkAAVE balance truth missing: user {user_address:?} token \
                 {token_address:?} expected={expected}",
            ),
            Self::GhoDiscountTruthMissing {
                user_address,
                token_address,
                expected,
                ..
            } => write!(
                f,
                "gho discount truth missing: user {user_address:?} token \
                 {token_address:?} expected={expected}",
            ),
        }
    }
}

/// The chain truth for one user's stkAAVE balance, joined by user id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StkAaveTruth {
    pub user_id: i64,
    pub balance: U256,
}

/// The chain truth for one user's GHO discount percent, joined by user id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GhoDiscountTruth {
    pub user_id: i64,
    pub discount: i64,
}

/// Every chain fact a market-wide verification compares: the acquisition
/// phase's whole product, keyed so the comparison phase can join it to the
/// rows it reads on the (possibly uncommitted) connection.
#[derive(Debug, Default, Clone)]
pub struct VerificationTruth {
    pub positions: Vec<PositionTruth>,
    pub stk_aave: Vec<StkAaveTruth>,
    pub gho_discount: Vec<GhoDiscountTruth>,
}

/// One row of the stkAAVE check's read side.
#[derive(Debug)]
struct StkAaveRow {
    user_id: i64,
    user_address: Address,
    expected: U256,
}

/// One row of the GHO discount check's read side.
#[derive(Debug)]
struct GhoDiscountRow {
    user_id: i64,
    user_address: Address,
    expected: i64,
}

/// The verify pass's read side: every relational fact the acquisition needs,
/// loaded in one synchronous pass so the async acquisition issues no SQL (and
/// no caller's SQLite guard is held across its RPC).
#[derive(Debug, Default)]
pub struct VerificationTruthRows {
    positions: Vec<VerificationPosition>,
    stk_aave_token: Option<Address>,
    stk_aave_rows: Vec<StkAaveRow>,
    gho_target: Option<(i64, Address)>,
    gho_rows: Vec<GhoDiscountRow>,
}

/// Load the full (market-wide or user-filtered) verification read side.
///
/// # Errors
///
/// A row whose address, balance, `last_index`, present `stk_aave_balance`,
/// or holder `user_address` does not parse refuses the load (never a dropped
/// row).
pub fn load_verification_truth_rows(
    reads: &impl VerificationReads,
    market_id: i64,
    chain_id: i64,
    user_addresses: Option<&[Address]>,
) -> Result<VerificationTruthRows, DbError> {
    let positions = load_verification_positions(reads, market_id, user_addresses)?;
    let stk_aave_token = stk_aave_discount_token(reads, chain_id)?;
    let stk_aave_rows = match stk_aave_token {
        Some(_) => load_stk_aave_rows(reads, market_id, user_addresses)?,
        None => Vec::new(),
    };
    let gho_target = gho_discount_target(reads, market_id, chain_id)?;
    let gho_rows = match gho_target {
        Some((v_token_id, _)) => {
            load_gho_discount_rows(reads, market_id, v_token_id, user_addresses)?
        }
        None => Vec::new(),
    };
    Ok(VerificationTruthRows {
        positions,
        stk_aave_token,
        stk_aave_rows,
        gho_target,
        gho_rows,
    })
}

impl VerificationTruthRows {
    /// The scaled-token rows (collateral + debt) this pass compares.
    #[must_use]
    pub fn position_count(&self) -> usize {
        self.positions.len()
    }

    /// The stkAAVE holders this pass compares (`0` when the market carries no
    /// discount token).
    #[must_use]
    pub fn stk_aave_count(&self) -> usize {
        self.stk_aave_rows.len()
    }

    /// The GHO discount holders this pass compares (`0` when the market carries
    /// no GHO target).
    #[must_use]
    pub fn gho_discount_count(&self) -> usize {
        self.gho_rows.len()
    }
}

/// The stkAAVE token the balance check reads, when the market carries one.
fn stk_aave_discount_token(
    reads: &impl VerificationReads,
    chain_id: i64,
) -> Result<Option<Address>, DbError> {
    let Some(gho_asset) = reads.gho_asset(chain_id)? else {
        return Ok(None);
    };
    let Some(raw) = gho_asset.v_gho_discount_token.as_deref() else {
        return Ok(None);
    };
    raw.parse::<Address>().map(Some).map_err(|error| {
        DbError::Decode(format!(
            "aave_gho_tokens.v_gho_discount_token {raw:?} is not an address: {error}"
        ))
    })
}

/// The GHO vToken's discount-check target, when the mechanism is live at the
/// market's recorded revision.
fn gho_discount_target(
    reads: &impl VerificationReads,
    market_id: i64,
    chain_id: i64,
) -> Result<Option<(i64, Address)>, DbError> {
    let Some(gho_asset) = reads.gho_asset(chain_id)? else {
        return Ok(None);
    };
    let Some(v_token_id) = gho_asset.v_token_id else {
        return Ok(None);
    };
    let Some(raw_address) = gho_asset.v_token_address.as_deref() else {
        return Ok(None);
    };
    let v_token_address = raw_address.parse::<Address>().map_err(|error| {
        DbError::Decode(format!(
            "aave_gho_tokens.v_token_address {raw_address:?} is not an address: {error}"
        ))
    })?;
    let revision: Option<i64> = reads.v_token_revision(market_id, v_token_id)?;
    let Some(revision) = revision else {
        return Err(DbError::MissingRow(format!(
            "aave_v3_assets v_token_revision missing for v_token_id {v_token_id} in market {market_id}"
        )));
    };
    let revision = u32::try_from(revision).map_err(|_| {
        DbError::Decode(format!(
            "v_token_revision {revision} for v_token_id {v_token_id} does not fit u32"
        ))
    })?;
    if crate::updater::revision::gho_discount_retired(revision) {
        return Ok(None);
    }
    Ok(Some((v_token_id, v_token_address)))
}

/// The stkAAVE holder rows the pass compares.
///
/// An ABSENT cached balance (`None`) is the documented default of zero — the
/// holder's balance was never cached. A PRESENT balance the door cannot read
/// refuses the load with its row context instead: folding it into that same
/// zero would claim a balance the row never stated.
///
/// # Errors
///
/// A row whose present `stk_aave_balance` column does not parse is a
/// [`DbError::Decode`] naming the table, the row id, the column and the stored
/// value.
fn load_stk_aave_rows(
    reads: &impl VerificationReads,
    market_id: i64,
    user_addresses: Option<&[Address]>,
) -> Result<Vec<StkAaveRow>, DbError> {
    let mut rows = Vec::new();
    for row in reads.stk_aave_rows(market_id, user_addresses)? {
        let user_address: Address = row.user_address.parse().map_err(|e| {
            decode_position_row(
                "aave_v3_users",
                row.user_id,
                "address",
                &row.user_address,
                e,
            )
        })?;
        let expected = match row.stk_aave_balance.as_deref() {
            None => U256::ZERO,
            Some(text) => parse_u256(text).map_err(|e| {
                decode_position_row("aave_v3_users", row.user_id, "stk_aave_balance", text, e)
            })?,
        };
        rows.push(StkAaveRow {
            user_id: row.user_id,
            user_address,
            expected,
        });
    }
    Ok(rows)
}

fn load_gho_discount_rows(
    reads: &impl VerificationReads,
    market_id: i64,
    v_token_id: i64,
    user_addresses: Option<&[Address]>,
) -> Result<Vec<GhoDiscountRow>, DbError> {
    let mut rows = Vec::new();
    for row in reads.gho_discount_rows(market_id, v_token_id, user_addresses)? {
        let user_address: Address = row.user_address.parse().map_err(|e| {
            decode_position_row(
                "aave_v3_users",
                row.user_id,
                "address",
                &row.user_address,
                e,
            )
        })?;
        rows.push(GhoDiscountRow {
            user_id: row.user_id,
            user_address,
            expected: row.gho_discount,
        });
    }
    Ok(rows)
}

/// Acquire every chain fact the market-wide verification compares, in ONE
/// resolution phase: no SQL write, no transaction. The reads are batched
/// (Multicall3 for the scaled-token and discount checks, one `balanceOf` batch
/// for stkAAVE) exactly as the single-shot verifier issued them.
///
/// # Errors
///
/// [`RunError::VerificationEvidence`] when a read carries no word, and
/// [`RunError::ExactRead`] when the node cannot serve a read at the anchor: a
/// transport fault aborts the acquisition rather than reading every fact as
/// zero.
#[hotpath::measure(label = "aave.verify.full_acquire")]
#[expect(clippy::result_large_err)]
pub async fn acquire_verification_truth(
    rows: &VerificationTruthRows,
    reads: &BlockReads<'_>,
) -> Result<VerificationTruth, RunError> {
    let positions = acquire_position_truth(reads, &rows.positions).await?;

    let stk_aave = match rows.stk_aave_token {
        Some(token_address) => {
            let rows = &rows.stk_aave_rows;
            if rows.is_empty() {
                Vec::new()
            } else {
                let calls: Vec<(Address, Bytes)> = rows
                    .iter()
                    .map(|row| {
                        (
                            token_address,
                            build_call_data(BALANCE_OF_SELECTOR, row.user_address),
                        )
                    })
                    .collect();
                let results = reads.batch(&calls).await?;
                let present = reads.code_present(token_address).await?;
                let mut truth_rows = Vec::with_capacity(rows.len());
                for (row, result) in rows.iter().zip(results.iter()) {
                    match ReadEvidence::<U256>::from_outcome(token_address, present, result) {
                        ReadEvidence::Value(balance) => truth_rows.push(StkAaveTruth {
                            user_id: row.user_id,
                            balance,
                        }),
                        evidence => {
                            return Err(VerificationEvidenceError::StkAave {
                                user_id: row.user_id,
                                user_address: row.user_address,
                                token_address,
                                evidence,
                            }
                            .into())
                        }
                    }
                }
                truth_rows
            }
        }
        None => Vec::new(),
    };

    let gho_discount = match rows.gho_target {
        Some((_v_token_id, v_token_address)) => {
            let rows = &rows.gho_rows;
            if rows.is_empty() {
                Vec::new()
            } else {
                let calls: Vec<(Address, Bytes)> = rows
                    .iter()
                    .map(|row| {
                        (
                            v_token_address,
                            build_call_data(GET_DISCOUNT_PERCENT_SELECTOR, row.user_address),
                        )
                    })
                    .collect();
                let results = reads.batch(&calls).await?;
                let present = reads.code_present(v_token_address).await?;
                let mut truth_rows = Vec::with_capacity(rows.len());
                for (row, result) in rows.iter().zip(results.iter()) {
                    match ReadEvidence::<U256>::from_outcome(v_token_address, present, result) {
                        ReadEvidence::Value(word) => match i64::try_from(word) {
                            Ok(discount) => truth_rows.push(GhoDiscountTruth {
                                user_id: row.user_id,
                                discount,
                            }),
                            Err(_) => {
                                return Err(VerificationEvidenceError::GhoDiscountOutOfRange {
                                    user_id: row.user_id,
                                    user_address: row.user_address,
                                    token_address: v_token_address,
                                    value: word,
                                }
                                .into())
                            }
                        },
                        evidence => {
                            return Err(VerificationEvidenceError::GhoDiscount {
                                user_id: row.user_id,
                                user_address: row.user_address,
                                token_address: v_token_address,
                                evidence,
                            }
                            .into())
                        }
                    }
                }
                truth_rows
            }
        }
        None => Vec::new(),
    };

    Ok(VerificationTruth {
        positions,
        stk_aave,
        gho_discount,
    })
}

/// Compare the acquired truth against the rows a locked read window loaded.
/// Pure: no SQL and no RPC, so a caller runs it inside a lock window and never
/// across an await.
#[must_use]
pub fn compare_verification_truth(
    rows: &VerificationTruthRows,
    truth: &VerificationTruth,
    block_number: u64,
) -> Vec<VerificationDivergence> {
    let mut divergences = Vec::new();

    for divergence in compare_position_truth(&rows.positions, &truth.positions, block_number) {
        divergences.push(VerificationDivergence::ScaledToken(divergence));
    }

    if let Some(token_address) = rows.stk_aave_token {
        for row in &rows.stk_aave_rows {
            let Some(truth_row) = truth
                .stk_aave
                .iter()
                .find(|entry| entry.user_id == row.user_id)
            else {
                divergences.push(VerificationDivergence::StkAaveTruthMissing {
                    user_id: row.user_id,
                    user_address: row.user_address,
                    token_address,
                    block_number,
                    expected: row.expected,
                });
                continue;
            };
            if truth_row.balance != row.expected {
                divergences.push(VerificationDivergence::StkAaveBalance {
                    user_id: row.user_id,
                    user_address: row.user_address,
                    token_address,
                    block_number,
                    expected: row.expected,
                    actual: truth_row.balance,
                });
            }
        }
    }

    if let Some((_, v_token_address)) = rows.gho_target {
        for row in &rows.gho_rows {
            let Some(truth_row) = truth
                .gho_discount
                .iter()
                .find(|entry| entry.user_id == row.user_id)
            else {
                divergences.push(VerificationDivergence::GhoDiscountTruthMissing {
                    user_id: row.user_id,
                    user_address: row.user_address,
                    token_address: v_token_address,
                    block_number,
                    expected: row.expected,
                });
                continue;
            };
            if truth_row.discount != row.expected {
                divergences.push(VerificationDivergence::GhoDiscount {
                    user_id: row.user_id,
                    user_address: row.user_address,
                    token_address: v_token_address,
                    block_number,
                    expected: row.expected,
                    actual: truth_row.discount,
                });
            }
        }
    }

    divergences
}
/// Acquire the scaled-token truth a verification compares, at `block_number`.
///
/// The only half of the check that touches the chain: it takes no connection,
/// so a caller loads its rows under the guard, drops it here, and compares in a
/// second locked window.
///
/// # Errors
///
/// [`RunError::VerificationEvidence`] when a read carries no word, and
/// [`RunError::ExactRead`] when the node cannot serve a read at the anchor.
#[expect(clippy::result_large_err)]
pub async fn acquire_position_truth_at(
    provider: &AlloyProvider,
    chain_id: u64,
    block_number: u64,
    positions: &[VerificationPosition],
) -> Result<Vec<PositionTruth>, RunError> {
    let anchor = resolve_anchor_at_for_chain(provider, chain_id, block_number).await?;
    acquire_position_truth(&BlockReads::at(provider, anchor), positions).await
}

/// Acquire every chain fact a market-wide verification compares, at
/// `block_number`: the connection-free half of the check.
///
/// # Errors
///
/// [`RunError::VerificationEvidence`] when a read carries no word, and
/// [`RunError::ExactRead`] when the node cannot serve a read at the anchor.
#[expect(clippy::result_large_err)]
pub async fn acquire_verification_truth_at(
    provider: &AlloyProvider,
    chain_id: u64,
    block_number: u64,
    rows: &VerificationTruthRows,
) -> Result<VerificationTruth, RunError> {
    let anchor = resolve_anchor_at_for_chain(provider, chain_id, block_number).await?;
    acquire_verification_truth(rows, &BlockReads::at(provider, anchor)).await
}

// ── verification-policy predicates (pure logic, no RPC) ───────────────

/// Whether a full (market-wide) verification should run at a block-number
/// interval boundary for the chunk `[working_start, chunk_end]`.
///
/// Fires when `interval` is `Some(n)` and the chunk CROSSES or LANDS-ON a
/// multiple of `n`: i.e. the multiple-of-`n` boundary in `[working_start,
/// chunk_end]` — equivalently `(working_start.saturating_sub(1) / n) !=
/// (chunk_end / n)`. A chunk larger than `n` (`chunk_size` > n) still fires
/// because it spans a multiple. `interval = None` never fires.
///
/// Edge cases: `chunk_end == 0` → false (no block processed); `working_start
/// == 0` saturates to 0 in the before term. The interval is a non-zero block
/// count by type, so the zero that would divide by zero — and, worse,
/// silently disable the market-wide gate for a whole run — cannot be stated at
/// all.
pub(crate) fn should_run_full_verify_at_interval(
    working_start: u64,
    chunk_end: u64,
    interval: Option<NonZeroU64>,
) -> bool {
    let Some(n) = interval.map(NonZeroU64::get) else {
        return false;
    };
    if chunk_end == 0 {
        return false;
    }
    let before = working_start.saturating_sub(1) / n;
    let after = chunk_end / n;
    before != after
}

/// Whether `chunk_end` is the run's final block: `chunk_end >= last_block`
/// OR `max_chunks_hit` (the loop broke because `max_chunks` was reached).
pub(crate) fn is_final_chunk(chunk_end: u64, last_block: u64, max_chunks_hit: bool) -> bool {
    max_chunks_hit || chunk_end >= last_block
}

#[cfg(test)]
#[expect(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    use alloy::primitives::keccak256;

    use crate::updater::test_chain::{Answer, ScriptedChain, HEAD_HASH, HEAD_NUMBER};

    const USER_ADDRESS: &str = "0x1111111111111111111111111111111111111111";
    const A_TOKEN_ADDRESS: &str = "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn a_token() -> Address {
        A_TOKEN_ADDRESS.parse().expect("the fixture address parses")
    }

    /// The empty-body family at the verify pass's position-column door: "" (the empty string),
    /// `"  "`, `"0x"` and `"0X"` refuse instead of fabricating zero.
    #[test]
    fn the_verify_u256_door_refuses_empty_bodies_in_every_spelling() {
        for text in ["", "  ", "0x", "0X", "0x  ", " 0X "] {
            assert!(
                super::parse_u256(text).is_err(),
                "position column {text:?} must refuse an empty body"
            );
        }
        assert_eq!(
            super::parse_u256("255").unwrap(),
            alloy::primitives::U256::from(255u64)
        );
        assert_eq!(
            super::parse_u256("0xff").unwrap(),
            alloy::primitives::U256::from(255u64)
        );
    }

    /// The stkAAVE read side's empty-body rule: a PRESENT cached balance the
    /// door cannot read refuses the load with its row context. Folding `""`
    /// into zero would claim the holder holds no stkAAVE — a balance the DB
    /// never stated.
    #[test]
    fn a_present_unreadable_stk_aave_balance_refuses_the_load_with_its_row() {
        let db = seed_with_position(USER_ADDRESS, A_TOKEN_ADDRESS, "0", None);
        let conn = db.lock();
        for text in ["", "  ", "0x", "nonsense"] {
            conn.execute(
                "UPDATE aave_v3_users SET stk_aave_balance = ?1 WHERE id = 1",
                [text],
            )
            .unwrap();
            let error = load_stk_aave_rows(&*conn, 1, None)
                .expect_err("a present unreadable cached balance is not zero");
            let message = error.to_string();
            assert!(
                message.contains("aave_v3_users id=1") && message.contains("stk_aave_balance"),
                "the refusal names the table, the row and the column, got {message}"
            );
            assert!(
                message.contains(&format!("{text:?}")),
                "the refusal names the stored value {text:?}, got {message}"
            );
        }
    }

    /// A reader serving exactly the stkAAVE holder rows handed to it: the
    /// ABSENT-balance arm reaches the loader only through a reader, because the
    /// DB query filters `stk_aave_balance IS NOT NULL`.
    struct StkAaveRowsOnly(Vec<AaveStkAaveHolderRow>);

    impl VerificationReads for StkAaveRowsOnly {
        fn gho_asset(&self, _chain_id: i64) -> Result<Option<AaveGhoAsset>, DbError> {
            Ok(None)
        }

        fn v_token_revision(
            &self,
            _market_id: i64,
            _v_token_id: i64,
        ) -> Result<Option<i64>, DbError> {
            Ok(None)
        }

        fn position_rows(
            &self,
            _market_id: i64,
            _position: ScaledTokenPosition,
            _user_addresses: Option<&[Address]>,
        ) -> Result<Vec<AaveVerificationPositionRow>, DbError> {
            Ok(Vec::new())
        }

        fn stk_aave_rows(
            &self,
            _market_id: i64,
            _user_addresses: Option<&[Address]>,
        ) -> Result<Vec<AaveStkAaveHolderRow>, DbError> {
            Ok(self.0.clone())
        }

        fn gho_discount_rows(
            &self,
            _market_id: i64,
            _v_token_id: i64,
            _user_addresses: Option<&[Address]>,
        ) -> Result<Vec<AaveGhoDiscountHolderRow>, DbError> {
            Ok(Vec::new())
        }
    }

    /// The stkAAVE read side's other arm: an ABSENT cached balance keeps the
    /// documented default (no stkAAVE), and a readable spelling parses.
    #[test]
    fn an_absent_stk_aave_balance_keeps_the_default_and_a_readable_one_parses() {
        let holder = |balance: Option<&str>| {
            StkAaveRowsOnly(vec![AaveStkAaveHolderRow {
                user_id: 7,
                user_address: USER_ADDRESS.to_string(),
                stk_aave_balance: balance.map(str::to_string),
            }])
        };

        let rows = load_stk_aave_rows(&holder(None), 1, None).unwrap();
        assert_eq!(rows.len(), 1, "the holder row loads");
        assert_eq!(rows[0].user_id, 7);
        assert_eq!(rows[0].expected, U256::ZERO, "an absent balance is zero");

        for (text, expected) in [("12345", 12_345u64), ("0xff", 255), (" 255 ", 255)] {
            let rows = load_stk_aave_rows(&holder(Some(text)), 1, None).unwrap();
            assert_eq!(rows[0].expected, U256::from(expected), "{text:?}");
        }
    }

    /// A reader serving holder rows with single-column facts for the loader
    /// refusal tests.
    struct HolderRowsOnly {
        stk: Vec<AaveStkAaveHolderRow>,
        gho: Vec<AaveGhoDiscountHolderRow>,
    }

    impl VerificationReads for HolderRowsOnly {
        fn gho_asset(&self, _chain_id: i64) -> Result<Option<AaveGhoAsset>, DbError> {
            Ok(None)
        }

        fn v_token_revision(
            &self,
            _market_id: i64,
            _v_token_id: i64,
        ) -> Result<Option<i64>, DbError> {
            Ok(None)
        }

        fn position_rows(
            &self,
            _market_id: i64,
            _position: ScaledTokenPosition,
            _user_addresses: Option<&[Address]>,
        ) -> Result<Vec<AaveVerificationPositionRow>, DbError> {
            Ok(Vec::new())
        }

        fn stk_aave_rows(
            &self,
            _market_id: i64,
            _user_addresses: Option<&[Address]>,
        ) -> Result<Vec<AaveStkAaveHolderRow>, DbError> {
            Ok(self.stk.clone())
        }

        fn gho_discount_rows(
            &self,
            _market_id: i64,
            _v_token_id: i64,
            _user_addresses: Option<&[Address]>,
        ) -> Result<Vec<AaveGhoDiscountHolderRow>, DbError> {
            Ok(self.gho.clone())
        }
    }

    /// A holder row whose `user_address` does not parse refuses the load with
    /// its row context instead of being silently dropped from the comparison.
    #[test]
    fn an_unparseable_holder_address_refuses_both_holder_loaders() {
        let bad = "not-an-address".to_string();
        let stk_reader = HolderRowsOnly {
            stk: vec![AaveStkAaveHolderRow {
                user_id: 7,
                user_address: bad.clone(),
                stk_aave_balance: Some("123".to_string()),
            }],
            gho: Vec::new(),
        };
        let error = load_stk_aave_rows(&stk_reader, 1, None)
            .expect_err("an unparseable stkAAVE holder address must refuse");
        let message = error.to_string();
        assert!(
            message.contains("aave_v3_users id=7") && message.contains("address"),
            "the refusal names the table, row and column: {message}"
        );

        let gho_reader = HolderRowsOnly {
            stk: Vec::new(),
            gho: vec![AaveGhoDiscountHolderRow {
                user_id: 9,
                user_address: bad,
                gho_discount: 250,
            }],
        };
        let error = load_gho_discount_rows(&gho_reader, 1, 3, None)
            .expect_err("an unparseable GHO holder address must refuse");
        let message = error.to_string();
        assert!(
            message.contains("aave_v3_users id=9") && message.contains("address"),
            "the refusal names the table, row and column: {message}"
        );
    }

    fn sel(signature: &str) -> [u8; 4] {
        let hash = keccak256(signature.as_bytes());
        let mut selector = [0u8; 4];
        selector.copy_from_slice(&hash[..4]);
        selector
    }

    /// One 32-byte word holding `value`.
    fn word(value: u64) -> Bytes {
        let mut out = [0u8; 32];
        out[24..].copy_from_slice(&value.to_be_bytes());
        Bytes::copy_from_slice(&out)
    }

    /// A chain serving `scaledBalanceOf` / `getPreviousIndex` on the fixture
    /// aToken with the given answers.
    fn position_chain(balance: Answer, last_index: Answer) -> ScriptedChain {
        ScriptedChain::new()
            .answer(a_token(), sel("scaledBalanceOf(address)"), balance)
            .answer(a_token(), sel("getPreviousIndex(address)"), last_index)
    }

    /// The verification-evidence refusal a `RunError` carries (the payload is
    /// boxed so `RunError` stays a small `Err`).
    fn evidence_refusal(error: &RunError) -> Option<&VerificationEvidenceError> {
        match error {
            RunError::VerificationEvidence(inner) => Some(inner),
            _ => None,
        }
    }

    /// Acquire the fixture market's position truth at the scripted chain's exact
    /// head block.
    #[expect(clippy::result_large_err)]
    fn acquire(chain: &ScriptedChain, conn: &Connection) -> Result<Vec<PositionTruth>, RunError> {
        let runtime = degenbot_core::runtime::get_runtime();
        let provider = runtime.block_on(chain.provider());
        runtime.block_on(async {
            let anchor = resolve_anchor_at_for_chain(&provider, 1, HEAD_NUMBER)
                .await
                .expect("the scripted chain serves its head header");
            let positions =
                load_verification_positions(conn, 1, None).expect("the seeded position row loads");
            acquire_position_truth(&BlockReads::at(&provider, anchor), &positions).await
        })
    }

    /// A position whose DB row expects zero PLUS a reverted read is an
    /// acquisition refusal, never a green comparison: the verifier has no
    /// evidence that the position is zero.
    #[test]
    fn a_reverted_read_for_an_expected_zero_position_refuses_the_acquisition() {
        let db = seed_with_position(
            USER_ADDRESS,
            A_TOKEN_ADDRESS,
            "0",
            Some("1000000000000000000000000000"),
        );
        let conn = db.lock();
        let chain = position_chain(Answer::Revert, Answer::Return(word(27)));

        let result = acquire(&chain, &conn);

        assert!(
            matches!(
                result.as_ref().err().and_then(evidence_refusal),
                Some(VerificationEvidenceError::Position {
                    field: "scaledBalanceOf",
                    evidence: ReadEvidence::Reverted(_),
                    ..
                })
            ),
            "a reverted balance read is evidence that refuses the acquisition instead of reading zero, got {result:?}"
        );
    }

    /// A short (or empty) return is malformed evidence: the payload does not
    /// carry the word the verifier asked for, so it is not a zero balance.
    #[test]
    fn a_short_read_refuses_the_acquisition_instead_of_reading_zero() {
        let db = seed_with_position(
            USER_ADDRESS,
            A_TOKEN_ADDRESS,
            "0",
            Some("1000000000000000000000000000"),
        );
        let conn = db.lock();
        let chain = position_chain(Answer::Return(Bytes::new()), Answer::Return(word(27)));

        let result = acquire(&chain, &conn);

        assert!(
            matches!(
                result.as_ref().err().and_then(evidence_refusal),
                Some(VerificationEvidenceError::Position {
                    evidence: ReadEvidence::Malformed {
                        expected: "uint256 word",
                        ..
                    },
                    ..
                })
            ),
            "an empty return is malformed evidence, not a zero balance, got {result:?}"
        );
    }

    /// A tracked token with no code at the verification anchor is refused:
    /// there is no state to compare against.
    #[test]
    fn a_tracked_token_with_no_code_refuses_the_acquisition() {
        let db = seed_with_position(
            USER_ADDRESS,
            A_TOKEN_ADDRESS,
            "0",
            Some("1000000000000000000000000000"),
        );
        let conn = db.lock();
        let chain =
            position_chain(Answer::Return(word(0)), Answer::Return(word(27))).no_code(a_token());

        let result = acquire(&chain, &conn);

        assert!(
            matches!(
                result.as_ref().err().and_then(evidence_refusal),
                Some(VerificationEvidenceError::Position {
                    evidence: ReadEvidence::NoCode { .. },
                    ..
                })
            ),
            "a code-less tracked token must refuse the acquisition, got {result:?}"
        );
    }

    /// The code presence is read once per distinct token, not once per position:
    /// the verification's read budget stays the batch plus one code read per
    /// token.
    #[test]
    fn the_code_presence_is_read_once_per_distinct_token() {
        let db = seed_with_position(
            USER_ADDRESS,
            A_TOKEN_ADDRESS,
            "123456789",
            Some("1000000000000000000000000000"),
        );
        let conn = db.lock();
        conn.execute(
            "INSERT INTO aave_v3_users (id, market_id, address, e_mode, gho_discount, isolation_mode_debt) VALUES (2, 1, '0x2222222222222222222222222222222222222222', 0, 0, '0')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO aave_v3_collateral_positions (id, user_id, asset_id, balance, last_index) VALUES (2, 2, 1, '42', '1000000000000000000000000000')",
            [],
        )
        .unwrap();
        let chain = position_chain(Answer::Return(word(42)), Answer::Return(word(27)));

        let truth = acquire(&chain, &conn).expect("the scripted answers carry the words");
        assert_eq!(truth.len(), 2);

        let code_reads = chain
            .issued()
            .iter()
            .filter(|issued| issued.method == "eth_getCode")
            .count();
        assert_eq!(
            code_reads, 1,
            "one anchor answers for both positions on the token"
        );
    }

    /// Seed the GHO substrate one market's discount check reads.
    fn seed_gho_substrate(conn: &Connection, v_token_revision: i64) {
        conn.execute_batch(
            "INSERT INTO aave_v3_markets (id, chain_id, name, active, last_update_block) VALUES (1, 1, 'mainnet', 1, 100);
             INSERT INTO erc20_tokens (id, chain, address) VALUES (1, 1, '0x40d16fc0246ad3160ccc09b8d0d3a2cd28ae6c2f');
             INSERT INTO erc20_tokens (id, chain, address) VALUES (5, 1, '0x7b95ec873268a6bFC6427e7a28e396Db9D0ebc65');
             INSERT INTO erc20_tokens (id, chain, address) VALUES (6, 1, '0x0000000000000000000000000000000000000056');
             INSERT INTO aave_gho_tokens (id, token_id, v_token_id) VALUES (1, 1, 5);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO aave_v3_assets (id, market_id, underlying_asset_id, a_token_id, a_token_revision, v_token_id, v_token_revision, liquidity_index, liquidity_rate, borrow_index, borrow_rate) VALUES (2, 1, 1, 6, 1, 5, ?1, '0', '0', '0', '0')",
            rusqlite::params![v_token_revision],
        )
        .unwrap();
    }

    /// The revision-deprecated GHO getter exclusion stays: a market whose GHO
    /// vToken revision retired `getDiscountPercent` reads no discount at all.
    #[test]
    fn a_deprecated_discount_revision_skips_the_getter() {
        let (db, _state) = degenbot_db::fixture::FixtureDb::open_in_memory_for_writes().unwrap();
        let conn = db.lock();
        seed_gho_substrate(
            &conn,
            crate::updater::revision::RevisionChange::GhoDiscountRetirement
                .introduced_at()
                .into(),
        );

        assert_eq!(
            gho_discount_target(&*conn, 1, 1).unwrap(),
            None,
            "the retiring revision retired the getter"
        );

        conn.execute(
            "UPDATE aave_v3_assets SET v_token_revision = 3 WHERE id = 2",
            [],
        )
        .unwrap();
        assert!(
            gho_discount_target(&*conn, 1, 1).unwrap().is_some(),
            "a live discount revision still reads the getter"
        );
    }

    /// A transport fault aborts the acquisition with its own classification: it
    /// is not evidence about positions.
    #[test]
    fn a_transport_fault_aborts_the_acquisition_with_its_cause() {
        let db = seed_with_position(
            USER_ADDRESS,
            A_TOKEN_ADDRESS,
            "0",
            Some("1000000000000000000000000000"),
        );
        let conn = db.lock();
        let chain = position_chain(
            Answer::Refuse {
                code: -32_603,
                message: "the node stopped answering".into(),
            },
            Answer::Return(word(27)),
        );

        let result = acquire(&chain, &conn);

        assert!(
            matches!(
                result,
                Err(RunError::ExactRead(
                    degenbot_rpc::chain_evidence::ExactReadError::Failed {
                        cause: degenbot_core::errors::ProviderError::RpcError { code: -32_603, .. },
                        ..
                    }
                ))
            ),
            "a transport fault keeps its provider classification, got {result:?}"
        );
    }

    /// Every position read names the verification anchor: one `{blockHash,
    /// requireCanonical: true}` pin across the whole batch.
    #[test]
    fn every_position_read_names_the_verification_anchor() {
        let db = seed_with_position(
            USER_ADDRESS,
            A_TOKEN_ADDRESS,
            "123456789",
            Some("1000000000000000000000000000"),
        );
        let conn = db.lock();
        let chain = position_chain(Answer::Return(word(123)), Answer::Return(word(27)));

        let truth = acquire(&chain, &conn).expect("the scripted answers carry the words");

        assert_eq!(truth.len(), 1);
        assert_eq!(truth[0].balance, U256::from(123u64));
        let pin = serde_json::json!({
            "blockHash": format!("{HEAD_HASH}"),
            "requireCanonical": true,
        });
        let reads = chain.reads();
        assert!(!reads.is_empty());
        for read in reads {
            assert_eq!(
                read.block_id(),
                Some(&pin),
                "{} did not name the verification anchor",
                read.method
            );
        }
    }

    /// Seed one collateral position for `(user_id, asset_id)` with the given
    /// balance + `last_index` on the full fixture schema (the same embedded DDL
    /// production runs).
    fn seed_with_position(
        user_address: &str,
        a_token_address: &str,
        balance: &str,
        last_index: Option<&str>,
    ) -> degenbot_db::fixture::FixtureDb {
        let (db, _state) = degenbot_db::fixture::FixtureDb::open_in_memory_for_writes().unwrap();
        let conn = db.lock();
        conn.execute(
            "INSERT INTO aave_v3_markets (id, chain_id, name, active, last_update_block) VALUES (1, 1, 'mainnet', 1, 100)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO aave_v3_users (id, market_id, address, e_mode, gho_discount, isolation_mode_debt) VALUES (1, 1, ?1, 0, 0, '0')",
            [user_address],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO erc20_tokens (id, chain, address) VALUES (1, 1, ?1)",
            [a_token_address],
        )
        .unwrap();
        // asset 1: underlying_asset_id=2, a_token_id=1 (the verify JOINs on
        // `a_token_id` → the erc20 row inserted above), v_token_id=2 (present
        // for parity with the full schema; the collateral verify never reads
        // it).
        conn.execute(
            "INSERT INTO erc20_tokens (id, chain, address) VALUES (2, 1, '0x0000000000000000000000000000000000000002')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO aave_v3_assets (id, market_id, underlying_asset_id, a_token_id, a_token_revision, v_token_id, v_token_revision, liquidity_index, liquidity_rate, borrow_index, borrow_rate) VALUES (1, 1, 2, 1, 1, 2, 1, '1000000000000000000000000000', '0', '1000000000000000000000000000', '0')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO aave_v3_collateral_positions (id, user_id, asset_id, balance, last_index) VALUES (1, 1, 1, ?1, ?2)",
            rusqlite::params![balance, last_index],
        )
        .unwrap();
        drop(conn);
        db
    }

    /// `load_position_rows` returns the seeded collateral row joined to the
    /// aToken address (no user-address filter).
    #[test]
    fn load_position_rows_returns_collateral_position_joined_to_atoken() {
        let db = seed_with_position(
            "0x1111111111111111111111111111111111111111",
            "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "123456789",
            Some("1000000000000000000000000000"),
        );
        let conn = db.lock();
        let rows = load_position_rows(&*conn, 1, PositionKind::Collateral, None).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].position_id, 1);
        assert_eq!(rows[0].balance, U256::from(123_456_789_u64));
        assert_eq!(
            rows[0].last_index,
            Some(U256::from(10u64).pow(U256::from(27u64)))
        );
        let token_addr: Address = "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
            .parse()
            .unwrap();
        assert_eq!(rows[0].token_address, token_addr);
    }

    /// A dead transport aborts the verification with the provider's own error:
    /// it must never read every position as zero and report that the DB
    /// disagrees with chain on every stored row.
    #[test]
    fn dead_transport_aborts_verification_instead_of_fabricating_divergences() {
        let db = seed_with_position(
            "0x1111111111111111111111111111111111111111",
            "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "123456789",
            Some("1000000000000000000000000000"),
        );
        let conn = db.lock();
        // A recorded chain with no recorded calls: every eth_call misses, which
        // the provider surfaces as a non-revert RPC error.
        let json = serde_json::json!({
            "chain_id": 1,
            "block_number": 100,
            "timestamp": 0,
            "calls": {},
            "code": {}
        });
        let provider = degenbot_rpc::offline::OfflineProvider::from_json_str(&json.to_string())
            .unwrap()
            .as_alloy_provider();

        let positions = load_verification_positions(&*conn, 1, None).expect("the seeded row loads");
        let result = degenbot_core::runtime::get_runtime()
            .block_on(acquire_position_truth_at(&provider, 1, 100, &positions));

        // The terminal anchor resolves BEFORE any gate read, so a dead
        // transport aborts here — still an abort, never a fabricated fan of
        // zero-divergence rows.
        assert!(
            matches!(
                result,
                Err(RunError::TerminalAnchor(_) | RunError::Provider(_))
            ),
            "an outage must abort verification instead of fabricating divergences, got {result:?}"
        );
    }

    /// A stored row whose columns don't parse refuses the whole load. Skipping
    /// it would verify a position set the DB does not hold and report the
    /// dropped position as green.
    #[test]
    fn load_position_rows_refuses_an_unparseable_row_naming_it() {
        let db = seed_with_position(
            "0x1111111111111111111111111111111111111111",
            "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "1234x56789",
            Some("1000000000000000000000000000"),
        );
        let conn = db.lock();
        let err = load_position_rows(&*conn, 1, PositionKind::Collateral, None)
            .expect_err("an unparseable balance must refuse the load, not drop the row");
        let DbError::Decode(message) = &err else {
            panic!("expected a typed decode error, got {err:?}");
        };
        for named in [
            "aave_v3_collateral_positions",
            "id=1",
            "balance",
            "1234x56789",
        ] {
            assert!(
                message.contains(named),
                "the refusal names {named}: {message}"
            );
        }

        conn.execute(
            "UPDATE aave_v3_collateral_positions SET balance = '42', last_index = 'not-an-index' WHERE id = 1",
            [],
        )
        .unwrap();
        let err = load_position_rows(&*conn, 1, PositionKind::Collateral, None)
            .expect_err("an unparseable last_index must refuse the load too");
        let DbError::Decode(message) = &err else {
            panic!("expected a typed decode error, got {err:?}");
        };
        assert!(
            message.contains("last_index") && message.contains("not-an-index"),
            "the refusal names the column and the stored value: {message}"
        );
    }

    /// The user-address filter narrows the loaded rows to the specified set.
    #[test]
    fn load_position_rows_filters_by_user_addresses() {
        let db = seed_with_position(
            "0x1111111111111111111111111111111111111111",
            "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "123456789",
            Some("1000000000000000000000000000"),
        );
        let conn = db.lock();
        // Add a second user with a different collateral position.
        conn.execute(
            "INSERT INTO aave_v3_users (id, market_id, address, e_mode, gho_discount, isolation_mode_debt) VALUES (2, 1, '0x2222222222222222222222222222222222222222', 0, 0, '0')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO aave_v3_collateral_positions (id, user_id, asset_id, balance, last_index) VALUES (2, 2, 1, '42', '1000000000000000000000000000')",
            [],
        )
        .unwrap();
        let wanted = [Address::repeat_byte(0x22)];
        let rows = load_position_rows(&*conn, 1, PositionKind::Collateral, Some(&wanted)).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].position_id, 2);
        assert_eq!(rows[0].balance, U256::from(42u64));
    }

    /// `parse_u256` tolerates both decimal + `0x…` prefixed hex strings (the
    /// DB stores U256 as decimal TEXT, but the underlying helpers sometimes
    /// emit hex).
    #[test]
    fn parse_u256_supports_decimal_and_hex() {
        assert_eq!(parse_u256("42").unwrap(), U256::from(42u64));
        assert_eq!(parse_u256("0x2a").unwrap(), U256::from(42u64));
        assert_eq!(parse_u256("0X2A").unwrap(), U256::from(42u64));
        assert!(parse_u256("not a number").is_err());
    }

    /// `build_call_data` packs `selector(4) + address(32, left-padded)`.
    #[test]
    fn build_call_data_packs_selector_and_address() {
        let user: Address = "0x1111111111111111111111111111111111111111"
            .parse()
            .unwrap();
        let data = build_call_data(SCALED_BALANCE_OF_SELECTOR, user);
        // Selector prefix.
        assert_eq!(&data[0..4], &SCALED_BALANCE_OF_SELECTOR);
        // 12 zero bytes + 20 user bytes.
        assert!(data[4..16].iter().all(|b| *b == 0));
        assert_eq!(&data[16..36], user.as_slice());
        // 36 bytes total.
        assert_eq!(data.len(), 36);
    }

    /// Decode is delegated to the home (`degenbot_rpc::abi::decode_uint256`);
    /// the home carries the independent-oracle test. Kept below: the
    /// calldata-encode test for `scaledBalanceOf(address)` /
    /// `getPreviousIndex(address)`.

    // ── verification-policy predicates ─────────────────────────────────

    #[test]
    fn interval_verify_none_interval_never_fires() {
        assert!(!should_run_full_verify_at_interval(1, 999, None));
        assert!(!should_run_full_verify_at_interval(1, 1_000_000, None));
    }

    /// An interval the policy can state — the type itself refuses zero.
    fn interval(blocks: u64) -> Option<NonZeroU64> {
        NonZeroU64::new(blocks)
    }

    #[test]
    fn interval_verify_exact_multiple_lands() {
        assert!(should_run_full_verify_at_interval(
            1,
            1_000_000,
            interval(1_000_000)
        ));
        assert!(should_run_full_verify_at_interval(
            990_001,
            1_000_000,
            interval(1_000_000)
        ));
    }

    #[test]
    fn interval_verify_chunk_crosses_multiple() {
        assert!(should_run_full_verify_at_interval(
            999_999,
            1_000_001,
            interval(1_000_000)
        ));
        assert!(should_run_full_verify_at_interval(
            500_000,
            1_500_000,
            interval(1_000_000)
        ));
    }

    #[test]
    fn interval_verify_sub_interval_no_fire() {
        assert!(!should_run_full_verify_at_interval(
            1,
            999_999,
            interval(1_000_000)
        ));
        assert!(!should_run_full_verify_at_interval(
            100,
            200,
            interval(1_000_000)
        ));
        assert!(!should_run_full_verify_at_interval(
            1,
            5_000,
            interval(1_000_000)
        ));
    }

    #[test]
    fn interval_verify_n_one_fires_every_chunk() {
        assert!(should_run_full_verify_at_interval(1, 1, interval(1)));
        assert!(should_run_full_verify_at_interval(100, 200, interval(1)));
    }

    #[test]
    fn interval_verify_chunk_end_zero_does_not_fire() {
        assert!(!should_run_full_verify_at_interval(
            0,
            0,
            interval(1_000_000)
        ));
        assert!(!should_run_full_verify_at_interval(
            1,
            0,
            interval(1_000_000)
        ));
    }

    #[test]
    fn is_final_chunk_true_when_last_block_reached() {
        assert!(is_final_chunk(1_000_000, 1_000_000, false));
        assert!(is_final_chunk(1_000_005, 1_000_000, false));
    }

    #[test]
    fn is_final_chunk_true_when_max_chunks_hit() {
        assert!(is_final_chunk(50_000, 1_000_000, true));
    }

    #[test]
    fn is_final_chunk_false_mid_run() {
        assert!(!is_final_chunk(10_000, 1_000_000, false));
        assert!(!is_final_chunk(990_000, 1_000_000, false));
    }

    /// The seed on the full fixture schema (which includes `aave_gho_tokens`).
    fn seed_with_position_and_gho_row(
        user_address: &str,
        a_token_address: &str,
        balance: &str,
        last_index: Option<&str>,
    ) -> degenbot_db::fixture::FixtureDb {
        seed_with_position(user_address, a_token_address, balance, last_index)
    }

    /// The comparison phase is the only part of a verification-enabled chunk
    /// that runs inside the write transaction: it must be pure. A matching
    /// truth produces no divergence and, critically, no provider round trip.
    #[test]
    fn compare_verification_truth_is_rpc_free_and_accepts_matching_truth() {
        let db = seed_with_position_and_gho_row(
            "0x1111111111111111111111111111111111111111",
            "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "123456789",
            Some("1000000000000000000000000000"),
        );
        let conn = db.lock();
        let truth = VerificationTruth {
            positions: vec![PositionTruth {
                kind: PositionKind::Collateral,
                position_id: 1,
                balance: U256::from(123_456_789_u64),
                last_index: U256::from(10u64).pow(U256::from(27u64)),
            }],
            ..VerificationTruth::default()
        };

        let rows = load_verification_truth_rows(&*conn, 1, 1, None).unwrap();
        let before = degenbot_rpc::provider::rpc_round_trips();
        let divergences = compare_verification_truth(&rows, &truth, 100);
        let after = degenbot_rpc::provider::rpc_round_trips();

        assert!(
            divergences.is_empty(),
            "the chain truth agrees with the row: {divergences:?}"
        );
        assert_eq!(
            after, before,
            "the comparison phase must issue no provider round trip - it runs inside the \
             chunk's write transaction"
        );
    }

    /// A stored holder row whose chain truth was not acquired is a divergence
    /// in BOTH joins — asymmetry with the stored-row-missing direction would
    /// let a broken acquisition report green.
    #[test]
    fn a_missing_holder_truth_is_a_divergence_in_both_joins() {
        let rows = VerificationTruthRows {
            positions: Vec::new(),
            stk_aave_token: Some(Address::repeat_byte(0xaa)),
            stk_aave_rows: vec![StkAaveRow {
                user_id: 7,
                user_address: Address::repeat_byte(0x11),
                expected: U256::from(123u64),
            }],
            gho_target: Some((3, Address::repeat_byte(0xbb))),
            gho_rows: vec![GhoDiscountRow {
                user_id: 9,
                user_address: Address::repeat_byte(0x22),
                expected: 250,
            }],
        };
        let divergences = compare_verification_truth(&rows, &VerificationTruth::default(), 100);
        assert_eq!(
            divergences.len(),
            2,
            "each stored holder row with no acquired truth reports: {divergences:?}"
        );
        let VerificationDivergence::StkAaveTruthMissing {
            user_id,
            expected,
            token_address,
            ..
        } = &divergences[0]
        else {
            panic!("expected an stkAAVE truth-missing divergence: {divergences:?}");
        };
        assert_eq!(
            (*user_id, *expected, *token_address),
            (7, U256::from(123u64), Address::repeat_byte(0xaa))
        );
        let VerificationDivergence::GhoDiscountTruthMissing {
            user_id,
            expected,
            token_address,
            ..
        } = &divergences[1]
        else {
            panic!("expected a GHO truth-missing divergence: {divergences:?}");
        };
        assert_eq!(
            (*user_id, *expected, *token_address),
            (9, 250, Address::repeat_byte(0xbb))
        );
    }

    /// A disagreement between the acquired truth and the (uncommitted) row is
    /// the divergence the gate rolls the chunk back on, and it is still
    /// detected with no provider access at all.
    #[test]
    fn compare_verification_truth_names_a_mismatch_without_a_provider_round_trip() {
        let db = seed_with_position_and_gho_row(
            "0x1111111111111111111111111111111111111111",
            "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "123456789",
            Some("1000000000000000000000000000"),
        );
        let conn = db.lock();
        let truth = VerificationTruth {
            positions: vec![PositionTruth {
                kind: PositionKind::Collateral,
                position_id: 1,
                balance: U256::from(1u64),
                last_index: U256::from(10u64).pow(U256::from(27u64)),
            }],
            ..VerificationTruth::default()
        };

        let rows = load_verification_truth_rows(&*conn, 1, 1, None).unwrap();
        let before = degenbot_rpc::provider::rpc_round_trips();
        let divergences = compare_verification_truth(&rows, &truth, 100);
        let after = degenbot_rpc::provider::rpc_round_trips();

        assert_eq!(
            after, before,
            "no provider round trip in the comparison phase"
        );
        assert_eq!(
            divergences.len(),
            1,
            "one balance divergence: {divergences:?}"
        );
        let VerificationDivergence::ScaledToken(divergence) = &divergences[0] else {
            panic!("expected a scaled-token divergence");
        };
        assert_eq!(divergence.position_id, 1);
        assert_eq!(divergence.expected, U256::from(123_456_789_u64));
        assert_eq!(divergence.actual, U256::from(1u64));
    }

    /// The public verification path holds no guard across a chain read: this
    /// mirrors the shell's orchestration — one locked window loads the rows,
    /// the guard is dropped, the acquisition parks on a stalled provider, and
    /// an unrelated database operation takes the guard at that exact moment.
    /// Both public acquisitions are covered: the per-chunk position truth and
    /// the market-wide verification truth.
    #[test]
    fn a_stalled_verification_acquisition_does_not_block_the_database() {
        use crate::updater::test_chain::{ScriptedChain, HEAD_NUMBER};
        use degenbot_db::fixture::FixtureDb;
        use std::future::Future;
        use std::path::Path;
        use std::task::{Context, Poll, Waker};

        let (db, _state) = FixtureDb::open_for_writes(Path::new(":memory:")).unwrap();
        {
            let conn = db.lock();
            conn.execute(
                "INSERT INTO aave_v3_markets (id, chain_id, name, active, last_update_block) \
                 VALUES (1, 1, 'm', 1, ?1)",
                [i64::try_from(HEAD_NUMBER).unwrap() - 1],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO erc20_tokens (id, chain, address) VALUES (1, 1, ?1), (2, 1, ?2), (3, 1, ?3)",
                rusqlite::params![
                    degenbot_core::address_utils::address_to_checksum_string(&Address::repeat_byte(0x31)),
                    degenbot_core::address_utils::address_to_checksum_string(&Address::repeat_byte(0x32)),
                    degenbot_core::address_utils::address_to_checksum_string(&Address::repeat_byte(0x33)),
                ],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO aave_v3_assets \
                    (id, market_id, underlying_asset_id, a_token_id, a_token_revision, \
                     v_token_id, v_token_revision, liquidity_index, liquidity_rate, \
                     borrow_index, borrow_rate) \
                 VALUES (1, 1, 1, 2, 1, 3, 1, '0', '0', '1', '0')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO aave_v3_users (id, market_id, address, e_mode, gho_discount, isolation_mode_debt) \
                 VALUES (1, 1, ?1, 0, 0, '0')",
                [degenbot_core::address_utils::address_to_checksum_string(&Address::repeat_byte(0x41))],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO aave_v3_collateral_positions (id, user_id, asset_id, balance, last_index) \
                 VALUES (1, 1, 1, '1000', NULL)",
                [],
            )
            .unwrap();
        }

        let positions = {
            let conn = db.lock();
            load_verification_positions(&*conn, 1, None).unwrap()
        };
        assert_eq!(
            positions.len(),
            1,
            "the locked window loads the tracked row"
        );
        let rows = {
            let conn = db.lock();
            load_verification_truth_rows(&*conn, 1, 1, None).unwrap()
        };

        let chain = ScriptedChain::new().stall_calls();
        let provider = degenbot_core::runtime::get_runtime().block_on(chain.provider());
        degenbot_core::runtime::get_runtime().block_on(async {
            let waker = Waker::noop();
            let mut cx = Context::from_waker(waker);
            let mut acquired = Box::pin(acquire_position_truth_at(
                &provider,
                1,
                HEAD_NUMBER,
                &positions,
            ));
            match acquired.as_mut().poll(&mut cx) {
                Poll::Pending => {}
                Poll::Ready(outcome) => panic!("the acquisition completed: {outcome:?}"),
            }
            assert!(
                db.try_lock().is_some(),
                "the position-truth acquisition parked on the chain with no guard held"
            );
            drop(acquired);
            let mut verified = Box::pin(acquire_verification_truth_at(
                &provider,
                1,
                HEAD_NUMBER,
                &rows,
            ));
            match verified.as_mut().poll(&mut cx) {
                Poll::Pending => {}
                Poll::Ready(outcome) => panic!("the acquisition completed: {outcome:?}"),
            }
            assert!(
                db.try_lock().is_some(),
                "the verification-truth acquisition parked on the chain with no guard held"
            );
        });
    }
}
