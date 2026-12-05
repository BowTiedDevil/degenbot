//! The cursor proof every continuous write window runs before it writes: the
//! authoritative market row and the exact branch cursor, read and compared under
//! the caller's open transaction.
//!
//! A chunk extends the branch it was built on and a recovery restores the branch
//! it was planned against, but both ask the same question of the same two rows —
//! is this market still exactly this branch — so both ask it here. A caller
//! reconciles its held fence first and proves its run registry mirror after; this
//! module owns only the row comparison those two phases share.

use rusqlite::Connection;

use crate::sync::continuous::catch_up::read_market_cursor;
use crate::sync::continuous::span::read_branch_cursor;
use crate::sync::continuous::BranchCursor;
use crate::sync::error::{ChunkRefusal, CursorClaim, SyncError};
use crate::sync::identity::ProjectionId;
use crate::sync::lifecycle::CursorOrigin;
use crate::sync::MarketCursor;

/// The two claims a refusal names: what the authoritative market row was expected
/// to state, and what the run registry mirror was expected to state.
pub(super) struct CursorProof<'a> {
    /// The claim the market row must still state.
    pub(super) market: &'a CursorClaim,
    /// The claim the registry mirror must still state.
    pub(super) mirror: &'a CursorClaim,
}

/// Prove the market row and the branch cursor are exactly `expected`.
pub(super) fn prove_branch(
    transaction: &Connection,
    projection: &ProjectionId,
    market_id: i64,
    expected: BranchCursor,
    claims: &CursorProof<'_>,
) -> Result<(), SyncError> {
    let market = read_market_cursor(transaction, projection, market_id)?;
    if !states(&market, expected) {
        return Err(SyncError::cursor_moved(
            &projection.key(),
            claims.market.clone(),
            market.claim(),
        ));
    }
    let branch = read_branch_cursor(transaction, market_id)?.ok_or_else(|| SyncError::Refused {
        projection: projection.key(),
        refusal: ChunkRefusal::BranchMissing,
    })?;
    if branch != expected {
        return Err(SyncError::cursor_moved(
            &projection.key(),
            claims.mirror.clone(),
            branch.claim(),
        ));
    }
    Ok(())
}

/// Whether `market` is exactly `branch`, claimed under the continuous origin:
/// the state a committed chunk advances from and a recovery restores.
fn states(market: &MarketCursor, branch: BranchCursor) -> bool {
    market.origin() == CursorOrigin::Continuous
        && market.height() == Some(branch.height())
        && market.hash() == Some(branch.hash())
}
