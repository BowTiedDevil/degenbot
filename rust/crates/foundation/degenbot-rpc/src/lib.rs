//! Ethereum RPC provider, contract interface, and subscription core.
//!
//! Pure-Rust crate depending on `degenbot-core` (errors, runtime,
//! `address_utils`), `degenbot-abi` (`abi_types`, `signature_parser`, `encoder`,
//! `decoder`), `degenbot-db` (the injected read-evidence seam its observation
//! adapter implements), `degenbot-math`, `degenbot-pools`, `degenbot-config`,
//! `degenbot-eventhub`, `alloy`, `tokio`, `futures-util`, `tokio-tungstenite`,
//! `tower`, and `serde`. **No `pyo3`** — the Python-facing wrappers live
//! in the root `degenbot_rs` crate (`provider_py`, `contract_py`,
//! `subscription_py`, `async_provider`, `async_contract`).
//!
//! # Modules
//!
//! - [`block_target`] — the `--to-block` target semantics (ADR-111 D2):
//!   parsing, the latest/finalized ceiling, and async provider-based
//!   resolution.
//! - [`provider`] — sync `AlloyProvider`, `LogFetcher`, `LogFilter`, retry logic.
//! - [`fees`] — per-block priority-fee market oracle (`eth_feeHistory` leaf +
//!   the typed p10/p50 parse + `BlockPriorityFees`).
//! - [`contract`] — `Contract` interface with `FunctionSignature` ABI caching.
//! - [`erc20`] — ERC-20 `name()`/`symbol()`/`decimals()` reads: the one
//!   selector/decode/fallback family over [`abi::ContractRead`], with
//!   single-token and multicall call shapes.
//! - [`read_evidence`] — [`read_evidence::ReadEvidence`], the class one exact
//!   read carries: a value, an EVM revert, a malformed answer, or a target with
//!   no code at its anchor.
//! - [`replay_surface`] — the committed replay-surface authority: the one
//!   reviewed home of the per-capture RPC/SQL/applied counters the replay
//!   suites and the replay bench assert against (ADR-068 D6).
//! - [`subscription`] — the one subscription lifecycle
//!   (`SubscriptionHandle::apply` over `SubscriptionPhase`), its double buffer
//!   and `drain_raw`, and the `pump_*` drivers that report into it.
//! - [`head_watch`] — subscription-driven [`HeadWatch`]: the transport half of
//!   the process hub's head source, publishing `newHeads` headers into the hub
//!   with the pump's watchdog/reconnect.
//! - [`v2_state`] — one V2/Solidly pair's whole mutable state at one block
//!   (reserves, tokens, factory, the Solidly stable flag and factory fee) in one
//!   `aggregate3`, two for a Solidly pair.
//! - [`tick_map_bootstrap`] — a V3-family pool's COMPLETE tick map at one block:
//!   seven bitmap-word batches plus `ceil(set_bits / 1024)` tick batches.
//! - [`v4_tick_map_bootstrap`] — manager-direct Slot0/liquidity and complete V4
//!   tick maps through bounded `extsload` and Multicall3 waves.
//! - [`observation`] — [`AlloyObservationProvider`], the production
//!   `degenbot-db` `ObservationProvider`: the raw head pair and exact-height
//!   hash read every read family's injected evidence is minted from (ADR-112
//!   D3). It holds no database handle.

pub mod abi;
pub mod backrun_feed;
pub mod block_target;
#[cfg(test)]
mod boot_read_test_support;
pub mod cassette;
pub mod cassette_migration;
pub mod cassette_replay;
pub mod chain_evidence;
pub mod contract;
pub mod erc20;
mod error_class;
pub mod factory_enumeration;
mod feed_pump;
mod feed_shell;
pub mod fees;
pub mod head_watch;
pub mod liquidity_verifier;
pub mod multicall3;
pub mod observation;
pub mod offline;
pub mod pending_tx_stream;
pub mod pending_tx_wire;
pub mod provider;
mod rate_limit;
pub mod read_evidence;
pub mod replay_surface;
mod retry_policy;
pub mod subscription;
#[cfg(test)]
mod test_config_holder;
pub mod tick_bootstrap;
pub mod tick_map_bootstrap;
pub mod tx_evidence;
pub mod txpool_feed;
pub mod v2_state;
pub mod v4_tick_map_bootstrap;
/// The verifier suites' shared support (see the module docs): the crate's own
/// verifier tests and its consumers' tests reach the same helpers through the
/// `test-utils` feature, because `#[cfg(test)]` is invisible across crates.
#[cfg(any(test, feature = "test-utils"))]
pub mod verifier_support;

pub use block_target::{
    observe_head, observe_target_ceiling, parse_to_block, resolve_target, BlockTag,
    BlockTargetError, BlockTargetRequest, HeadObservation, ResolvedTarget, TargetObservations,
    ToBlockSpec, UnknownVariant, DEFAULT_REORG_HORIZON,
};
pub use fees::{fetch_priority_fee_percentiles, BlockPriorityFees};
pub use head_watch::{HeadWatch, HeadWatchConfig, HeadWatchError};
pub use observation::AlloyObservationProvider;
pub use tick_bootstrap::AlloyTickWordSource;
pub use tick_map_bootstrap::{fetch_tick_map, fetch_tick_maps};
pub use v2_state::{read_v2_pool_state, read_v2_pool_states, V2PairFamily, V2PoolState};
pub use v4_tick_map_bootstrap::{
    fetch_v4_snapshot, fetch_v4_snapshots, V4PoolSnapshot, V4PoolSnapshotSpec,
};
