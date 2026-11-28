//! The coherent Aave cursor peek: phase one of a finalized proof.

use crate::projection::read_projection_cursor_on_conn;
use crate::read_session::error::{ReadError, Refusal};
use crate::read_session::terminal::read_terminal_cursor;
use crate::read_session::{Observe, ReadSession};
use crate::sync::identity::ProjectionFamily;
use crate::sync::lifecycle::CursorOrigin;

/// The scope's committed terminal cursor position as phase one of a finalized
/// proof reports it to the observation provider: the range-end height and the
/// completeness claim, never the stored hash.
///
/// The hash is withheld deliberately: the provider is asked to certify the
/// canonical hash *at this height*, and handing it the stored one would let it
/// echo the state the read layer is trying to verify. The height is the
/// committed range end, not the last journaled event, so a range that ends after
/// its last event is peeked at the block the projection actually finished. Only
/// a coherent peek inside a read transaction can mint one, so the height and
/// origin a proof later requires were read from one snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CursorPeek {
    height: u64,
    origin: Option<CursorOrigin>,
}

impl CursorPeek {
    pub(super) const fn new(height: u64, origin: Option<CursorOrigin>) -> Self {
        Self { height, origin }
    }

    /// The committed range-end height.
    #[must_use]
    pub const fn height(self) -> u64 {
        self.height
    }

    /// The completeness claim the scope's current record carries, when it
    /// carries one.
    #[must_use]
    pub const fn origin(self) -> Option<CursorOrigin> {
        self.origin
    }
}

impl ReadSession<'_, Observe> {
    /// The coherent Aave cursor peek this transaction reads: the committed
    /// terminal cursor, cross-checked against the scope's current record.
    ///
    /// # Errors
    ///
    /// [`ReadError::Sync`] when the registry read or the fence probe fails,
    /// [`ReadError::Refused`] when the scope is not an Aave market
    /// ([`Refusal::UnsupportedFamily`]), has no status
    /// ([`Refusal::NoStatus`]), or stores no terminal cursor
    /// ([`Refusal::MissingCursor`]), and [`ReadError::Projection`] when the
    /// mirror and the legacy row disagree or store no exact position.
    pub fn cursor_peek(&self) -> Result<CursorPeek, ReadError> {
        let status = self.sync()?;
        let family = self.scope().family();
        let ProjectionFamily::AaveMarket(market_id) = family else {
            return Err(ReadError::refused(
                self.scope(),
                status,
                Refusal::UnsupportedFamily { family },
            ));
        };
        let Some(record) = status.record() else {
            return Err(ReadError::refused(self.scope(), status, Refusal::NoStatus));
        };
        let legacy = read_projection_cursor_on_conn(&self.transaction, market_id)?;
        let Some(terminal) = read_terminal_cursor(record, legacy)? else {
            return Err(ReadError::refused(
                self.scope(),
                status,
                Refusal::MissingCursor,
            ));
        };
        Ok(CursorPeek::new(terminal.height(), terminal.origin()))
    }
}
