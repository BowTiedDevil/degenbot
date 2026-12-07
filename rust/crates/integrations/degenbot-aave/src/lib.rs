//! `degenbot-aave` — the Aave V3 domain crate: the updater chunk-loop + the
//! position-analysis math.
//!
//! Four sibling concerns live here, each in its own submodule:
//! - [`updater`] — the chunk loop in phases over one durability point:
//!   connection-free resolution (exact reads and pure reduction against the
//!   chunk's `ChunkSeed` and `ProjectionView`), the writer-scoped synchronous
//!   preparation windows its seed and verification rows load through, and the
//!   synchronous, RPC-free transactional apply. NO `pyo3`, NO `database_path`,
//!   NO `open_for_writes`.
//! - [`analysis`] — the pure position health-factor / LTV / eMode / isolation
//!   math.
//! - [`wad_ray_math`] + [`percentage_math`] — the Aave V3 fixed-point math
//!   libraries (`WadRayMath` / `PercentageMath`)
//! - [`positions`] — the Aave side of the session's position seam: a
//!   `degenbot_core::session_positions::PositionObserver` over the state this
//!   crate's updater maintains, so a session can read one account's position
//!   without the engine depending on this integration.
//! - [`fixture_seed`] — the fixture-only cassette seed capability (the
//!   `fixture-seed` feature, default OFF): the harness market a recorded capture
//!   replays against, activated through the production substrate and seeded with
//!   its warm boot and exact `Forward` claim in ONE typed transaction.
//!
//! The updater is the standalone-Rust Aave V3 forward backfill: exact-read
//! resolution plus the transactional apply (mirroring
//! `degenbot-pool-updater`'s chunk loop).
//!
//! # The chunk-boundary commit invariant (inviolable)
//!
//! The committed database holds ONLY fully-verified values committed at chunk
//! boundaries. Debugging/diagnostic work MUST NEVER edit, patch, coalesce, or
//! hand-fix a value in a committed DB in place — any such edit breaks the
//! chunk-boundary invariant and silently poisons the baseline: every
//! downstream compare becomes non-deterministic and all future drives are
//! corrupted. Experiments run against a THROWAWAY temp DB; the verified
//! baseline is rebuilt ONLY by re-driving from genesis, never by mutating it.
//!
//! # The chunk-atomicity invariant (`docs/architecture/chunk-atomicity.md`)
//! (the whole point)
//!
//! ONE `rusqlite::Connection`, ONE `Transaction` per chunk. Every apply of a
//! chunk goes through [`updater::apply_canonical_deltas`] over the chunk's
//! [`degenbot_db::sync::AaveChunkApply`] — a typed surface over the one
//! transaction the backfill capability opened — and that transaction's
//! commit / drop-rollback is the single point of durability. Any `?` early-return (a `UNIQUE` violation, a decode failure,
//! ...) leaves the caller's `Transaction` uncommitted → it drops → the whole
//! chunk reverts → the cursor is unchanged → a restart re-processes the chunk
//! clean (no skipped blocks, no partial commit).
//!
//! # Why this design (the one-writer invariant it fixes)
//!
//! An earlier per-`#[pyfunction]` seam opened a SECOND writeable handle per
//! call and committed on its OWN connection while a chunk's write transaction
//! was open on the same file — empirically proven to silently corrupt (a
//! re-fetch through another handle's view, silently lost writes, no
//! `SQLITE_BUSY` serialization). The "one state owner" invariant was violated.
//!
//! The fix is structural: the chunk's projection writes travel through ONE
//! `Transaction` via the `_on_conn` variants of the `write.rs` apply fns. The
//! identity rows resolution needs are interned synchronously by the chunk seed
//! inside the writer's own short preparation transaction, which commits before
//! resolution begins — so a rolled-back chunk leaves only inert rows behind, and
//! no transaction of either kind spans a chain read (ADR-105 D4, ADR-112 D2).
//! This crate owns nothing about the connection lifecycle — the caller opens ONE
//! `degenbot_db::AaveUpdaterDb` handle and [`updater::run_aave_sync`] takes it,
//! so the run's writer borrows the handle's connection and commits the
//! relational state and the cursor in one transaction.
//!
//! # The TWO roles the [`updater`] module plays
//!
//! - **Transactional apply core**
//!   ([`updater::apply_canonical_deltas`]): the pure apply loop over a chunk's
//!   typed apply value, fixture-tested with atomicity round-trip tests.
//! - **The continuous run driver** ([`updater::run_aave_sync`]):
//!   RPC fetch + decode into canonical deltas (configuration and operation
//!   effects alike) + the chunk loop over the market's committed cursor.
//!
//! No `pyo3` (enforced by `just check-no-pyo3-in-cores`). The `PyO3` seam lives
//! in `degenbot-python`.

pub mod analysis;
/// The fixture-only cassette seed capability; see [`fixture_seed`] for the
/// `fixture-seed` gate and the one-transaction seed contract.
#[cfg(any(test, feature = "fixture-seed"))]
pub mod fixture_seed;
#[cfg(test)]
#[expect(clippy::expect_used, clippy::panic)]
// reason: a fixture reader refuses by panicking — a missing, malformed, or
// unknown-schema capture is a harness defect that must stop the test, never
// shrink its coverage.
pub(crate) mod fixtures;
/// The production chain-observation adapter a read door injects.
pub mod observation;
pub mod percentage_math;
pub mod positions;
pub mod updater;
pub mod wad_ray_math;

// Re-export the Aave V3 math libraries at the crate root so in-crate +
// standalone consumers resolve `degenbot_aave::ray_mul` etc. without the
// module prefix (the same symbol surface `degenbot-evm-math` re-exported
// before the relocation).
pub use percentage_math::{
    percent_div, percent_div_ceil, percent_mul, percent_mul_ceil, percent_mul_floor, PercentError,
    HALF_PERCENTAGE_FACTOR, PERCENTAGE_FACTOR,
};
pub use wad_ray_math::{
    ray_div, ray_div_ceil, ray_div_floor, ray_mul, ray_mul_ceil, ray_mul_floor, ray_to_wad,
    wad_div, wad_mul, wad_to_ray, RayRounding, WadRayError, HALF_RAY, HALF_WAD, MAX_UINT256, RAY,
    WAD, WAD_RAY_RATIO,
};

// Re-export the updater surface at the crate root so the PyO3 seam +
// standalone consumers resolve `degenbot_aave::run_aave_sync` etc.
// without the `updater::` prefix. The analysis surface is likewise
// re-exported.
pub use observation::AlloyObservationProvider;
pub use positions::{
    AaveCurrentPositionObserver, AavePositionObserver, AavePriceSource, OraclePriceSource,
    PriceSourceRefusal,
};
pub use updater::*;
