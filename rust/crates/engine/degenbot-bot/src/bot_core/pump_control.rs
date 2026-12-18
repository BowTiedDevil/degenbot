//! `PumpControl` — the driver-facing control seam (ADR-046).
//!
//! ADR-041's seam retirement landed the pump↔engine coordination on the ONE
//! `StageHandlers` trait, mixing two vocabularies: the eight pure stage hooks
//! (fact-carrying, product-shaped) and eight driver pokes (bookkeeping and
//! liveness). The candidate-2 deepening splits those layers:
//!
//! - **`StageHandlers`** stays the pure product/facts seam — exactly the
//!   eight `on_*` stage hooks, no control pokes.
//! - **`PumpControl`** (this module) owns the pokes the runtime drives
//!   between stage transitions. It is a *separate required trait*, injected
//!   beside `Arc<dyn StageHandlers>` at pump construction; both `EngineStages`
//!   and the two test doubles (`NoopStubEngine`, `FakeStageEngine`) implement
//!   it, so adding a poke without implementing it is a compile error (the same
//!   compile-fails-if-incomplete property ADR-041 pins for the hooks).
//!
//! The cursor coordinates are `Epoch` (the one block coordinate) — the
//! `u64`-typed twins that drifted in `EngineStages` are the evidence for the
//! split. `notify_block` stays raw `u64`: a `newHeads` tick is a chain fact
//! forwarded to the delivery-to-Python block clock, not engine epoch work.

use degenbot_core::canonical_head::ChainAnchor;
use degenbot_substrate::{BlockMetadata, Epoch};

/// The driver-facing control seam: the pokes the pump drives between stage
/// transitions (ADR-046). Implementors: `EngineStages` and the
/// test-declared conformance doubles.
pub trait PumpControl: Send + Sync + 'static {
    /// Are there unsolved dirty pool keys accumulated since the last solve?
    /// The driver's drained-settle gate (Streaming → Resolved readiness).
    #[must_use]
    fn has_dirty_paths(&self) -> bool;

    /// Mark `solved` as solved (engine-owned bookkeeping).
    fn set_last_solved_block(&self, solved: Epoch);

    /// Seed the cold-start `results_block` anchor to a settled block (the
    /// pump's resume/backfill boundary). Only fills while it is 0.
    fn set_solve_anchor(&self, anchor: Epoch);

    /// Record that at least one forward log applied this block (cleared by
    /// the next finalize).
    fn record_logs_this_block(&self);

    /// The last block this engine solved. The resume path reads it to seed
    /// the machine's starting cursor.
    #[must_use]
    fn last_processed_block(&self) -> Option<Epoch>;

    /// Forward a `newHeads` tick to the delivery-to-Python block clock
    /// (the one non-FIFO dispatch: a chain fact never queues behind solver
    /// work; every accepted header delivered 1:1). Raw `u64` by design —
    /// a chain coordinate, not an engine epoch.
    fn notify_block(&self, block: u64, metadata: &BlockMetadata);

    /// One ACCEPTED canonical head: the chain fact (number + hash + parent
    /// hash) a storage consumer fences its reads against. Fired after
    /// [`Self::notify_block`] on the same header, so the block clock never
    /// waits behind storage work, and exactly once per accepted header — a
    /// header the stage machine rejects as duplicate/stale emits neither poke.
    ///
    /// No default body: an implementor with no head consumer answers `()` and
    /// says so, exactly like [`Self::on_pump_ended`]. The shipped consumer
    /// posture is "no sink installed", which the arb engine's answer makes a
    /// hard no-op rather than a branch here.
    fn on_canonical_head(&self, head: &ChainAnchor);

    /// The pump ended (WS stream dead or pump task exited): make the
    /// Python-facing streams END so the bot fails loudly. No default — every
    /// engine answers the liveness question explicitly: every accepted header
    /// is delivered 1:1 and a dead pump closes the stream.
    fn on_pump_ended(&self);
}
