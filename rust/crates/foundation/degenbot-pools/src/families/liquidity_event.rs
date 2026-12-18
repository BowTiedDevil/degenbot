//! Trait for buffered liquidity events that support expiry by block number.

/// Trait for buffered liquidity events that support expiry by block number.
pub trait LiquidityEvent {
    /// The block number at which this event occurred.
    fn block_number(&self) -> u64;
}
