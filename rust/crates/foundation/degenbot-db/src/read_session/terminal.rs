//! The committed terminal cursor: the range-end position a read certifies.
//!
//! A `ProjectionCursor`'s own position is the last journaled *event*, and a
//! range can end after that event: a trailing empty run of blocks journals
//! nothing, yet the committed state covers them. Certifying the event position
//! would name a block the projection never finished, so the terminal height and
//! hash come from the run registry's mirror (`RunRecord::cursor`, `cursor_hash`,
//! `cursor_origin`).
//!
//! The legacy row is the cross-check, not the authority: its `range_end_block`
//! must equal the registry height, so a mirror that disagrees with the legacy
//! row fails closed instead of certifying a height only one side names.

use alloy::primitives::B256;

use crate::projection::{ProjectionCursor, ProjectionError};
use crate::sync::lifecycle::CursorOrigin;
use crate::sync::registry::RunRecord;

/// The committed terminal cursor of one scope: the range-end height, the hash
/// at that height, and the completeness claim the record carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct TerminalCursor {
    height: u64,
    hash: B256,
    origin: Option<CursorOrigin>,
}

impl TerminalCursor {
    /// The committed range-end height.
    pub(super) const fn height(self) -> u64 {
        self.height
    }

    /// The block hash at the range-end height.
    pub(super) const fn hash(self) -> B256 {
        self.hash
    }

    /// The completeness claim the record carries, when it carries one.
    pub(super) const fn origin(self) -> Option<CursorOrigin> {
        self.origin
    }
}

/// The committed terminal cursor of `record`, cross-checked against the legacy
/// `aave_v3_projection_cursors` row.
///
/// `Ok(None)` when either side stores nothing, which a read door refuses as
/// `MissingCursor`.
///
/// # Errors
///
/// [`ProjectionError::Decode`] when the two sides disagree, or when a stored
/// value is not an exact position: a negative height, a hash that is not 32
/// bytes of hex, or the zero hash.
pub(super) fn read_terminal_cursor(
    record: &RunRecord,
    legacy: Option<ProjectionCursor>,
) -> Result<Option<TerminalCursor>, ProjectionError> {
    let (Some(cursor), Some(hash)) = (record.cursor, record.cursor_hash.as_deref()) else {
        return Ok(None);
    };
    let Some(legacy) = legacy else {
        return Ok(None);
    };
    let height = u64::try_from(cursor).map_err(|_| {
        ProjectionError::Decode(format!(
            "the registry cursor {cursor} is not a block height"
        ))
    })?;
    if legacy.range_end_block != height {
        return Err(ProjectionError::Decode(format!(
            "the registry cursor {height} disagrees with the legacy range end {}",
            legacy.range_end_block
        )));
    }
    Ok(Some(TerminalCursor {
        height,
        hash: decode_hash(hash)?,
        origin: record.cursor_origin,
    }))
}

fn decode_hash(value: &str) -> Result<B256, ProjectionError> {
    let bytes = alloy::hex::decode(value).map_err(|error| {
        ProjectionError::Decode(format!("the registry cursor hash {value:?}: {error}"))
    })?;
    if bytes.len() != 32 {
        return Err(ProjectionError::Decode(format!(
            "the registry cursor hash {value:?} is not a block hash"
        )));
    }
    let hash = B256::from_slice(&bytes);
    if hash.is_zero() {
        return Err(ProjectionError::Decode(format!(
            "the registry cursor hash {value:?} names no block"
        )));
    }
    Ok(hash)
}
