//! `PyO3` wrapper for the arbitrage engine stage surface.
//!
//! [`PyArbEngine`] holds the shared [`EngineStages`] handle — the ONE
//! external engine seam. The core engine type is crate-private
//! machinery behind that seam; every Python-facing method crosses the stage
//! surface and never names the engine.

//! # Layout
//!
//! - [`PyArbEngine`] (the `#[pyclass]`) is declared here; its
//!   `#[pymethods]` surface is split across [`register`], [`verify`],
//!   [`solve`], [`result_channel`] (`PyO3` permits multiple
//!   `#[pymethods] impl PyArbEngine` blocks), while the snapshot-seed surface
//!   lives on this `super` slice. [`errors`] holds the
//!   `#[create_exception]` types.

mod crawl;
mod errors;
mod identity;
mod path_info;
mod path_policy;
mod payload_path_info;
mod register;
mod result_channel;
mod snapshot;
mod solve;
mod strategy;
mod verify;

pub(crate) use strategy::session_phase_next;

pub use crawl::{PyCrawlReceiptStream, PyCrawlSession};
pub use errors::*;
pub use path_policy::PyPathCompositionView;

use crate::prelude::*;
use degenbot_substrate::state_lock::StateLock;
use degenbot_substrate::BotState;
pub(crate) use std::sync::Arc;

pub(crate) use alloy::primitives::{Address, U256};
pub(crate) use pyo3::types::{PyDict, PyList};

pub(crate) use crate::bot::PyBot;
pub(crate) use degenbot_bot::bot_core::Bot;

pub(crate) use degenbot_bot::arb_engine::EngineStages;

pub(crate) use degenbot_bot::arb_engine::EventHandoff;
pub(crate) use degenbot_pools::solve::{HopType, PoolHop};

/// Python-facing mixed V2/V3 arbitrage engine.
///
/// Holds the shared [`EngineStages`] seam (the engine type is `pub(crate)`
/// machinery behind it).
#[pyclass(
    // The Python-visible class name is written as an escaped literal so the
    // core engine type name never appears in this crate (grep gate).
    name = "ArbitrageEngine",
    module = "degenbot._ffi"
)]
pub struct PyArbEngine {
    /// The ONE external engine seam.
    stages: Arc<EngineStages>,

    /// The booted engine session: the shared driver the pump session runs on
    /// (ADR-050 D7), the strategy host this engine booted (hub, route registry,
    /// nonce authority, and the driver FSM records), the process-lifetime hosted
    /// sources, and the host-owned supervisor for the drivers the start flow
    /// boots. The core session boot composes all four, so the engine holds one
    /// handle instead of four it must wire in order.
    pub(crate) session: degenbot_bot::bot_core::EngineSession,

    /// The session's ONE consumer hand-off — the ordered stream AND the claim
    /// that proves a consumer holds it (ADR-093 D5).
    ///
    /// The session consumer takes it (`SessionConsumer.attach`) and its `resume`
    /// consumes the claim, so production cannot start without an attached
    /// consumer. Nothing else reads the stream: `Block(N)` arrives before every
    /// `Batch(N)` because the header producer writes both arms.
    handoff: parking_lot::Mutex<Option<EventHandoff>>,
    /// The cross-block persistent bytecode + account-existence cache
    /// (`WarmCodeCacheInner`). Held for the
    /// engine's life; cloned into each per-block `Evm2BlockSimHandle::build` so
    /// the per-block cold `basic`/code RPCs stop repeating across blocks
    /// (first block warms; later blocks hit until TTL expiry). Constructed
    /// once in `new`; untouched by the pump (read-only under the
    /// `parking_lot::RwLock`, written only by the warm cache's own TTL
    /// re-fetch path).
    warm_code_cache: Arc<parking_lot::RwLock<degenbot_simulation::WarmCodeCacheInner>>,

    /// The settlement lane this boot minted, filed under the host's own lane
    /// namespace. The submission seam resolves its lane here (never from a
    /// process-wide slot), so a second engine in the same process boots its
    /// own registration and stamps through its own authority. Dropping the
    /// engine drops the stake, removing exactly this host's filing.
    #[cfg(feature = "submission")]
    settlement: crate::submission::settlement_lane::SettlementLaneHome,
}

impl Drop for PyArbEngine {
    fn drop(&mut self) {
        // Explicit teardown order: take the hosted sources FIRST so their drop
        // (pump stop, head-edge + sampler shutdown, the head edge's WS
        // transport drop) runs before the host and driver drop with the
        // session.
        drop(self.session.take_hosted());
    }
}

impl PyArbEngine {
    /// Sanctioned stage-surface access for pymethod code (GIL/`BotState`
    /// inversion class): the closure runs INSIDE
    /// `py.detach`. Same invariant contract as `PyBot::with_state` — see the
    /// doc comment there.
    pub(crate) fn with_stages<T>(
        &self,
        py: Python<'_>,
        f: impl FnOnce(&EngineStages) -> T + Send,
    ) -> T
    where
        T: Send,
    {
        py.detach(|| f(&self.stages))
    }

    /// Sanctioned core read access: the `BotState` read guard is acquired
    /// INSIDE `py.detach` (the stage surface yields the shared core arc).
    /// See [`Self::with_stages`].
    pub(crate) fn with_core<T>(&self, py: Python<'_>, f: impl FnOnce(&BotState) -> T + Send) -> T
    where
        T: Send,
    {
        py.detach(move || {
            let core = self.stages.core();
            // T1-scan-exempt: sanctioned accessor — guard inside py.detach by definition.
            let guard = core.read_at(degenbot_substrate::state_lock::LockSite::Python);
            f(&guard)
        })
    }

    /// Sanctioned core write access — see [`Self::with_core`].
    pub(crate) fn with_core_mut<T>(
        &self,
        py: Python<'_>,
        f: impl FnOnce(&mut BotState) -> T + Send,
    ) -> T
    where
        T: Send,
    {
        py.detach(move || {
            let core = self.stages.core();
            // T1-scan-exempt: sanctioned accessor — guard inside py.detach by definition.
            let mut guard = core.write_at(degenbot_substrate::state_lock::LockSite::Python);
            f(&mut guard)
        })
    }

    /// The shared `BotState` arc (ADR-003) — the stage surface's `core`
    /// handoff, cloned out for callers that need to read the pool-state
    /// registry (the in-process `Evm2BlockSimHandle` path borrows `&BotState`
    /// for `BotStateDb`). One Arc clone, no state copy.
    pub(crate) fn bot_state_arc(&self) -> Arc<StateLock<BotState>> {
        self.stages.core()
    }

    /// The stage-surface arc — the engine's ONE external seam (ADR-093 D3).
    ///
    /// The batch executor's path resolver IS this surface, so a resolve is a
    /// GIL-free stage read and no Python-side path map exists to keep in step
    /// with the registry.
    pub(crate) fn stages_arc(&self) -> Arc<EngineStages> {
        Arc::clone(&self.stages)
    }

    /// The session's shared driver (the pump session's one owner).
    pub(crate) fn driver_arc(&self) -> Arc<degenbot_bot::arb_engine::EngineDriver> {
        Arc::clone(self.session.driver())
    }

    /// Take the session's ONE consumer hand-off.
    ///
    /// `None` once a consumer holds it: one session has one consumer, and the
    /// stream cannot be handed out twice. The caller is the session consumer's
    /// `attach`, which moves the claim into `resume`.
    pub(crate) fn take_handoff(&self) -> Option<EventHandoff> {
        self.handoff.lock().take()
    }

    /// The settlement lane for one submission from `account`, resolved from
    /// the registration this engine's boot filed under its own lane namespace.
    ///
    /// `claims` states whether the engine may issue a nonce: a submitting
    /// engine claims the operator account, a dry-run engine only reads its
    /// lane.
    ///
    /// # Errors
    ///
    /// The registry's refusal: no settlement lane filed for this host, a lane
    /// that signs for a different operator account, or another lane already
    /// stamping this account.
    #[cfg(feature = "submission")]
    pub(crate) fn settlement_lane(
        &self,
        account: Address,
        operator_nonce: u64,
        claims: bool,
    ) -> Result<
        Arc<degenbot_substrate::nonce::NonceLane<degenbot_submission::SubmissionLedger>>,
        degenbot_submission::LaneRefusal,
    > {
        self.settlement.lane(account, operator_nonce, claims)
    }

    /// The host's own settlement-lane registry (the teardown tests read what
    /// the boot filed and what its drop removes).
    #[cfg(all(test, feature = "submission"))]
    pub(crate) fn settlement_lanes(&self) -> Arc<degenbot_submission::SettlementLanes> {
        Arc::clone(self.settlement.lanes())
    }

    /// The scope this engine's boot filed its settlement lane under.
    #[cfg(all(test, feature = "submission"))]
    pub(crate) fn settlement_lane_scope(&self) -> degenbot_submission::LaneScope {
        self.settlement.scope().clone()
    }

    /// The cross-block warm bytecode cache arc — the
    /// persistent `Arc<RwLock<WarmCodeCacheInner>>` held for the engine's life.
    /// The batch executor's sim stage clones this into the per-block
    /// `Evm2BlockSimHandle::build` so the `WarmCodeCache` layer shares one inner
    /// map across every per-block EVM. One Arc clone, no map copy.
    pub(crate) fn warm_code_cache_arc(
        &self,
    ) -> Arc<parking_lot::RwLock<degenbot_simulation::WarmCodeCacheInner>> {
        Arc::clone(&self.warm_code_cache)
    }
}

/// Helper to decode a hex string (e.g. "0xabcd...") to a V4 `V4PoolId` ([u8; 32]).
pub(crate) fn hex_string_to_pool_id(
    hex_str: &str,
) -> PyResult<degenbot_decoders::v4_swap_decoder::V4PoolId> {
    let hex_str = hex_str.strip_prefix("0x").unwrap_or(hex_str);
    if hex_str.len() != 64 {
        let msg = format!(
            "Pool ID hex string must be 64 hex chars (32 bytes), got {}",
            hex_str.len()
        );
        return Err(pyo3::exceptions::PyValueError::new_err(msg));
    }
    let mut pool_id = [0u8; 32];
    for i in 0..32 {
        let byte_str = &hex_str[i * 2..i * 2 + 2];
        pool_id[i] = u8::from_str_radix(byte_str, 16).map_err(|e| {
            let msg = format!("Invalid hex in pool_id at byte {i}: {e}");
            pyo3::exceptions::PyValueError::new_err(msg)
        })?;
    }
    Ok(pool_id)
}

/// `#[pymethods]` slice for the snapshot-seed getter. `PyO3` allows
/// multiple `#[pymethods] impl PyArbEngine { ... }` blocks; this is the
/// snapshot-seed surface (the phase / startup ritual lives in `pump.rs`/`solve.rs`).
#[pymethods]
impl PyArbEngine {
    /// The snapshot seed block `S` — set at `Bot.__init__` time by
    /// `Bot::load_snapshot_from_db` from derived ready per-pool family anchors
    /// for the DB path, OR via
    /// [`set_snapshot_seed_block`](Self::set_snapshot_seed_block) for the
    /// non-DB (file/memory) path (the core auto-backfill inside
    /// `BlockPump::start_from_snapshot` reads `S` from the shared
    /// `BotState`). `None` = cold start: no snapshot loaded OR a non-empty
    /// unproven family vetoed the seed (in which case the held cut bypasses
    /// DB tick maps so the resume is genuinely chain-based).
    #[getter]
    fn snapshot_seed_block(&self, py: Python<'_>) -> Option<u64> {
        // GIL hygiene: guards acquired inside the accessor's py.detach.
        self.with_core(py, |s| s.concentrated_liquidity().snapshot_seed_block())
    }

    /// Set the snapshot seed block `S` on the shared `BotState` for the
    /// non-DB (file/memory) snapshot path.
    ///
    /// The DB path (`Bot::load_snapshot_from_db`) sets `S` itself; the
    /// non-DB path calls this once after `load_v3_snapshot_from_py` /
    /// `load_v4_snapshot_from_py` so the shared `BotState` carries `S =
    /// min(newest_block_v3, newest_block_v4)` — the seed the core
    /// auto-backfill closes the snapshot→WS gap from.
    ///
    /// `None` clears the seed (cold-start resume); `Some(b)` replaces the
    /// stored seed. On the production path the DB path sets `S` itself, so
    /// this setter is only the non-DB path's door — the two never contend.
    #[setter]
    fn set_snapshot_seed_block(&self, py: Python<'_>, block: Option<u64>) {
        // GIL hygiene: write guard acquired inside the accessor's py.detach.
        self.with_core_mut(py, |s| {
            s.concentrated_liquidity_mut()
                .set_snapshot_seed_block(block);
        });
    }
}
