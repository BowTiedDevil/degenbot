//! `EngineStages` — the arb engine's `StageHandlers` implementation and the
//! Published-edge adapter for the delivery-to-Python channels.
//!
//! This is the ONE consumers-and-drivers surface that survived the seam
//! retirement: the dissolved `SolveCoordinator` / `DrainSink` / `Engine`
//! fan-out and the `EngineHandle` wrapper lock layer collapsed into this
//! type — the shared engine behind the `Arc<Mutex<ArbitrageEngine>>` the
//! Python wrapper co-owns, driven by the machine driver (the block pump)
//! through the stage hooks. There is no drain FIFO, no fan-out vec, no
//! `drain_lock`: solve/finalize/publish work runs INLINE in the pump task at
//! the machine's decision points, so the "drain-consistent cursor" problem
//! dissolves (single-writer by construction) and the stale-epoch drop the
//! old `DispatchOwner` FIFO needed is a cheap I3 check the driver runs at
//! each work site (see `block_pump::run_with_stream`).
//!
//! Channels survive ONLY at genuine asynchrony boundaries:
//! - the **block clock** (delivery-to-Python header ticks) — an unbounded
//!   mpsc send per accepted header, never queued behind solver work;
//! - the **result batch** channel — the Published edge `on_publish` writes
//!   the debounced batch into; Python's consumer subscribes there as a
//!   sink (ADR-027 completion lineage).
//!
//! The no-progress/strike obligations of the dissolved `DrainerHealth`
//! map onto the machine's `WatchdogPhase`: header staleness =
//! a dead `newHeads` arm, log silence = a dead logs arm. A wedge that
//! stops the driver from executing stage work IS the pump stall the
//! machine's watchdogs already abort on — there is no separate drainer
//! task left to go silently dead.
//!
//! **Lock order:** engine `Mutex` alone (the driver runs between `BotState`
//! touches; the engine takes its own core read/write internally). The
//! block-clock send takes only its own mutex (never the engine).
//!
//! `latest_results` / `register_path` / the FFI surface keep their
//! StateLock-mediated core locking — this type adds NO lock layer.
use super::pump_session::PumpSession;
use super::session_events::{SessionEvent, SessionEventSource};
use super::solve_cycle::{CycleOutcome, CycleTicket};
use super::walk_telemetry;
use super::ArbitrageEngine;
use super::EngineRetune;
use super::PumpPhase;

use crate::bot_core::stage_handlers::StageHandlers;
use crate::bot_core::stage_handlers::{
    AffectedPaths, Finalize, FinalizeOutcome, GateOutcome, GateWork, Publish, PublishOutcome,
    QuiesceOutcome, Resolve, Simulate, SimulateOutcome, Solve, SolveOutcome, StageError,
};
use crate::bot_core::{PumpControl, Rewind, RewindOutcome};
use crate::telemetry::BlockLineage;
use degenbot_core::block_notification::BlockNotification;
use degenbot_core::canonical_head::{CanonicalHeadSink, ChainAnchor};
use degenbot_core::diag;
use degenbot_core::op_error;
use degenbot_core::op_warn;
use degenbot_substrate::session_registry::PathObjectAdapter;
use degenbot_substrate::state_lock::StateLock;
use degenbot_substrate::BotState;
use degenbot_substrate::{BlockMetadata, Epoch, EpochDelta};
use parking_lot::Mutex;
use std::sync::Arc;

use super::delivery_policy::{compute_diff_and_send, deregister_path, set_profit_thresholds};
use super::hooked_leg_requote::HookedLegReQuote;
use super::inline_sim::InlineSimulator;
use super::lifecycle::{
    flush_event_buffer, last_processed_block, latest_results, path_count, path_dedups,
    register_and_solve_path, register_path, reserve_pair_pool_count, set_deferred_re_record,
    set_event_buffer_max_age, set_last_processed_block, set_path_cap, solve_all_paths,
    v3_pool_count, v4_pool_count,
};
use super::path_info::SessionRelevancePaths;
use super::path_registry::PathRegistrationError;
use super::probe_quote::{ExactInputQuote, ExactInputQuoteError, ProbeQuoteTransport};
use super::DiagnosticPathState;
#[cfg(test)]
use super::ResultBatch;
use crate::arb_engine::solve_cycle::ClampReport;
use ::degenbot_pools::solve::{MixedPoolRef, PoolHop};
use degenbot_execution::PathInfo;
use degenbot_substrate::path_info::PathInfoBuildError;
use hashbrown::HashMap;
/// THE one arm-attribution wiring site (cold-start trace): the cycle span is
/// tagged with `cycle.arm` (`detached` | `skipped_empty` | `shed`; `unset`
/// before any cycle). Pipeline-free by design: a consumer without the meter
/// installed is a no-op (pure-Rust/test seams).
///
/// The caller drives it with `CycleOutcome::arm_label()` — the
/// cycle's duration/Mutex hold are observed a frame up, in `EngineStages`,
/// after `solve_dirty` returns, so the OUTCOME (not a post-hoc engine stash)
/// is the byte-stable source of the label.
#[must_use = "returns the label it recorded; callers may name the cycle arm with it"]
pub(crate) fn record_cycle_arm_telemetry(span: &tracing::Span, arm: &'static str) -> &'static str {
    span.record("cycle.arm", arm);
    // Handed back for the caller's per-cycle latch (see the doc above).
    arm
}
/// The arb engine's stage surface: the shared engine + the touched-pool
/// ledger it solves from + the delivered-to-Python block clock.
pub struct EngineStages {
    /// The shared engine state (the same `Arc` `PyArbitrageEngine.engine`
    /// holds). The stage hooks lock per call — the detached-solve
    /// posture keeps the steady-state hold at enqueue length (µs).
    engine: Arc<Mutex<ArbitrageEngine>>,
    /// The epoch ledger the hooks take keys from — the ONE Bot-owned
    /// ledger (`Bot::active_delta`) injected at construction, so log
    /// application records into the SAME ledger `on_resolve` consumes
    /// Identity is structural: there is no
    /// swap surface and no second handle.
    delta: Arc<EpochDelta>,
    /// The session's ordered event source — the producer end the header edge
    /// writes `SessionEvent::Block` into. The delivery edge writes the SAME
    /// source from the engine's delivery lifecycle, which is what makes
    /// `Block(N)`-before-`Batch(N)` the producer's call order rather than a
    /// consumer's poll order (ADR-093 D5).
    session_events: Arc<SessionEventSource>,

    /// The session whose pose this stage surface reads (and whose one external
    /// edge — the pump's own exit — it publishes).
    ///
    /// Installed by the driver's composition and never written by a caller: the
    /// pose lives in ONE owner ([`PumpSession`]) and this is a handle, not a
    /// second projection. A stages surface built without a driver (the
    /// crate-internal stage tests) reads [`PumpPhase::Detached`].
    session: Mutex<Option<Arc<PumpSession>>>,

    /// The accepted-head consumer the session installed, if any. `None` — the
    /// shipped posture — makes [`PumpControl::on_canonical_head`] a hard no-op,
    /// so a session with no head consumer cannot request a head's storage by
    /// accident: the no-op is structural, not a flag check.
    ///
    /// Construction-time wiring (like [`Self::set_inline_simulator`]): the
    /// composition installs it once, and the pump's header arm only ever calls
    /// into it.
    canonical_head_sink: Mutex<Option<Arc<dyn CanonicalHeadSink>>>,
}
impl EngineStages {
    /// Construct over a strong clone of the shared engine handle and the
    /// ONE Bot-owned epoch ledger (the wiring layer passes
    /// `Bot::active_delta`).
    ///
    /// construction is also the installer for the engine's
    /// deferred-path re-record hook — the ledger carry for
    /// `paths.deferred_future_price` deferrals. The engine's dispatch maps a
    /// deferred path's pid to its hop-pool keys and calls the hook with the
    /// cycle's solve block; the closure re-records them into THIS shared
    /// ledger, so the next draw re-includes the path through the same
    /// freshness ordering, admission budget, and retention window (one
    /// deferral concept). This is the ONE engine access to the ledger
    /// (engine-side ownership was deliberately avoided); lock order
    /// stays engine mutex outer, ledger mutex inner, matching `on_resolve`.
    /// THE external construction seam : builds the engine
    /// itself from the shared core + the caller's typed config, so no consumer
    /// outside `degenbot-bot` ever names the engine type. The deferred-path
    /// re-record hook installs exactly as in [`Self::new`].
    #[must_use]
    pub fn with_core_cfg(
        core: Arc<StateLock<BotState>>,
        cfg: &std::sync::Arc<::degenbot_config::BotConfig>,
        delta: Arc<EpochDelta>,
    ) -> Self {
        let engine = ArbitrageEngine::with_core_cfg(core, cfg);
        Self::new(Arc::new(Mutex::new(engine)), delta)
    }

    /// Config-from-holder sugar over [`Self::with_core_cfg`] — the installed
    /// owner config (or the schema default in a clean env), byte-compatible
    /// with the retired `ArbitrageEngine::with_core` entry the `PyO3` driver
    /// used.
    #[must_use]
    pub fn with_core(core: Arc<StateLock<BotState>>, delta: Arc<EpochDelta>) -> Self {
        Self::with_core_cfg(core, ::degenbot_config::holder::config_arc(), delta)
    }

    /// Construct over an already-built engine handle — crate-internal (the
    /// engine type is `pub(crate)` machinery). External consumers use
    /// [`Self::with_core_cfg`] / [`Self::with_core`].
    #[must_use]
    pub(crate) fn new(engine: Arc<Mutex<ArbitrageEngine>>, delta: Arc<EpochDelta>) -> Self {
        let session_events;
        {
            let mut engine = engine.lock();
            // One stream per engine: the delivery edge and the header edge write
            // the SAME ordered source, so the ordering is the producer's call
            // order (ADR-093 D5). The engine's delivery lifecycle owns it; this
            // surface takes a handle.
            session_events = engine.delivery.lifecycle.source_handle();
            let ledger = Arc::clone(&delta);
            set_deferred_re_record(
                &mut engine,
                Arc::new(move |keys, block| {
                    for &key in keys {
                        ledger.record(key, block);
                    }
                }),
            );
            // this path spawns the merge sidecar AFTER the cycle returns,
            // and the machine's merge Receiver is take-once — a direct-call
            // inline drain (the synchronous unit-test harness) would steal
            // it. Construction is the one place the EngineStages return
            // stance is stamped; the sidecar owns the pipe here.
            #[cfg(test)]
            {
                engine.cycle.test_sync_merge = false;
            }
        }
        Self {
            engine,
            delta,
            session_events,
            session: Mutex::new(None),
            canonical_head_sink: Mutex::new(None),
        }
    }

    /// Attach the session's ordered-event sender (wiring: the driver's
    /// composition owns the hub's consumer end).
    ///
    /// # Errors
    ///
    /// [`degenbot_core::channel_lifecycle::ChannelDecline`] when one is already
    /// attached, or after [`Self::close_delivery_channels`].
    pub(crate) fn attach_session_events(
        &self,
        tx: tokio::sync::mpsc::UnboundedSender<SessionEvent>,
    ) -> Result<(), degenbot_core::channel_lifecycle::ChannelDecline> {
        self.session_events.attach(tx)
    }

    /// The session's ordered event source — crate-internal, so the driver can
    /// read its phase.
    #[must_use]
    pub(crate) fn session_event_source(&self) -> &Arc<SessionEventSource> {
        &self.session_events
    }

    /// Install the session whose pose this surface reads (driver composition).
    ///
    /// One owner: the pose lives in the [`PumpSession`], and the stage surface
    /// holds a handle to it. There is no second projection to keep in step.
    pub(crate) fn install_session(&self, session: Arc<PumpSession>) {
        *self.session.lock() = Some(session);
    }

    /// The installed session, when this surface was composed by a driver.
    #[must_use]
    pub(crate) fn session(&self) -> Option<Arc<PumpSession>> {
        self.session.lock().clone()
    }

    /// Deliver one batch through the engine's delivery edge — the crate-test
    /// emitter for the session stream's `Batch` arm, with no solve behind it.
    #[cfg(test)]
    pub(crate) fn emit_batch_for_test(&self, solve_block: u64) {
        let batch = ResultBatch {
            solve_block,
            solve_anchor: None,
            timestamp: 0,
            base_fee_per_gas: None,
            gas_used: 0,
            gas_limit: 0,
            fresh: Vec::new(),
            updated: Vec::new(),
            expired: Vec::new(),
            removed: Vec::new(),
            payloads: hashbrown::HashMap::new(),
            lineage: BlockLineage::unattached(solve_block),
        };
        let _ = self.engine.lock().delivery.lifecycle.send_batch(batch);
    }
    /// Apply an operator [`EngineRetune`] to the live engine — the engine's
    /// twin of the fleet's centralized posture feeder + wake (43121b9). This
    /// is the ONE runtime re-parameterization entry: the stage surface owns
    /// the lock, the engine applies every knob under it, and every reader
    /// consults the live values on the next cycle (the engine parks no host,
    /// so there is no separate wake edge to fire).
    pub fn apply_retune(&self, retune: &EngineRetune) {
        self.engine.lock().apply_retune(retune);
    }
    /// The shared core arc (ADR-003 / ADR-006 D1+D2) — the `PyBot` handoff.
    /// Clones the `Arc` under the engine mutex; its identity stays pinned to
    /// the one the stage surface and pump reference (no swap surface).
    #[must_use]
    pub fn core(&self) -> Arc<StateLock<BotState>> {
        Arc::clone(self.engine.lock().core())
    }

    /// The session's path-object ADAPTER over this engine's path identity.
    ///
    /// The session's object registry installs this once, so a strategy asks
    /// the session for a canonical path and reaches the engine's `PathRegistry`
    /// through it. The engine keeps the id space, the dedup index, and the cap;
    /// the adapter is a view over them, so there is one path identity rather
    /// than one per consumer.
    #[must_use]
    pub fn session_path_objects(&self) -> Arc<dyn PathObjectAdapter> {
        Arc::new(super::path_objects::EnginePathObjects::new(Arc::clone(
            &self.engine,
        )))
    }

    /// Read the current pump-protocol phase: the session's pose, derived from
    /// the one data-carrying pose it owns. Operator legality lives in the
    /// [`crate::strategy_host::StrategyHost`] FSM, not here.
    #[must_use]
    pub fn current_phase(&self) -> PumpPhase {
        self.session
            .lock()
            .as_ref()
            .map_or(PumpPhase::Detached, |session| session.phase())
    }

    /// The packed streaming-delivery construction stance (smoke-boot probe).
    #[must_use]
    pub fn streaming_delivery_probe(&self) -> bool {
        self.engine.lock().cycle.streaming_delivery
    }

    /// Number of registered paths.
    #[must_use]
    pub fn path_count(&self) -> usize {
        path_count(&self.engine.lock())
    }

    /// Dedup hits counted registry-side.
    #[must_use]
    pub fn path_dedups(&self) -> u64 {
        path_dedups(&self.engine.lock())
    }

    /// The immutable per-hop pool refs of one registered path (the diagnostic
    /// read; cloned so no engine guard escapes the seam).
    #[must_use]
    pub fn path_pool_refs(&self, path_id: u64) -> Option<Vec<MixedPoolRef>> {
        self.engine
            .lock()
            .registry
            .get(path_id)
            .map(|path| path.pools.clone())
    }

    /// Read the last solved results + block.
    #[must_use]
    pub fn latest_results(&self) -> (HashMap<u64, ClampReport>, u64) {
        latest_results(&self.engine.lock())
    }

    /// Set the registered-path cap. `None` = unlimited.
    pub fn set_path_cap(&self, cap: Option<usize>) {
        set_path_cap(&mut self.engine.lock(), cap);
    }

    /// Register a mixed path, returning `(path_id, created)` — `created` is
    /// the registry-growth signal the driver's crawl uses for dedup accounting.
    ///
    /// # Errors
    /// Propagates the typed registration refusal (invalid hop / full registry).
    pub fn register_path(&self, hops: Vec<PoolHop>) -> Result<(u64, bool), PathRegistrationError> {
        let mut engine = self.engine.lock();
        let before = path_count(&engine);
        let path_id = register_path(&mut engine, hops)?;
        Ok((path_id, path_count(&engine) != before))
    }

    /// Register a path and eagerly solve it (same `(path_id, created)` shape).
    ///
    /// # Errors
    /// Propagates the typed registration refusal.
    pub fn register_and_solve_path(
        &self,
        hops: Vec<PoolHop>,
    ) -> Result<(u64, bool), PathRegistrationError> {
        let mut engine = self.engine.lock();
        let before = path_count(&engine);
        let path_id = register_and_solve_path(&mut engine, hops)?;
        Ok((path_id, path_count(&engine) != before))
    }

    /// De-register a path. Returns `true` if it existed.
    pub fn deregister_path(&self, path_id: u64) -> bool {
        deregister_path(&mut self.engine.lock(), path_id)
    }

    /// Resolve and solve all registered paths (cold-start / test sync entry).
    pub fn solve_all_paths(&self, block_number: u64) {
        solve_all_paths(&mut self.engine.lock(), block_number);
    }

    /// Set the last processed block manually (post-backfill).
    pub fn set_last_processed_block(&self, block: u64) {
        set_last_processed_block(&mut self.engine.lock(), block);
    }

    /// Set the V3/V4 buffered-event max age (`None` = no expiry).
    pub fn set_event_buffer_max_age(&self, max_age: Option<u64>) {
        set_event_buffer_max_age(&mut self.engine.lock(), max_age);
    }

    /// Flush all buffered V3/V4 liquidity events.
    pub fn flush_event_buffer(&self) {
        flush_event_buffer(&mut self.engine.lock());
    }

    /// Number of pools the V2 solve lane admits (the reserve-pair family's
    /// volatile designs — V2 + Aerodrome volatile; ADR-059 D6).
    #[must_use]
    pub fn reserve_pair_pool_count(&self) -> usize {
        reserve_pair_pool_count(&self.engine.lock())
    }

    /// Number of registered V3 pools.
    #[must_use]
    pub fn v3_pool_count(&self) -> usize {
        v3_pool_count(&self.engine.lock())
    }

    /// Number of registered V4 pools.
    #[must_use]
    pub fn v4_pool_count(&self) -> usize {
        v4_pool_count(&self.engine.lock())
    }

    /// Snapshot the engine-owned state for every hop in `path_id` (diagnostic).
    #[must_use]
    pub fn diagnostic_path_state(&self, path_id: u64) -> Option<DiagnosticPathState> {
        super::diagnostic::diagnostic_path_state(&self.engine.lock(), path_id)
    }

    /// Resolve `path_id` to its encoder `PathInfo` projection.
    #[must_use]
    pub fn path_info_for(&self, path_id: u64) -> Option<Result<PathInfo, PathInfoBuildError>> {
        super::path_info::path_info_for(&self.engine.lock(), path_id)
    }

    /// Read the current state nonce for every hop in `path_id`.
    #[must_use]
    pub fn path_nonces_for(&self, path_id: u64) -> Option<Vec<u64>> {
        super::path_info::path_nonces_for(&self.engine.lock(), path_id)
    }

    /// Quote one registered path's FIXED input at ONE block — the core's
    /// exact-input quote interface.
    ///
    /// The answer is the per-hop amount vector the input produces plus the
    /// anchor's block context, derived by each family's own owner: a
    /// reserve-pair hop through the production pool math over that pair's
    /// reserves AT `block` (the snapshot when it was taken there, otherwise the
    /// pair's own `getReserves()`), a V3/V4 hop through the chain's canonical
    /// quoter at `block` (a V4 hop carrying its whole pool key, hook included).
    ///
    /// The engine lock is held only for the plan (one core read), never across
    /// the quoter awaits, so a slow node never blocks the pump.
    ///
    /// # Errors
    ///
    /// [`ExactInputQuoteError`]: the path is unregistered, a hop's pool is
    /// unregistered, a hop has no exact-input arm, the in-process math refuses a
    /// hop, a reserve-pair hop's reserves at `block` cannot be read or do not fit
    /// its `uint112` fields, the canonical quoter refuses a hop, or the anchor's
    /// block context cannot be read.
    pub async fn quote_exact_input_path<T: ProbeQuoteTransport>(
        &self,
        transport: &T,
        path_id: u64,
        amount_in: alloy::primitives::U256,
        block: u64,
    ) -> Result<ExactInputQuote, ExactInputQuoteError> {
        let plan = {
            let engine = self.engine.lock();
            super::path_info::exact_input_quote_plan(&engine, path_id, block)?
        };
        super::probe_quote::quote_exact_input_hops(&plan, transport, amount_in).await
    }

    /// The session's apply-time relevance inputs: every registered path,
    /// projected, at ONE registry revision (the design's
    /// `EngineStages::session_relevance()`).
    ///
    /// The caller is the session's `HeadRelevanceSource` adapter
    /// (`degenbot_simulation::sim::evm2::bal_heads`), which adds the deployment
    /// facts and lets the BAL pipeline derive the address set once per revision.
    /// The ADDRESSES are not derived here because `path_relevance_addresses` is
    /// `degenbot-simulation`'s single statement of which addresses a path names,
    /// and that crate depends on this one — so this surface hands the projection
    /// up and the derivation happens there.
    ///
    /// # Lock discipline
    ///
    /// One engine hold, and one core read lock inside it (engine-then-core, the
    /// established order): the registered set and the revision it is reported at
    /// cannot be read apart, so a registration landing mid-call is either in
    /// both or in neither.
    #[must_use]
    pub fn session_relevance(&self) -> SessionRelevancePaths {
        super::path_info::session_paths(&self.engine.lock())
    }

    /// Set the delivery profit thresholds.
    pub fn set_profit_thresholds(
        &self,
        min_profit: alloy::primitives::U256,
        max_profit: alloy::primitives::U256,
    ) {
        set_profit_thresholds(&mut self.engine.lock(), min_profit, max_profit);
    }

    /// Install the inline-sim hook (construction-time wiring).
    pub fn set_inline_simulator(&self, sim: Arc<dyn InlineSimulator>) {
        self.engine.lock().cycle.inline_sim = Some(sim);
    }

    /// Install the finalist re-quote tier (ADR-090 H3; construction-time
    /// wiring, exactly like [`Self::set_inline_simulator`]).
    pub fn set_hooked_leg_requote(&self, requote: Arc<dyn HookedLegReQuote>) {
        self.engine.lock().cycle.hooked_leg_requote = Some(requote);
    }

    /// Install the accepted-head consumer (construction-time wiring, exactly
    /// like [`Self::set_inline_simulator`]).
    ///
    /// The sink sees every head the pump accepts and nothing else; it is called
    /// from the header arm, so it must hand any provider work to a task. An
    /// uninstalled sink is the shipped posture and makes the poke a hard no-op.
    pub fn install_canonical_head_sink(&self, sink: Arc<dyn CanonicalHeadSink>) {
        *self.canonical_head_sink.lock() = Some(sink);
    }

    /// The installed accepted-head consumer, when the composition installed one
    /// (a test-visible accessor for the construction-time wiring).
    #[must_use]
    pub fn canonical_head_sink(&self) -> Option<Arc<dyn CanonicalHeadSink>> {
        self.canonical_head_sink.lock().clone()
    }

    /// Close the delivery channels — the result-batch stream and the block
    /// clock — so a pending receiver observes the natural end-of-stream
    /// exactly once (the end-of-stream contract owned by
    /// `DeliveryLifecycle` + the block-clock pipe). Idempotent: a later
    /// close is a quiet no-op and a post-close send reports not-sent.
    ///
    /// The block pump calls this from `PumpControl::on_pump_ended` when the
    /// live loop terminates cooperatively; the public `EngineDriver::close`
    /// calls it too, because an aborted pump task never reaches the loop end
    /// (ADR-050 D3/D6, ADR-093 D2).
    pub fn close_delivery_channels(&self) {
        self.engine.lock().delivery.lifecycle.close();
    }

    /// Final `WalkMemo` stats drain at engine teardown: `EngineDriver::close`
    /// calls this AFTER the pump task is down — no further cycle can advance
    /// an epoch, so the LAST epoch's counters have no boundary left to flush
    /// them and are drained here instead. Inert unless the memo recorded
    /// activity (disabled memos and quiet epochs emit nothing); observation
    /// only, never fails the stop.
    pub(crate) fn drain_walk_memo_final(&self) {
        walk_telemetry::final_drain(self.engine.lock().cycle.scope.walk_memo());
    }

    /// The engine's solve cycle — the behavior port of the dissolved
    /// `EngineHandle::solve_dirty` hold/spans/sidecar logic, verbatim.
    ///
    /// ADR-046: this is the **cycle surface** on `EngineStages`
    /// (the solve entry that deliberately bypasses pump semantics). The
    /// driver arrives via `StageHandlers::on_solve`; the stage-span and
    /// detached-sidecar unit-test harnesses drive it directly. The
    /// buffered-event expiry runs HERE, under this call's held engine lock,
    /// ahead of `SolveCycle::run_epoch`.
    pub(crate) fn run_solve_cycle(
        &self,
        ticket: CycleTicket,
        lineage: impl Into<BlockLineage>,
        metadata: &BlockMetadata,
    ) -> CycleOutcome {
        // The lineage the solve span hangs from: the epoch's own captured
        // block span, handed in by the driver (a bare block number is an
        // unattached lineage — the span is then a deliberate root, never a
        // guessed ancestor).
        let lineage = lineage.into();
        let block = lineage.block();
        // span-gate lineage preserved verbatim from the
        // dissolved wrapper: one Jaeger node for dirty solves, none for the
        // ~2µs empty pass, gate + work under ONE mutex acquisition.
        let mut engine =
            hotpath::measure_block!("EngineStages::solve.probe_lock", self.engine.lock());
        if ticket.is_empty() {
            // Kept for inner bookkeeping parity (last_processed_block et al)
            // plus the pre-cycle expiry; provably cannot consume dirt under
            // this continuous hold.
            let outcome = run_engine_cycle(&mut engine, ticket, block, metadata);
            drop(engine);
            self.spawn_detached_sidecar_if_pending();
            return outcome;
        }
        let span = tracing::info_span!(
            "degenbot.arb.solve",
            block.number = block,
            chain_id = tracing::field::Empty,
            block_hash = tracing::field::Empty,
            parent_block_hash = tracing::field::Empty,
            cycle.solve_block = tracing::field::Empty,
            // Cold-start trace: the dispatch arm ("detached" |
            // "skipped_empty" | "shed"), recorded at the machine's begin_cycle
            // verdict (or the admission shed) in the solve cycle.
            cycle.arm = tracing::field::Empty,
        );
        // Exact ancestry, from the value the driver handed in: the solve span
        // hangs off ITS OWN epoch's block span, never a neighbouring block's.
        crate::telemetry::attach_lineage(&span, &lineage);
        let _guard = span.enter();
        // Solve duration + registered-path gauge (dirty solves only).
        let solve_start = std::time::Instant::now();
        // The typed cycle outcome flows out of the engine and
        // attributes the span + the duration/hold histograms below.
        let cycle_outcome;
        {
            crate::instruments::record(crate::instruments::CensusEvent::RegisteredPaths {
                count: u64::try_from(path_count(&engine)).unwrap_or(u64::MAX),
            });
            hotpath::gauge!("engine_registered_paths").set(f64::from(
                u32::try_from(path_count(&engine)).unwrap_or(u32::MAX),
            ));
            // The solve cycle must not pin a shared
            // pump-runtime worker while it runs. Seam #4: under the
            // detached stance the engine Mutex hold collapses to enqueue end
            // (µs); the in-cycle arm is the backpressure safety valve only.
            //
            // Not `degenbot_core::runtime::bridged_block_on`: that helper
            // drives a future, and the cycle is synchronous CPU work with
            // nothing to await. Parking the worker for CPU is the reason
            // here, and the no-runtime case deliberately runs inline instead
            // of asserting a multi-threaded ambience.
            let hold_start = std::time::Instant::now();
            cycle_outcome = if is_multi_thread_runtime() {
                tokio::task::block_in_place(|| {
                    run_engine_cycle(&mut engine, ticket, block, metadata)
                })
            } else {
                run_engine_cycle(&mut engine, ticket, block, metadata)
            };
            // Surface the cycle's anchored block on the span, plus the exact
            // identity the solve resolved (hashes as span ATTRIBUTES only).
            span.record(
                "cycle.solve_block",
                engine.cycle.cursor.coordinates().results_block,
            );
            crate::telemetry::record_anchor_fields(
                &span,
                engine.cycle.cursor.coordinates().results_anchor,
            );
            // Cold-start trace: attribute the cycle arm from the
            // typed OUTCOME, never a post-hoc engine stash.
            let _ = record_cycle_arm_telemetry(&span, cycle_outcome.arm_label());
            // Keep the outcome's full typed record live at the
            // consumer seam (the census is the same resolve counts the cycle
            // already emitted; the solved-block is the cycle's anchor).
            let _ = cycle_outcome.solved_block();
            let _ = cycle_outcome.census;
            crate::instruments::record(crate::instruments::CensusEvent::SolveMutexHeld {
                secs: hold_start.elapsed().as_secs_f64(),
                arm: cycle_outcome.arm_label(),
            });
            // spawn the detached merge sidecar at the FIRST
            // detached enqueue (rx take + spawn atomic under the held guard).
            // THE ONE spawn — the machine owns the census register +
            // named thread + loud abort; this site only takes the parked rx.
            if let Some(merge_rx) = engine.cycle.detached_cycle.take_merge_rx() {
                super::detached_cycle::spawn_merge_sidecar(&self.engine, merge_rx);
            }
        }
        crate::instruments::record(crate::instruments::CensusEvent::SolveCycleRan {
            secs: solve_start.elapsed().as_secs_f64(),
            arm: cycle_outcome.arm_label(),
        });
        crate::instruments::record(crate::instruments::CensusEvent::SolveCycleDirty);
        cycle_outcome
    }
    /// if the empty-affected solve path took the parked
    /// Receiver tradeoff, the sidecar spawn happens here instead.
    /// THE ONE spawn — the machine owns it (the take-once rides the
    /// machine; the census/thread/abort body is `spawn_merge_sidecar`).
    fn spawn_detached_sidecar_if_pending(&self) {
        let Some(merge_rx) = self.engine.lock().cycle.detached_cycle.take_merge_rx() else {
            return;
        };
        super::detached_cycle::spawn_merge_sidecar(&self.engine, merge_rx);
    }
}
/// One solve cycle under the caller's held engine lock: the pre-cycle
/// buffered-event expiry (relocated from the deleted
/// `event_routing.rs::solve_dirty` prologue), the machine's `run_epoch`, and the
/// processed-cursor stamp.
///
/// The expiry core write runs FIRST, ahead of `run_epoch`,
/// under the SAME engine lock — the engine-then-core nesting is
/// byte-identical to the retired engine method (never takes the engine lock
/// while holding the core lock).
///
/// the cycle ticket arrives from the block's `EpochDelta` (the draw the
/// stage surface's `on_resolve` hook ran) and the epoch consumes it; no
/// engine-local dirty-set intake remains.
///
/// Carry (the doc that lived on the deleted
/// `rebuild_and_solve_affected`): re-resolve and re-solve only paths that
/// contain updated pools, using the `pool_to_paths` reverse index to
/// identify `affected_path_ids`; unaffected paths carry their previous
/// results forward.
///
/// # Panics
/// When the merged drain's outcome accounting undercounts (exactness fuse): the cycle thread fails loudly, never silently mis-sizes.
fn run_engine_cycle(
    engine: &mut ArbitrageEngine,
    ticket: CycleTicket,
    block_number: u64,
    metadata: &BlockMetadata,
) -> CycleOutcome {
    expire_buffered_events(engine, block_number);
    let outcome = engine.cycle.run_epoch(
        ticket,
        block_number,
        metadata,
        &engine.registry,
        &mut engine.delivery,
    );
    // monotone advance on the block cursor.
    engine.cycle.cursor.advance_processed(block_number);
    outcome
}
/// Expire stale buffered events in the V3/V4 buffers (ADR-003: both now live
/// on `BotState`) — the relocation of the retired
/// `event_routing.rs::solve_dirty` prologue.
///
/// these `core.write()` calls ran uninstrumented and own a
/// ~2.8-3.1s window of every engine mutex hold (`solve_duration` p95
/// 4.85s vs the rebuild-cycle internal p95 of 0.46s; Jaeger children
/// sum to <0.5s of a 3.1-3.3s solve span).
///
/// With the cockpit default (`max_age=None`) the expiry is a
/// provable no-op (`expire()` early-returns: "If `max_age` is `None`",
/// `liquidity_event_buffer.rs`) - and each write still bought a ~2.9s
/// writer-queue slot under the block-apply stream (lock WAIT p90
/// 2.76-3.03s, work 0us in 4,298/4,298 samples). Skip lock-free when
/// expiry is not configured (read from the retune value).
fn expire_buffered_events(engine: &ArbitrageEngine, block_number: u64) {
    if engine.event_buffer_expiry_enabled {
        let (v3_lock_wait_us, v3_work_us) = expire_buffered_telemetry(engine, "v3", |core| {
            core.concentrated_liquidity_mut()
                .expire_v3_buffered(block_number);
        });
        let (v4_lock_wait_us, v4_work_us) = expire_buffered_telemetry(engine, "v4", |core| {
            core.concentrated_liquidity_mut()
                .expire_v4_buffered(block_number);
        });
        diag!(
            domain = solver,
            block_number,
            expire_v3_lock_wait_us = v3_lock_wait_us,
            expire_v3_work_us = v3_work_us,
            expire_v4_lock_wait_us = v4_lock_wait_us,
            expire_v4_work_us = v4_work_us,
            "buffered-event expiry (pre-cycle) complete"
        );
    } else {
        diag!(
            domain = solver,
            block_number,
            expiry_enabled = false,
            "buffered-event expiry skipped (max_age unset)"
        );
    }
}
/// One buffered-event expiry round under its own `degenbot.arb.expire`
/// span, split into lock-WAIT (time to acquire the core write lock -
/// contention with the pump apply loop / Python bridge) vs expiry WORK
/// (the expire pass itself under the held lock). Returns microseconds
/// for the aggregated pre-cycle event.
///
/// Byte-stable telemetry per ADR-043: same span name, `kind` dimension, and
/// `lock_wait_us`/`expire_work_us` fields as the retired engine method.
fn expire_buffered_telemetry(
    engine: &ArbitrageEngine,
    kind: &'static str,
    expire: impl FnOnce(&mut degenbot_substrate::BotState),
) -> (u64, u64) {
    use std::time::Instant;
    let span = tracing::info_span!(
        target: "degenbot::solver",
        "degenbot.arb.expire",
        kind,
        lock_wait_us = tracing::field::Empty,
        expire_work_us = tracing::field::Empty,
    );
    let ctx = span.enter();
    let lock_t0 = Instant::now();
    let mut core = engine
        .core
        .write_at(degenbot_substrate::state_lock::LockSite::Solver);
    let lock_wait_us = u64::try_from(lock_t0.elapsed().as_micros()).unwrap_or(u64::MAX);
    let work_t0 = Instant::now();
    expire(&mut core);
    let expire_work_us = u64::try_from(work_t0.elapsed().as_micros()).unwrap_or(u64::MAX);
    drop(core);
    drop(ctx);
    span.record("lock_wait_us", lock_wait_us);
    span.record("expire_work_us", expire_work_us);
    (lock_wait_us, expire_work_us)
}
// the sidecar's thread name + census row + the ONE spawn moved
// into the machine — `detached_cycle::{merge_sidecar_thread_name,
// merge_sidecar_census_entry, spawn_merge_sidecar}` (byte-identical
// naming and census row).
/// Is the caller inside an ambient multi-thread tokio runtime? `block_in_place`
/// is only valid there; a current-thread runtime or no runtime runs inline.
///
/// The cycle the gate guards is synchronous CPU work, not a future, so the
/// core bridge that owns the future-driving hazard does not apply and this
/// must not borrow its assert.
fn is_multi_thread_runtime() -> bool {
    tokio::runtime::Handle::try_current()
        .is_ok_and(|handle| handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread)
}
impl StageHandlers for EngineStages {
    /// Quiesced row: the machine classifies completeness (tombstone vs
    /// settle) — the engine takes no action; the solve cycle the quiesce
    /// arms is the driver's drained-settle gate below.
    fn on_streaming_complete(
        &self,
        _work: &crate::bot_core::stage_handlers::StreamingComplete<'_>,
    ) -> Result<QuiesceOutcome, StageError> {
        Ok(QuiesceOutcome {
            verdict: crate::bot_core::stage_handlers::QuiesceVerdict::Settled,
        })
    }
    /// Resolved row: consume the epoch ledger's touched keys ONCE (the
    /// The take preserves the retired `DirtySets::take_all` semantics;
    /// keys recorded while this drain runs land in the NEXT cycle).
    ///
    /// Under the construction-stamped admission stance this is a
    /// capacity-modulated DRAW — `budget = max(0, target − in-flight)` KEYS,
    /// freshest-first, the overflow RETAINED for a later cycle (carry). A zero
    /// budget draws nothing; the engine's solve cycle then sheds. The same
    /// site prunes carried keys older than `head − W` (the retention window)
    /// and counts the expiry. Lock order: the engine mutex is taken first and
    /// the ledger mutex inside `expire_older_than`/`draw_freshest` is the
    /// inner lock — never the reverse.
    ///
    /// THIS is the SINGLE consumption decision (F3). The zero-budget
    /// verdict rides the returned ticket, which the Resolved row carries into
    /// the same cycle's dispatch — no engine stash holds it, so no later call
    /// can read it. The stage machine drives Resolved -> Solved sequentially
    /// on the driver thread, and the row's take-once slot admits exactly one
    /// Solved pass.
    fn on_resolve(&self, work: &Resolve<'_>) -> Result<AffectedPaths, StageError> {
        let mut engine = self.engine.lock();
        // The admission draw is the cycle's `draw` (engine mutex
        // held, ledger mutex inner - order unchanged).
        let ticket = engine.cycle.draw(work.delta, work.ctx.block());
        drop(engine);
        Ok(AffectedPaths::drawn(ticket))
    }
    /// Solved row: the engine's solve cycle over the affected keys. The
    /// in-process simulation (ADR-019) and the gate (ADR-040) run INSIDE
    /// this engine cycle (`run_epoch` → solver dispatch + inline sim);
    /// results stream on the delivery channel, not on the hook return.
    fn on_solve(&self, work: &Solve) -> Result<SolveOutcome, StageError> {
        // The cycle's typed outcome carries the anchor epoch it solved; pack
        // that cursor fact onto the Solved row's outcome so the driver can
        // derive the engine cursor from the product rather than re-poking
        // the seam after the hook returns.
        // The row yields its ticket exactly once: the epoch consumes it here,
        // so a second Solved pass over this Resolved row fails loudly.
        let ticket = work.paths.take_ticket();
        let outcome = self.run_solve_cycle(ticket, &work.lineage, work.ctx.metadata());
        Ok(SolveOutcome {
            candidates: Vec::new(),
            solved: Epoch::at(outcome.solved_block()),
        })
    }
    /// Simulated row: in-process evm2 simulation ran inside the Solved
    /// cycle (the engine's sole-executor posture is a property of the
    /// cycle, not a separate pass). No engine action.
    fn on_simulate(&self, _work: &Simulate) -> Result<SimulateOutcome, StageError> {
        Ok(SimulateOutcome::default())
    }
    /// Gated row: the deliver/reject verdicts are produced inside the
    /// Solved cycle's gate (ADR-040). No engine action.
    fn on_gate(&self, _work: &GateWork) -> Result<GateOutcome, StageError> {
        Ok(GateOutcome::default())
    }
    /// Published row: the delivery-to-Python edge — flush the debounced
    /// result batch (delivery/submission/Python are sinks at THIS edge,
    /// not seams in front of the engine).
    fn on_publish(&self, work: &Publish) -> Result<PublishOutcome, StageError> {
        // The debounced batch flush (the former send_result_batch one-line
        // delegation, inlined at its ONE stage caller).
        compute_diff_and_send(&mut self.engine.lock(), work.ctx.metadata());
        Ok(PublishOutcome::default())
    }
    /// Finalized row: the boundary catch — advance + terminal publish, no
    /// solve cycle.
    fn on_finalize(&self, work: &Finalize) -> Result<FinalizeOutcome, StageError> {
        // The guarded boundary advance + terminal publish, inlined from the
        // retired ArbitrageEngine::finalize_block . The
        // block > last_solved_block guard lives on the cursor
        // (BlockCursor::finalize); the terminal publish rides the same
        // guard. Bookkeeping-only: this method NEVER runs a solve cycle.
        let mut engine = self.engine.lock();
        if engine.cycle.cursor.finalize(work.ctx.block()) {
            compute_diff_and_send(&mut engine, work.ctx.metadata());
        }
        // Authoritative per-family apply split: hotpath labels do
        // not aggregate reliably in impl_type mode, so the atomics summarize
        // per block here. Format: calls:us per family.
        let (apply_calls, apply_us) = degenbot_substrate::apply_telemetry::snapshot_reset();
        if apply_calls.iter().any(|&c| c > 0) {
            let mut parts = Vec::with_capacity(5);
            for i in 0..5 {
                if apply_calls[i] > 0 {
                    parts.push(format!(
                        "{}={}:{}us",
                        degenbot_substrate::apply_telemetry::FAMILY_NAMES[i],
                        apply_calls[i],
                        apply_us[i] / 1_000
                    ));
                }
            }
            diag!(domain = solver, block_number = work.ctx.block(),
                apply.block_us = apply_us.iter().sum::<u128>() / 1_000,
                apply.families = %parts.join(","),
                "block family split"
            );
        }
        drop(engine);
        Ok(FinalizeOutcome {
            cutoff: work.ctx.epoch(),
        })
    }
    /// `Rewind` row: the machine owns the unwind (epoch seq bump, stale
    /// contexts fail fast); pool restoration is the event-driven
    /// `ReorgCoordinator` per-log path, not a stage hook. Echoes the target.
    fn on_rewind(&self, work: &Rewind) -> Result<RewindOutcome, StageError> {
        Ok(RewindOutcome {
            restored_to: work.to_epoch,
        })
    }
}
/// ADR-046: the driver-facing control seam, split OFF `StageHandlers` so the
/// stage trait carries only the eight pure hooks. `EngineStages` implements
/// both; the pump injects both Arcs at construction.
impl PumpControl for EngineStages {
    fn has_dirty_paths(&self) -> bool {
        !self.delta.is_empty()
    }
    fn set_last_solved_block(&self, solved: Epoch) {
        // Machine-direct poke (the lifecycle engine twin is retired) —
        // monotone solved-boundary advance.
        self.engine
            .lock()
            .cycle
            .cursor
            .advance_solved_boundary(solved.block());
    }
    fn set_solve_anchor(&self, anchor: Epoch) {
        // Machine-direct poke: monotone solve-anchor advance. The resume seed is
        // a settled boundary, not a state-head floor, so the stamp is exactly
        // `anchor.block()`; it carries the exact identity only when the state
        // view already names that block.
        let mut engine = self.engine.lock();
        let stamp = {
            let core = engine
                .core
                .read_at(degenbot_substrate::state_lock::LockSite::Solver);
            crate::bot_core::solve_anchor::SolveAnchor::at(anchor.block())
                .with_state_identity(&core)
        };
        engine.cycle.cursor.advance_solved(&stamp);
    }
    fn record_logs_this_block(&self) {
        // Machine-direct poke: record at least one forward log this block.
        self.engine.lock().cycle.cursor.record_logs();
    }
    fn last_processed_block(&self) -> Option<Epoch> {
        last_processed_block(&self.engine.lock()).map(Epoch::at)
    }
    fn notify_block(&self, block: u64, metadata: &BlockMetadata) {
        // Direct, non-FIFO dispatch: one send per accepted header, never
        // queued behind solver work (B2). NOT taking the engine lock.
        let notification = BlockNotification {
            number: block,
            timestamp: metadata.timestamp,
            base_fee_per_gas: metadata.base_fee_per_gas,
            gas_used: metadata.gas_used,
            gas_limit: metadata.gas_limit,
        };
        // The session stream's Block arm: the header edge is the one place a
        // block becomes visible, so the clock and the batches can never
        // disagree. Publishing it through the ordered door is what ADMITS this
        // block's batches — a `Batch(N)` written while the door's clock is
        // behind `N` is refused by name, so `Block(N)` precedes every
        // `Batch(N)` by the channel's own rule rather than this task's call
        // order (ADR-093 D5).
        self.session_events.send_block(notification);
    }
    fn on_canonical_head(&self, head: &ChainAnchor) {
        // The chain fact, forwarded to the session's one head consumer. The
        // guard is dropped before the call: a sink is a foreign consumer and
        // must never run under this surface's lock.
        let sink = self.canonical_head_sink.lock().clone();
        if let Some(sink) = sink {
            sink.on_canonical_head(*head);
        }
    }
    fn on_pump_ended(&self) {
        // The live loop returned without a `Stop`: the table's `Running ->
        // Ended` edge, published here so `current_phase()` stops claiming a
        // pump that is gone. A session already tearing down owes only
        // `StopCompleted`, so the edge is refused there and the pose stays
        // `Stopping` — `close()` owns that landing.
        let session = self.session();
        match session.as_deref().map(PumpSession::pump_exited) {
            None => {
                diag!(
                    domain = solver,
                    "EngineStages: a pump ended on a stage surface with no session attached"
                );
            }
            Some(verdict) => match verdict {
                Ok(advance) => diag!(
                    domain = solver,
                    from = %advance.from,
                    to = %advance.to,
                    "EngineStages: the live loop ended; the session pose follows the table"
                ),
                Err(decline) => op_warn!(
                    domain = solver,
                    %decline,
                    "EngineStages: the live loop ended outside a running pose; teardown owns the landing"
                ),
            },
        }
        op_error!(domain = solver, "EngineStages: pump ended - closing the block-clock pipe + engine delivery channels; the Python block/result streams now end so the bot fails loudly"
        );
        self.close_delivery_channels();
    }
}
#[cfg(test)]
mod fleet_stance_tests {
    //! The merge sidecar hosted as the fleet `Merge` role — ONE posture.
    // the naming/census fns moved into the machine; the pins
    // (byte-identical naming + census row) stay right here.
    use crate::arb_engine::detached_cycle::{
        merge_sidecar_census_entry, merge_sidecar_thread_name,
    };
    /// Under `fleet.stance=fleet` the sidecar runs as the pinned `Merge`
    /// role: the role's greppable thread-name pattern and the fleet merge
    /// census row (exactly one seat).
    #[test]
    fn fleet_stance_hosts_the_sidecar_as_the_merge_role() {
        let name = merge_sidecar_thread_name();
        assert_eq!(
            name, "work-fleet-merge-1",
            "role.thread_name() with the seat index"
        );
        let row = merge_sidecar_census_entry();
        assert_eq!(row.resource, "fleet_merge_slots");
        assert_eq!(row.thread_name, "work-fleet-merge-{n}");
        assert_eq!(row.count, 1);
    }
    /// There is no legacy posture — every construction hosts the sidecar as
    /// the fleet `Merge` role, byte-identical to the fleet arm.
    #[test]
    fn every_construction_hosts_the_sidecar_as_the_merge_role() {
        let name = merge_sidecar_thread_name();
        assert_eq!(
            name, "work-fleet-merge-1",
            "the historical legacy identity is retired: every sidecar is \
             the pinned Merge seat"
        );
        let row = merge_sidecar_census_entry();
        assert_eq!(row.resource, "fleet_merge_slots");
        assert_eq!(row.thread_name, "work-fleet-merge-{n}");
        assert_eq!(row.count, 1);
    }
}
// ======================================================================
// The pump-ended loud close must survive every seam refactor: a silent
// close would hide a dead delivery channel.
// ======================================================================
#[cfg(test)]
mod candidate2_seam_pins {
    use std::sync::Arc;
    /// Minimal `tracing_subscriber::Layer` that records ERROR events
    /// (target + message). Same pattern as the `ReorgSpanCapture` layer in
    /// `block_pump.rs` tests: a real subscriber through
    /// `tracing::subscriber::with_default`, not a mocked logger, so the pin
    /// observes the actual `op_error!` dispatch.
    #[derive(Clone, Default)]
    struct LoudCloseCapture {
        events: Arc<std::sync::Mutex<Vec<(String, String)>>>,
    }
    impl LoudCloseCapture {
        fn saw_loud_close(&self) -> bool {
            self.events
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .any(|(target, message)| {
                    target.contains("solver") && message.contains("pump ended")
                })
        }
    }
    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for LoudCloseCapture {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _ctx: tracing_subscriber::layer::Context<'_, S>,
        ) {
            if *event.metadata().level() != tracing::Level::ERROR {
                return;
            }
            let mut visitor = degenbot_core::log_capture::MessageVisitor::default();
            event.record(&mut visitor);
            let message = visitor.into_message().unwrap_or_default();
            self.events
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push((event.metadata().target().to_string(), message));
        }
    }
    /// The `EngineStages` pump-ended close emits the `op_error!` loud-close
    /// log (the log rides the `StageHandlers::on_pump_ended` hook); a silent
    /// close would turn this red.
    #[test]
    fn candidate2_enginestages_pump_ended_logs_loudly() {
        use tracing_subscriber::layer::SubscriberExt;
        let stages = super::EngineStages::new(
            Arc::new(parking_lot::Mutex::new(super::ArbitrageEngine::new())),
            Arc::new(degenbot_substrate::EpochDelta::new(0u64)),
        );
        let capture = LoudCloseCapture::default();
        let subscriber = tracing_subscriber::registry().with(capture.clone());
        tracing::subscriber::with_default(subscriber, || {
            crate::bot_core::PumpControl::on_pump_ended(&stages);
        });
        assert!(
            capture.saw_loud_close(),
            "EngineStages::on_pump_ended must emit the op_error loud-close log"
        );
    }

    /// The accepted-head poke reaches the session's installed consumer and
    /// nothing else: with no sink installed it is a hard no-op (the shipped
    /// posture — a session that requests no head storage), and with one
    /// installed the exact `(number, hash, parent_hash)` triple arrives.
    #[test]
    fn the_canonical_head_poke_reaches_the_installed_sink_and_no_other() {
        use crate::bot_core::PumpControl;
        use degenbot_core::canonical_head::{CanonicalHeadSink, ChainAnchor};
        use std::sync::Mutex;

        #[derive(Default)]
        struct RecordingSink {
            heads: Mutex<Vec<ChainAnchor>>,
        }
        impl CanonicalHeadSink for RecordingSink {
            fn on_canonical_head(&self, head: ChainAnchor) {
                self.heads
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(head);
            }
        }

        let stages = super::EngineStages::new(
            Arc::new(parking_lot::Mutex::new(super::ArbitrageEngine::new())),
            Arc::new(degenbot_substrate::EpochDelta::new(0u64)),
        );
        // The fixture names every identity field, so the fallible constructor
        // cannot refuse it; the match keeps the failure loud without an
        // `expect`/`unwrap` this module's lint denies.
        let head = match ChainAnchor::new(
            1,
            21_500_000,
            alloy::primitives::B256::new([0xaa; 32]),
            alloy::primitives::B256::new([0x99; 32]),
        ) {
            Ok(head) => head,
            Err(error) => unreachable!("the fixture head carries every identity field: {error}"),
        };

        // Uninstalled: the poke is a no-op, not a fallback consumer.
        assert!(stages.canonical_head_sink().is_none());
        PumpControl::on_canonical_head(&stages, &head);

        let sink = Arc::new(RecordingSink::default());
        stages.install_canonical_head_sink(sink.clone());
        PumpControl::on_canonical_head(&stages, &head);

        assert_eq!(
            *sink
                .heads
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            vec![head],
            "the session's one sink sees each accepted head exactly once, unaltered"
        );
    }
}
// ======================================================================
// Pin for the construction-injected epoch ledger.
// Written against the TARGET contract; production code is NOT changed.
// ======================================================================
#[cfg(test)]
mod construction_ledger_pins {
    use std::sync::Arc;
    /// `EngineStages` takes the ONE Bot-owned ledger at construction. The
    /// injected Arc IS the handle the stage surface reads
    /// (`PumpControl::has_dirty_paths`) — recording into it is visible
    /// through the stage surface.
    #[test]
    fn construction_injects_the_one_ledger() {
        let delta = Arc::new(degenbot_substrate::EpochDelta::new(0u64));
        let stages = super::EngineStages::new(
            Arc::new(parking_lot::Mutex::new(super::ArbitrageEngine::new())),
            Arc::clone(&delta),
        );
        assert!(
            !crate::bot_core::PumpControl::has_dirty_paths(&stages),
            "a fresh injected ledger is empty"
        );
        delta.record_affected(degenbot_pools::solve::HopType::V2, 1u64, 1u64);
        assert!(
            crate::bot_core::PumpControl::has_dirty_paths(&stages),
            "the injected ledger must be the one the stage surface reads"
        );
    }
}
// ======================================================================
// The phase projection must unwind WITH the pump, never outlive it.
// ======================================================================

#[cfg(test)]
#[expect(clippy::expect_used)]
mod phase_projection_tests {
    use super::EngineStages;
    use crate::arb_engine::pump_session::{PumpEvent, PumpPhase, PumpSession};
    use std::sync::Arc;

    /// A stage surface with a session installed, exactly as the driver's
    /// composition installs one.
    fn stages_with_session() -> (EngineStages, Arc<PumpSession>) {
        let stages = EngineStages::new(
            Arc::new(parking_lot::Mutex::new(super::ArbitrageEngine::new())),
            Arc::new(degenbot_substrate::EpochDelta::new(0u64)),
        );
        let (tx, _rx) = tokio::sync::watch::channel(false);
        let session = Arc::new(PumpSession::new(tx));
        stages.install_session(Arc::clone(&session));
        (stages, session)
    }

    /// A stage surface with NO session reads `Detached`: there is no second
    /// projection to fall out of step with a session it does not have.
    #[test]
    fn a_stages_surface_without_a_session_reads_detached() {
        let stages = EngineStages::new(
            Arc::new(parking_lot::Mutex::new(super::ArbitrageEngine::new())),
            Arc::new(degenbot_substrate::EpochDelta::new(0u64)),
        );
        assert_eq!(stages.current_phase(), PumpPhase::Detached);
    }

    /// A live loop that returns on its own lands the table's `Running -> Ended`
    /// edge, so `current_phase()` stops claiming a pump that is gone.
    #[test]
    fn pump_ended_lands_ended() {
        let (stages, session) = stages_with_session();
        // A stand-in live loop: the pose is what the exit edge reads. It parks
        // on its launch edge exactly as a real loop does.
        let (launch, parked) = tokio::sync::oneshot::channel();
        let handle = degenbot_core::runtime::get_runtime().spawn(async move {
            let _ = parked.await;
        });
        session.seed_running_for_test(Box::new(crate::arb_engine::pump_session::LiveLoop::armed(
            handle, launch,
        )));
        assert_eq!(stages.current_phase(), PumpPhase::Running);

        crate::bot_core::PumpControl::on_pump_ended(&stages);
        assert_eq!(stages.current_phase(), PumpPhase::Ended);
    }

    /// A session already tearing down owes the table only `StopCompleted`, so the
    /// pump's own exit edge is refused and the pose stays `Stopping` for the
    /// close to land.
    #[test]
    fn pump_ended_during_teardown_leaves_stopping() {
        let (stages, session) = stages_with_session();
        // Something TO tear down: a live loop, so the stop lands `Stopping`.
        let (launch, parked) = tokio::sync::oneshot::channel();
        let handle = degenbot_core::runtime::get_runtime().spawn(async move {
            let _ = parked.await;
        });
        session.seed_running_for_test(Box::new(crate::arb_engine::pump_session::LiveLoop::armed(
            handle, launch,
        )));
        let mv = session
            .take(PumpEvent::Stop)
            .expect("stop is total from every pose");
        mv.release();
        assert_eq!(stages.current_phase(), PumpPhase::Stopping);

        crate::bot_core::PumpControl::on_pump_ended(&stages);
        assert_eq!(stages.current_phase(), PumpPhase::Stopping);
    }

    /// The one external pose writer is the pump's own exit edge, and it names
    /// exactly one transition.
    #[test]
    fn the_pump_exit_edge_is_refused_off_a_running_pose() {
        let (_stages, session) = stages_with_session();
        assert!(
            session.pump_exited().is_err(),
            "a detached session has no live loop to end"
        );
    }
}

// ======================================================================
// Home pins for the reallocated dispatch items: each surviving home must
// still own what the dissolution gave it. Textual include_str! keeps the
// pin compile-error-free.
// ======================================================================
#[cfg(test)]
mod dissolution_complete {
    const MOD_RS: &str = include_str!("mod.rs");
    const ENGINE_STAGES: &str = include_str!("engine_stages.rs");
    const LANE_WALK: &str = include_str!("lane_walk.rs");
    /// The cycle module's sources — the module tree, not one file.
    const SOLVE_CYCLE_SOURCES: [&str; 6] = [
        include_str!("solve_cycle/mod.rs"),
        include_str!("solve_cycle/shed.rs"),
        include_str!("solve_cycle/resolve.rs"),
        include_str!("solve_cycle/solve.rs"),
        include_str!("solve_cycle/merge.rs"),
        include_str!("solve_cycle/deliver.rs"),
    ];
    /// Every reallocated item is owned by its surviving home.
    ///
    /// live-invariant gate (ADR-087 D2): watches the live `lane_walk`/`solve_cycle`/`engine_stages` declarations that own the reallocated items; not tripwire precedent.
    #[test]
    fn survivors_own_their_reallocated_items() {
        // The walk-adjacent helpers moved to lane_walk.
        assert!(
            LANE_WALK.contains("pub(crate) fn clamp_result_in_worker("),
            "lane_walk.rs must own the worker clamp"
        );
        // The clamp body + its profit recompute moved to solve_cycle.
        for marker in [
            "fn clamp_result_with_state(",
            "fn recompute_clamped_profit(",
        ] {
            assert!(
                SOLVE_CYCLE_SOURCES.iter().any(|src| src.contains(marker)),
                "the solve_cycle module must own {marker:?}"
            );
        }
        // The detached-merge chain `self.cycle.merge_detached_item(` moved
        // to its sidecar caller, and the pre-cycle expiry was relocated onto
        // the stage surface — event_routing.rs is GONE .
        for marker in ["fn run_engine_cycle(", "fn expire_buffered_events("] {
            assert!(
                ENGINE_STAGES.contains(marker),
                "engine_stages.rs must own {marker:?}"
            );
        }
        // The Default impl moved beside the engine struct.
        assert!(
            MOD_RS.contains("impl Default for ArbitrageEngine"),
            "arb_engine/mod.rs must own the ArbitrageEngine Default impl"
        );
    }
}
