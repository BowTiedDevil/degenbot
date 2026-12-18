//! Construction-I/O core traits.
//!
//! Two async core traits + a composite [`ConstructionIo`] handle that `Bot`
//! owns (ADR-003: `Bot` is the single state owner; construction-I/O is part of
//! its lifecycle). The standalone-Rust consumer reaches construction-I/O
//! through these traits — no `pyo3` here (the no-pyo3-in-cores invariant,
//! enforced by `just check-no-pyo3-in-cores`).
//!
//! # Shape — mirrors the `TickMapDb` / `TickWordSource` precedent
//!
//! `tick_assembly` already composes two core traits: [`TickMapDb`] (the
//! DB-read seam, `degenbot_db::snapshot::TickMapDb`) and
//! [`TickWordSource`] (the RPC-read seam,
//! `degenbot_pools::TickWordSource`). Each is one trait per
//! concern, with real adapters. This module follows the same shape: one
//! trait per concern (`DbConstruction` for DB, `RpcConstruction` for RPC),
//! composed into one handle.
//!
//! [`TickMapDb`]: degenbot_db::snapshot::TickMapDb
//! [`TickWordSource`]: degenbot_pools::TickWordSource
//!
//! # Posture — Decision 8 (A), loud errors
//!
//! `tick_assembly` set the canonical posture: DB errors **propagate** as
//! `DbError` (never swallowed at the seam); the choreography decides whether
//! to degrade. This trait inherits that posture unchanged — every method
//! returns `Result<_, DbError>` / `Result<_, ProviderError>`, never an
//! infallible `Option`. The 12x `DegenbotDb::open` boilerplate that lived on
//! `PyBotIo` (per-call open) is replaced by a held `DegenbotDb` in the native
//! adapter ([`DegenbotDbConstruction`]); a [`NoDb`] adapter covers the no-DB
//! path (and doubles as the first in-memory test fake).
//!
//! # Scope
//!
//! The 19 atomic methods are here: the 12 DB reads/writes + the 7 generic RPC
//! methods. Every contract read over this handle crosses ONE call step: the
//! [`ContractRead`](degenbot_rpc::abi::ContractRead) primitive, which this
//! handle implements (and whose tick-paced [`PacedRead`] view bounds the
//! tick-word reads). The encode/decode halves of a read come from
//! `degenbot_rpc::abi`, and the construction *policy* around them (fallbacks,
//! degrade-to-empty, classification) lives with the builder that owns it — so
//! a builder reaches one call surface and no driver re-implements a read.
//!
//! # The read memo
//!
//! Construction reads repeat — many units ask the same pool the same question
//! at the same block — and the crawl is latency-bound, so a repeat is a chain
//! round-trip paid for nothing. The handle owns a [`ReadMemo`]: answers keyed
//! by `(to, calldata, block)`, served only to a read naming the block they were
//! recorded at. A block move is a miss; an unpinned (`latest`) read never
//! enters the memo. The handle shares it by `Arc`, so a handle derived from a
//! session (the per-pool tick-word source) reads through the session's one
//! memory.
//!
//! # Async shape
//!
//! The traits are `async fn` — `degenbot-rpc`'s `AlloyProvider` is already
//! async, so the native [`RpcConstruction`] adapter is a thin delegation. The
//! `PyO3` boundary does the `block_on` (release GIL → drive the future → wrap
//! result), matching how `PyBotIo::forward_call_to_provider` already bridges to
//! the native alloy provider via `get_runtime().block_on`.

use alloy::eips::BlockNumberOrTag;
use alloy::primitives::{Address, Bytes, U256};
use async_trait::async_trait;
use degenbot_core::errors::ProviderError;
use degenbot_db::error::DbError;
use degenbot_db::rows::{
    Erc20TokenRow, ExchangeRow, LiquidityPoolRow, LiquidityPositionRow,
    ManagedPoolLiquidityPositionRow, PoolKindRow, PoolManagerRow, V4PoolRow,
};
use degenbot_rpc::provider::EthBlock;

// Re-export the traits + handle at the `bot_core` root for consumers. The
// adapters (`NoDb`, `DegenbotDbConstruction`, the RPC native adapter) live in
// `adapters.rs`.
pub mod adapters;
pub mod block_selector;
pub mod contract_read;
pub mod read_memo;
pub mod tick_pace;
pub use self::adapters::{AlloyRpcConstruction, DegenbotDbConstruction, NoDb};
pub use self::block_selector::{BlockSelector, BlockSelectorError};

/// Whether a construction handle has a real database behind its DB half, or is
/// the explicit no-DB adapter. Callers that must distinguish "the row is
/// absent" from "there is no database" read this rather than inferring it from
/// an empty result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DbPresence {
    /// A real database adapter backs the reads.
    Present,
    /// The no-database adapter backs the reads (`NoDb`).
    Absent,
}
pub use self::contract_read::PacedRead;
pub use self::handle::ConstructionIo;
pub use self::read_memo::ReadMemo;
pub use self::tick_pace::TickFetchPace;

/// The 12 construction-time DB reads/writes — one trait per concern.
///
/// Every method returns `degenbot_db::rows::*` core row types directly (no
/// `Py*` mirror at the seam) and propagates [`DbError`] **loudly** (Decision
/// 8 (A) — the trait never swallows; the choreography decides whether to
/// degrade). The native adapter [`DegenbotDbConstruction`] holds a persistent
/// `DegenbotDb` for its reads (held connection, not per-call
/// `DegenbotDb::open`) plus the boot's
/// [`MetadataWriter`](degenbot_db::MetadataWriter) for its one write; the no-DB
/// path is the [`NoDb`] adapter, so `ConstructionIo.db` is always `Some`.
///
/// Method names mirror `DegenbotDb::fetch_*` where possible.
#[async_trait]
pub trait DbConstruction: Send + Sync {
    /// Whether this adapter has a real database behind it.
    fn db_presence(&self) -> DbPresence {
        DbPresence::Present
    }

    async fn fetch_erc20_token(
        &self,
        chain_id: i64,
        address: Address,
    ) -> Result<Option<Erc20TokenRow>, DbError>;

    async fn fetch_pool_row(
        &self,
        chain_id: i64,
        address: Address,
    ) -> Result<Option<LiquidityPoolRow>, DbError>;

    async fn fetch_pool_kind(
        &self,
        kind: &str,
        pool_id: degenbot_db::PoolRowId,
    ) -> Result<Option<PoolKindRow>, DbError>;

    async fn fetch_token_by_id(&self, token_id: i64) -> Result<Option<Erc20TokenRow>, DbError>;

    async fn fetch_exchange(&self, exchange_id: i64) -> Result<Option<ExchangeRow>, DbError>;

    async fn fetch_liquidity_positions(
        &self,
        pool_id: i64,
    ) -> Result<Vec<LiquidityPositionRow>, DbError>;

    async fn fetch_pool_manager(
        &self,
        chain_id: i64,
        address: Address,
    ) -> Result<Option<PoolManagerRow>, DbError>;

    async fn fetch_v4_pool_by_pool_hash(
        &self,
        pool_hash_hex: &str,
    ) -> Result<Option<V4PoolRow>, DbError>;

    async fn fetch_managed_liquidity_positions(
        &self,
        managed_pool_id: i64,
    ) -> Result<Vec<ManagedPoolLiquidityPositionRow>, DbError>;

    /// Write back an ERC-20 token row's metadata (`name` / `symbol` /
    /// `decimals`) by `(chain_id, address)`. Each `None` field writes `NULL`
    /// (matches the ORM attribute assignment that preceded this trait).
    ///
    /// This is the trait's only write, and the native adapter serves it with the
    /// boot's [`MetadataWriter`](degenbot_db::MetadataWriter) rather than the
    /// held read handle: one write-capable connection under shared maintenance
    /// participation, token metadata only, no projection fence and no
    /// run-registry record.
    async fn update_erc20_token_metadata(
        &self,
        chain_id: i64,
        address: &str,
        name: Option<&str>,
        symbol: Option<&str>,
        decimals: Option<i64>,
    ) -> Result<(), DbError>;
}

/// The 7 generic RPC methods — the atomic surface the choreography composes
/// over. Alloy-shaped signature types; propagates [`ProviderError`].
///
/// `call` returns raw return `Bytes` — the distinction between "decoded
/// return" and "raw return" lives above the trait, in the read family
/// ([`ContractRead`](degenbot_rpc::abi::ContractRead) and its `fetch_*`
/// helpers), not the trait. The native adapter
/// backs onto `degenbot-rpc`'s `AlloyProvider` (alloy-only — the legacy
/// non-alloy Python-provider fallback is dropped at the trait).
#[async_trait]
pub trait RpcConstruction: Send + Sync {
    async fn get_block_number(&self) -> Result<u64, ProviderError>;

    async fn get_block(&self, block_number: u64) -> Result<Option<EthBlock>, ProviderError>;

    /// Derive the timestamp from `get_block(block_number).header.timestamp`.
    async fn get_block_timestamp(&self, block_number: u64) -> Result<Option<u64>, ProviderError>;

    async fn get_code(
        &self,
        address: Address,
        block_number: Option<u64>,
    ) -> Result<Bytes, ProviderError>;

    async fn get_balance(
        &self,
        address: Address,
        block_number: Option<u64>,
    ) -> Result<U256, ProviderError>;

    /// `eth_call(to, data, block)` — returns the raw return bytes.
    async fn call(
        &self,
        to: Address,
        data: Bytes,
        block_number: Option<u64>,
    ) -> Result<Bytes, ProviderError>;

    /// Resolve a typed [`BlockSelector`] to a concrete block number against
    /// the RPC clock this trait owns.
    ///
    /// A number passes through; `earliest` is block 0; `latest` reads the
    /// head through [`Self::get_block_number`]. `pending` is a node-defined
    /// block (a superset of the head including pending transactions), not a
    /// concrete height, so it cannot be flattened into `head + 1`: the seam
    /// refuses it rather than issuing a numeric call at a height that may not
    /// exist. Any other tag is refused too. This is the ONE place a block tag
    /// becomes a number, so the numeric atomic methods above never see a tag.
    ///
    /// # Errors
    /// Propagates [`ProviderError`] from the head read, or refuses a tag that
    /// has no concrete block number (`pending`, `safe`, `finalized`, ...) with
    /// [`ProviderError::InvalidResponse`].
    async fn resolve_block_selector(&self, selector: BlockSelector) -> Result<u64, ProviderError> {
        match selector.as_number_or_tag() {
            BlockNumberOrTag::Number(block) => Ok(block),
            BlockNumberOrTag::Earliest => Ok(0),
            BlockNumberOrTag::Latest => self.get_block_number().await,
            BlockNumberOrTag::Pending => Err(ProviderError::InvalidResponse {
                message: "pending is a node-defined block, not a concrete block number".to_owned(),
            }),
            other => Err(ProviderError::InvalidResponse {
                message: format!("unsupported block tag {other:?}"),
            }),
        }
    }
}

mod handle;

// The adapters (`NoDb`, `DegenbotDbConstruction`, the RPC native adapter) +
// their tests live in `adapters.rs` + `tests.rs`.
#[cfg(test)]
mod tests;
