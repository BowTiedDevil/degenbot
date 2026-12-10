//! The evm2 pilot engine — an opt-in parallel implementation behind the
//! `evm2` feature.
//!
//! Scope is deliberately thin: a constructor over evm2's in-memory DB plus
//! the spec pin. The differential gates are the parity harnesses: engine
//! and chain must agree on status/gas/output/storage writes, to the wei. Every later migration stage — the `BotStateDb` storage
//! forwarding, the warm code cache, the async RPC cold-miss fallback
//! (`evm2::evm::AsyncDatabase` is the async seam `BlockingAsyncDb` adapts),
//! and the inspector surface — builds on this seam and must keep that gate
//! green.
//!
//! evm2 settles a run as `transact` → resolve (`commit` / `discard` /
//! `detach`), the same shape as the revm engine's `transact_one` + `finalize`
//! discipline: `discard` is the finalize-never-commit equivalent, so a pilot
//! run leaves no writes in the shared read cache.
//!
//! The read lane has two leaves with the same anchoring contract: the
//! single-read fallback (`alloy_async_db`, one account or one slot per call,
//! adapted synchronously by `blocking_async_db`) and the async batching hub
//! (`read_hub`, one provider batch per kind per caller-drained round). A caller
//! migrating off single reads takes `ReadHubCache::for_anchor` and drains a
//! round when no fiber can progress; the single-read leaf stays in place for the
//! consumers that never overlap reads.
//!
//! Over both sits the bounded candidate scheduler (`async_fanout`): W worker
//! threads and F reusable EVM slots over the in-place async sequence verb, with
//! the hub's idle round as its only other progress source. It is the shape a dispatch
//! fan-out drives when candidates must overlap without an EVM per candidate; the
//! dispatch integration itself is not part of it.

pub mod alloy_async_db;
#[cfg(feature = "evm2-jit")]
pub mod aot_store;
pub mod async_account_db;
pub mod async_fanout;
pub mod atomic_write;
pub mod bal_capability;
pub mod bal_heads;
pub mod bal_prefetch;
pub mod block_hash_ancestry;
pub mod blocking_async_db;
pub mod bot_state_db;
pub(crate) mod carry_forward;
pub mod delta_snapshot;
pub mod frame_replay;
pub mod handle;
pub mod head_lifecycle;
pub mod hook_slots;
pub mod inspectors;
pub mod jit;
pub mod memoized_storage;
pub mod read_hub;
pub mod session;
pub mod state_override;
pub mod storage_view;
pub mod v4_black_box;
pub mod warm_code_cache;

#[cfg(test)]
/// Build a pilot EVM armed with the JIT interpreter runner (`evm2-jit`
/// feature). Fail-soft by construction: a frame without a compiled program
/// falls back to the interpreter, so uncovered bytecode interprets instead
/// of diverging. `blocking` compiles synchronously — the parity gate sees
/// the compiled path on first execution instead of racing the worker pool.
///
/// # Panics
///
/// Panics when the LLVM backend cannot initialize.
#[cfg(feature = "evm2-jit")]
#[expect(clippy::expect_used)] // backend init failure is a build-environment contract, not a call-site error
pub fn build_pilot_evm_jit<'a>(
    db: impl ::evm2::evm::DynDatabase + 'a,
) -> (Evm<'a, BaseEvmTypes>, ::evm2_jit::runtime::JitBackend) {
    let mut evm = build_pilot_evm(db);
    let backend = ::evm2_jit::runtime::JitBackend::new(::evm2_jit::runtime::RuntimeConfig {
        enabled: true,
        blocking: true,
        ..Default::default()
    })
    .expect("the LLVM 23.1 backend initializes in the F45 devcontainer");
    evm.set_interpreter_runner(::evm2_jit::evm2_evm::JitInterpreterRunner::new(
        backend.clone(),
    ));
    (evm, backend)
}

use ::evm2::env::BlockEnvExt;
use ::evm2::ethereum::ethereum_tx_registry;
use ::evm2::evm::InMemoryDB;
use ::evm2::{BaseEvmTypes, Evm, EvmFeatures, ExecutionConfig, Precompiles, SpecId, Version};

use alloy::primitives::U256;

/// The hardfork both engines are pinned to in the parity gate. The opcodes
/// the pilot exercises are stable since Shanghai, so one mid-range spec keeps
/// the comparison exact; production spec wiring follows the block's fork.
pub const PILOT_SPEC: SpecId = SpecId::CANCUN;

/// The pilot's database — evm2's in-memory cache over an empty backing.
pub type PilotDb = InMemoryDB;

/// The pilot's EVM shape — base Ethereum types over the in-memory DB.
pub type PilotEvm = Evm<'static, BaseEvmTypes>;

/// An empty pilot database.
#[must_use]
pub fn pilot_db() -> PilotDb {
    InMemoryDB::default()
}

/// The block env the production EVM policy pins from the pump's
/// primitives (shared by [`build_block_evm2`] and callers that open a
/// session with `with_block_env`).
#[must_use]
pub fn handle_block_env(
    base_fee_next: u128,
    current_block: u64,
    block_timestamp: u64,
) -> BlockEnvExt {
    BlockEnvExt {
        basefee: U256::from(base_fee_next),
        number: U256::from(current_block),
        timestamp: U256::from(block_timestamp),
        ..Default::default()
    }
}

/// Build a production-policy evm2 EVM over `db` — the `build_block_evm`
/// analog: [`handle::EVM2_PRODUCTION_SPEC`], the nonce check disabled
/// (each bundle call is `eth_call`-shaped — parity with the node's lenient
/// simulate), the block env pinned from the pump's primitives, and the
/// composite capture inspector baked in. The per-block handle uses this
/// policy too (its own construction predates the extractor — both must
/// stay in lockstep).
#[must_use]
pub fn build_block_evm2<'a>(
    db: impl ::evm2::evm::DynDatabase + 'a,
    base_fee_next: u128,
    current_block: u64,
    block_timestamp: u64,
) -> Evm<'a, BaseEvmTypes> {
    let block_env = BlockEnvExt {
        basefee: U256::from(base_fee_next),
        number: U256::from(current_block),
        timestamp: U256::from(block_timestamp),
        ..Default::default()
    };
    let mut version = Version::new(handle::EVM2_PRODUCTION_SPEC);
    version.features.remove(EvmFeatures::NONCE_CHECK);
    let mut evm = Evm::new_with_execution_config(
        ExecutionConfig::for_spec_and_version(handle::EVM2_PRODUCTION_SPEC, version),
        handle::EVM2_PRODUCTION_SPEC,
        block_env,
        ethereum_tx_registry(handle::EVM2_PRODUCTION_SPEC),
        db,
        Precompiles::base(handle::EVM2_PRODUCTION_SPEC),
    );
    evm.set_inspector(inspectors::Evm2SimInspector::default());
    evm
}

/// Build an evm2 mainnet EVM over `db` at [`PILOT_SPEC`]. Generic over the
/// DB stack: the in-memory `PilotDb`, or the layered `CacheDB` over the
/// warm-cache/`BotStateDb` wrappers (which borrows the oracle + fixtures and
/// therefore shortens the EVM's lifetime).
pub fn build_pilot_evm<'a>(db: impl ::evm2::evm::DynDatabase + 'a) -> Evm<'a, BaseEvmTypes> {
    Evm::new(
        PILOT_SPEC,
        BlockEnvExt::default(),
        ethereum_tx_registry(PILOT_SPEC),
        db,
        Precompiles::base(PILOT_SPEC),
    )
}
