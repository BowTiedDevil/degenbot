//! Data-provider seam for Curve `StableSwap` / Crypto pools.
//!
//! Curve pools need **off-chain, per-block on-chain state** that is NOT
//! event-log-decodable (or is impractically expensive to decode): block
//! timestamp, per-token balances/total-supply of underlying tokens, lending
//! rates, the crypto-pool `D`/`gamma`/`price_scale`, `admin_balances`,
//! `redemption_price`, and the virtual-price cache (base + current). The
//! Python companion fetches these via a `CurveDataProvider` that does RPC
//! `eth_call`/`eth_block` lookups.
//!
//! The pyo3-free trait is stored on `PoolState` as
//! `Option<Arc<dyn CurveDataProvider>>`; the binding's `PyCurveDataProvider`
//! adapter implements it, keeping the seam crate-clean (no pyo3 in core, no
//! debt across the crate boundary).
//!
//! Mirrors [`crate::sim::rate_provider::BalancerRateProvider`] and
//! [`crate::sim::tick_fetch::TickWordSource`]: `Send + Sync` so it can live
//! behind `Option<Arc<dyn …>>` on a `PoolState`, with the Py adapter
//! re-entering via `Python::attach`. Caching stays in the adapter / the
//! Python `PerBlockCache` (the trait is the *read* interface).
//!
//! ## Why this trait lives in `degenbot-pools` (not the bot)
//!
//! `CurvePoolState` holds an `Option<Arc<dyn CurveDataProvider>>` field — so
//! the trait type must be visible to this crate. Following the `std::io::Read`
//! precedent (defining an interface pulls no I/O), the trait *definition* +
//! its value-only error type live here, while the RPC *implementations* (and
//! the `PyCurveDataProvider` `PyO3` adapter) live in `degenbot-bot` /
//! `degenbot-python`.

use alloy::primitives::{Address, U256};

/// Why a [`CurveDataProvider`] read failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CurveDataProviderError {
    /// The underlying fetch (RPC `eth_call` / `eth_block`) failed.
    FetchFailed,
    /// The returned value's length was wrong (e.g. `lending_rates` /
    /// `price_scale` / `admin_balances` must match the pool's coin count).
    LengthMismatch,
    /// The requested block/value is outside the provider's supported range
    /// (e.g. a future block, or a method unsupported by this pool family —
    /// `D`/`gamma`/`price_scale` are crypto-only).
    Unsupported,
    /// Test-fixture sentinel: a stub method was called without its field being
    /// configured. Distinct from [`Self::Unsupported`] so tests cannot mistake
    /// a fixture omission for a production pool-family refusal.
    #[cfg(test)]
    FixtureUnset,
}

/// Off-chain on-chain-state reader for a Curve pool.
///
/// Implementations may do I/O (RPC). The core calc path holds no `BotState`
/// lock across the call — a fetcher that re-enters `BotState` returns the
/// value here rather than mutating state in place, matching the
/// [`TickWordSource`] discipline.
///
/// `Send + Sync` so it can live behind an `Option<Arc<dyn …>>` on a
/// `PoolState`.
// Every method returns `Result<_, CurveDataProviderError>`; the three error
// variants are documented on the enum above and apply uniformly. Per-method
// `# Errors` sections would just restate that, so they are omitted.
#[expect(clippy::missing_errors_doc)]
pub trait CurveDataProvider: Send + Sync + std::fmt::Debug {
    /// Latest block number known to the provider.
    fn block_number(&self) -> Result<u64, CurveDataProviderError>;

    /// The block timestamp at `block_number`.
    fn block_timestamp(&self, block_number: u64) -> Result<u64, CurveDataProviderError>;

    /// `ERC20.balanceOf(holder)` for `token_address` at `block_number`.
    fn token_balance(
        &self,
        token_address: Address,
        holder_address: Address,
        block_number: u64,
    ) -> Result<U256, CurveDataProviderError>;

    /// `ERC20.totalSupply` for `token_address` at `block_number`.
    fn token_total_supply(
        &self,
        token_address: Address,
        block_number: u64,
    ) -> Result<U256, CurveDataProviderError>;

    /// Per-coin lending (`supplyRatePerBlock`) rates at `block_number`. One
    /// entry per pool coin; `0` for non-lending coins.
    fn lending_rates(&self, block_number: u64) -> Result<Vec<U256>, CurveDataProviderError>;

    /// The Curve invariant `D` (the `D()` contract value) at `block_number`.
    /// Crypto pools only.
    fn invariant_d(&self, block_number: u64) -> Result<U256, CurveDataProviderError>;

    /// Crypto-pool `gamma` at `block_number`. Crypto pools only.
    fn gamma(&self, block_number: u64) -> Result<U256, CurveDataProviderError>;

    /// Crypto-pool `price_scale` per coin at `block_number`. Crypto pools only.
    fn price_scale(&self, block_number: u64) -> Result<Vec<U256>, CurveDataProviderError>;

    /// Crypto-pool `admin_balances` per coin at `block_number`. The difference
    /// between stored balances and real balances claimed by the admin fee.
    fn admin_balances(&self, block_number: u64) -> Result<Vec<U256>, CurveDataProviderError>;

    /// Crypto-pool `redemption_price` at `block_number`.
    fn redemption_price(&self, block_number: u64) -> Result<U256, CurveDataProviderError>;

    /// The block at which the base pool's virtual-price cache was last
    /// updated (≤ `block_number`). Metapool/registry plumbing.
    fn base_cache_updated(&self, block_number: u64) -> Result<u64, CurveDataProviderError>;

    /// The base pool's cached `virtual_price` at `base_cache_updated`.
    fn base_virtual_price(&self, block_number: u64) -> Result<U256, CurveDataProviderError>;

    /// This pool's cached `virtual_price` at `block_number`.
    fn virtual_price(&self, block_number: u64) -> Result<U256, CurveDataProviderError>;
}

#[cfg(test)]
mod tests {
    use super::CurveDataProvider;
    /// Anchors the `Send + Sync` bound required for
    /// `Option<Arc<dyn CurveDataProvider>>` on a `PoolState` shared across
    /// threads. The trait-object consume path is covered by the real
    /// `resolve_dy_inputs` tests in `curve_dy_io::tests`.
    #[test]
    fn trait_object_is_send_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<std::sync::Arc<dyn CurveDataProvider>>();
    }
}
