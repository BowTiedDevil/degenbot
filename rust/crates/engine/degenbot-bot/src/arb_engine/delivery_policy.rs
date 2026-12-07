//! Delivery policy — deciding what is worth publishing and pushing it over
//! an async channel, decoupled from the engine's solve output .
//!
//! The engine's solve produces a canonical, channel-independent result map
//! ([`ArbitrageEngine::latest_results`]). This module is the **optional
//! delivery sink** that consumes that solve output: it filters by the profit
//! window, keeps one [`PublishPhase`] row per path, and batches the incremental
//! diff over a `tokio` channel. The pub-sub transport, profit thresholds, and
//! the rows live here — NOT fused into the solver.
//!
//! # tokio stays a hard dependency of `degenbot-bot`
//!
//! The task asked whether `tokio` could become optional so a pure-solver build
//! avoids it. It cannot: `degenbot-bot`'s pump (`block_pump.rs`, 60+ uses),
//! block clock, liquidity verifier, and registration lifecycle are all
//! `tokio`-based production functionality. Making `tokio` optional here would
//! be crate-wide surgery, not a delivery-channel isolation. This struct keeps
//! every `tokio` use local to the delivery surface, so when the solver is
//! eventually pulled into its own crate (ADR-018 trigger: a second engine
//! family), `DeliveryPolicy` and its channels can travel intact.
use super::admission_floor::AdmissionSeam;
use super::delivery_lifecycle::{BatchSend, DeliveryLifecycle};
#[cfg(test)]
use super::session_events::SessionEvent;
use super::{ArbitrageEngine, BlockMetadata, ResultBatch};
#[cfg(test)]
use crate::arb_engine::inline_sim::InlineSimPosture;
use crate::arb_engine::inline_sim::SimulatedPathResult;
use crate::arb_engine::SolveStamp;
use ::degenbot_pools::solve::SolvePathResult;
use alloy::primitives::U256;
#[cfg(test)]
use degenbot_core::channel_lifecycle::ChannelDecline;
use degenbot_core::op_warn;
use hashbrown::{HashMap, HashSet};
#[cfg(test)]
use tokio::sync::mpsc;
/// The delivery policy: filters the engine's solve output by the profit
/// window, keeps one [`PublishPhase`] row per path, and pushes an incremental
/// diff over the result channel.
///
/// It is the **only** owner of the per-path publish rows and the profit
/// thresholds. It does not solve anything — it consumes the engine's
/// [`ArbitrageEngine::latest_results`] output via
/// [`DeliveryPolicy::diff_and_send`].
///
/// The *transport* half — channel open/send/close and the end-of-stream
/// contract — lives on the embedded [`DeliveryLifecycle`]; this struct owns
/// the *policy* half (per-engine: thresholds + diff bookkeeping).
///
/// The fields are `pub(crate)` so the in-crate unit tests (`arb_engine/tests.rs`)
/// can read the rows; no external crate can reach them, and the engine exposes
/// only the delegating methods below.
pub(crate) struct DeliveryPolicy {
    /// One row per path that carries a delivery fact — the figures the driver
    /// last received, or a deregistration awaiting (then past) its single
    /// announcement. A path with no row has published nothing since its last
    /// solve; see [`PublishPhase`] for why that phase stores nothing. The name
    /// is the set's meaning ("what the driver has been told about this path"),
    /// not a container of replicas: the rows are the only authority.
    ///
    /// # Invariant
    ///
    /// A row is written **only** by [`DeliveryPolicy::stage_published`] (which
    /// builds the batch entry it justifies in the same call) and by
    /// [`DeliveryPolicy::on_path_deregistered`]. The map must stay **empty
    /// before the first pump-driven send** (e.g. during cold-start /
    /// `solve_all_paths`), since Python has not yet received anything.
    /// Advancing a row without a live channel would poison `fresh`/`expired`
    /// computation for the next real send.
    pub(crate) delivered: HashMap<u64, PublishPhase>,
    /// Minimum profit (in wei) for a result to appear in the batch channel.
    /// Paths below this threshold are excluded from the published set and
    /// batches.
    ///
    /// This is the STATIC half of the window: the effective floor at a block is
    /// [`super::admission_floor::admission_floor`], the static minimum raised by
    /// the path's own pre-sim gas floor.
    pub(crate) min_profit: U256,
    /// Maximum profit (in wei) for a result to appear in the batch channel.
    /// Paths above this are likely solver defects or scam tokens.
    pub(crate) max_profit: U256,
    /// The transport half: channel open/send/close + the end-of-stream
    /// contract (see the type's docs).
    pub(crate) lifecycle: DeliveryLifecycle,
}
/// The publish phase of one path: one row owns the key's whole delivery
/// lifecycle, and every batch entry is a projection of that row.
///
/// The pre-first-send phase is the ABSENCE of a row. Its report is authoritative
/// in the cycle's result store ([`ArbitrageEngine::latest_results`]), so a
/// stored copy would be the very replica these rows exist to delete. The two
/// variants below are the facts that are NOT re-derivable from a solve.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum PublishPhase {
    /// The figures the driver last received. They outlive the solve that
    /// superseded them, which is what makes a changed figure an `updated` entry
    /// rather than a `fresh` one.
    Published { report: SolvePathResult },
    /// Deregistered. Exactly one publish announces it (`announced` records that
    /// announcement) and the row stays removed afterwards; a re-registered path
    /// publishes `fresh`, never `updated`.
    Removed { announced: bool },
}
/// The batch entry one staged report earns.
enum StageOutcome {
    /// The driver holds no figures for the path: never published, expired, or
    /// re-registered.
    Fresh(SolvePathResult),
    /// The driver holds different figures for the path.
    Updated(SolvePathResult),
}
impl Default for DeliveryPolicy {
    fn default() -> Self {
        Self {
            delivered: HashMap::new(),
            min_profit: U256::ZERO,
            max_profit: U256::MAX,
            lifecycle: DeliveryLifecycle::default(),
        }
    }
}
impl DeliveryPolicy {
    /// Set the sender for the result batch channel. Delegates to the
    /// embedded [`DeliveryLifecycle`].
    /// Attach the result-batch channel sender.
    ///
    /// # Errors
    ///
    /// [`ChannelDecline::AlreadyAttached`] when one is already attached, and
    /// [`ChannelDecline::AttachedAfterClose`] after [`DeliveryLifecycle::close`].
    #[cfg(test)]
    pub fn set_result_channel(
        &mut self,
        tx: mpsc::UnboundedSender<SessionEvent>,
    ) -> Result<(), ChannelDecline> {
        self.lifecycle.attach(tx)
    }
    /// Forward a `newHeads` block tick onto the block-notification channel
    /// . A no-op when no block channel is attached (no-pyo3
    /// tests / standalone).
    /// Set the profit thresholds for the result batch channel.
    ///
    /// Only paths with `profit > min_profit` and `profit <= max_profit`
    /// appear in batch `fresh` / `updated` entries. Paths outside
    /// this range are excluded from the published set and batches.
    ///
    /// The max bound is inclusive so that `max_profit = U256::MAX` (the
    /// default) opens the cap fully — profits can exceed `u64::MAX` for
    /// 18-decimal tokens with large reserves, and the V4 `int128` overflow
    /// guard allows up to `2^127-1`. The min bound remains strict (`>`).
    pub const fn set_profit_thresholds(&mut self, min_profit: U256, max_profit: U256) {
        self.min_profit = min_profit;
        self.max_profit = max_profit;
    }

    /// Admit-or-floor one solved result at this block: the max cap, then the
    /// shared gas floor ([`super::admission_floor::admit`]). A candidate outside
    /// the max cap is excluded as it always was.
    ///
    /// `owner` is the cycle's owning seam ([`AdmissionSeam::of_cycle`]). The
    /// window EXCLUDES every candidate under the floor either way — it is the
    /// second gate — but when the walk's inline gate owns the count this floor
    /// is that same decision re-derived at publish, so the window's echo is not
    /// counted again.
    fn admit(
        &self,
        owner: AdmissionSeam,
        path_id: u64,
        result: &SolvePathResult,
        metadata: &BlockMetadata,
    ) -> bool {
        if result.profit > self.max_profit {
            return false;
        }
        super::admission_floor::admit(
            owner.window_count(),
            path_id,
            result,
            self.min_profit,
            metadata.base_fee_per_gas,
        )
    }
    /// Record a path de-registration: the row becomes the removed fact the next
    /// publish announces exactly once. A path that never existed keeps no row —
    /// it has nothing to withdraw, so nothing is announced for it.
    ///
    /// This is the delivery-policy half of `ArbitrageEngine::deregister_path`.
    pub fn on_path_deregistered(&mut self, path_id: u64, existed: bool) {
        self.delivered.remove(&path_id);
        if existed {
            self.delivered
                .insert(path_id, PublishPhase::Removed { announced: false });
        }
    }

    /// The row for one path, `None` for the never-published phase.
    #[cfg(test)]
    pub(crate) fn phase(&self, path_id: u64) -> Option<&PublishPhase> {
        self.delivered.get(&path_id)
    }

    /// Whether the driver currently holds figures for this path.
    #[cfg(test)]
    pub(crate) fn is_published(&self, path_id: u64) -> bool {
        matches!(
            self.delivered.get(&path_id),
            Some(PublishPhase::Published { .. })
        )
    }
    /// Compute the incremental diff between the engine's solve output
    /// (`results` / `results_block`) and the per-path rows, advance each row to
    /// the above-threshold subset, and — if a result channel is attached — send
    /// the batch.
    ///
    /// The solve output is passed in, not read from the policy; the policy is
    /// a pure consumer of the solve (`ArbitrageEngine::latest_results` is the
    /// canonical, channel-independent surface).
    ///
    /// If the channel is full, the batch is dropped — the next one will carry
    /// a correct cumulative diff.
    ///
    /// `anchored` is handed in by the engine from the block cursor
    /// (`BlockCursor::is_anchored`) — the policy consumes the cursor's
    /// predicate instead of re-deriving it from the raw `results_block`.
    ///
    /// `owner` is the seam that OWNS the gas floor's count for these candidates
    /// ([`AdmissionSeam::of_cycle`] over the engine's inline-gate state): the
    /// floor still EXCLUDES every candidate under it — the window is the second
    /// gate — but a candidate the walk's inline admission already floored is one
    /// decision, counted at that seam, so the window's echo is not counted
    /// again.
    pub fn diff_and_send(
        &mut self,
        results: &HashMap<u64, SolvePathResult>,
        stamp: SolveStamp,
        anchored: bool,
        metadata: &BlockMetadata,
        inline_payloads: &HashMap<u64, SimulatedPathResult>,
        owner: AdmissionSeam,
    ) -> BatchSend {
        let batch = self.publish(results, stamp, anchored, metadata, inline_payloads, owner);
        self.lifecycle.send_batch(batch)
    }
    /// The batch projection of the rows: the one pass over this block's solve
    /// output that classifies each admitted result against its row, expires the
    /// published rows the block no longer admits, and announces the removals
    /// still pending.
    fn publish(
        &mut self,
        results: &HashMap<u64, SolvePathResult>,
        stamp: SolveStamp,
        anchored: bool,
        metadata: &BlockMetadata,
        inline_payloads: &HashMap<u64, SimulatedPathResult>,
        owner: AdmissionSeam,
    ) -> ResultBatch {
        let results_block = stamp.block;
        let solve_anchor = stamp.anchor;
        // A non-zero `results_block` is the invariant that a batch's candidates
        // are dispatchable: the strategy sims each candidate at its
        // `solve_block` (= `results_block`), so a 0 anchor would execute every
        // tracked pool as an EOA at block 0 (`eth_getCode(0)` → `KECCAK_EMPTY`
        // → the Sim DB invariant panic). `results_block` is only advanced by a
        // real solve (`rebuild_and_solve_affected` / `solve_all_paths`);
        // registration-time eager solves (`register_and_solve_path`) and
        // backfill (Backfilled-phase invariant: no solve) leave it 0 until the
        // first live `on_drain` solve. Until anchored, publish an EMPTY batch
        // (metadata only) and do NOT advance any row — they are re-delivered
        // once the first real solve anchors them at a valid block.
        if !anchored && !results.is_empty() {
            op_warn!(
                domain = solver,
                results = results.len(),
                "delivery: deferring {} candidate(s) — no solve anchor yet (results_block=0)",
                results.len(),
            );
        }
        // The removal facts still awaiting their announcement. Announced even at
        // an un-anchored block: a deregistration is not a candidate, so the
        // solve-anchor guard has nothing to defer.
        let removed = self.announce_removals();
        let mut fresh: Vec<(u64, SolvePathResult)> = Vec::new();
        let mut updated: Vec<(u64, SolvePathResult)> = Vec::new();
        let mut expired: Vec<u64> = Vec::new();
        if anchored {
            // The admission decision, taken ONCE per result at this block: the
            // static window raised by the path's own gas floor. The expiry
            // detection, the row advance and the fresh/updated classification
            // all read this one set, so a floored candidate is named once per
            // batch and a row advances on exactly the set the batch publishes.
            let admitted: HashSet<u64> = results
                .iter()
                .filter(|(&id, r)| self.admit(owner, id, r, metadata))
                .map(|(&id, _)| id)
                .collect();
            // Expiry: a published path this block does not admit gives up its
            // figures in the same publish (ADR-003: a reorg rolls `expired`
            // diffs back). The row returns to the never-published phase, so a
            // later re-admission publishes `fresh` with the CURRENT figures —
            // never an `updated` carrying superseded ones.
            expired = self
                .delivered
                .iter()
                .filter(|(&id, row)| {
                    matches!(row, PublishPhase::Published { .. }) && !admitted.contains(&id)
                })
                .map(|(&id, _)| id)
                .collect();
            for id in &expired {
                self.delivered.remove(id);
            }
            for (&id, report) in results {
                if !admitted.contains(&id) {
                    continue;
                }
                match self.stage_published(id, report) {
                    Some(StageOutcome::Fresh(report)) => fresh.push((id, report)),
                    Some(StageOutcome::Updated(report)) => updated.push((id, report)),
                    None => {}
                }
            }
        }
        // Always send a batch even if empty — Python needs the block
        // metadata and solve_block to drive its main loop. Quiet no-op when
        // no channel is open (standalone consumer) or after close.
        // Ship the payload for every published entry; stale
        // payload ids (expired/removed, or a path that re-solved without a
        // payload) drop here — presence decides per entry Python-side.
        let payloads: HashMap<u64, SimulatedPathResult> = fresh
            .iter()
            .chain(updated.iter())
            .filter_map(|(id, _)| inline_payloads.get(id).map(|p| (*id, p.clone())))
            .collect();
        // The publish's exporter lineage, captured ONCE under the entered
        // block span and carried on the batch so every downstream span of this
        // block's work (simulate fan-out, verifier, submit) attaches exactly
        // it, never a neighbouring block's trace family.
        let lineage = lineage_for(results_block, solve_anchor);
        ResultBatch {
            solve_block: results_block,
            solve_anchor,
            timestamp: metadata.timestamp,
            base_fee_per_gas: metadata.base_fee_per_gas,
            gas_used: metadata.gas_used,
            gas_limit: metadata.gas_limit,
            fresh,
            updated,
            expired,
            removed,
            payloads,
            lineage,
        }
    }
    /// Take the removal facts that have not been announced yet, marking each as
    /// announced in the same pass: one deregistration reaches the driver in
    /// exactly one batch, and the row stays removed afterwards.
    fn announce_removals(&mut self) -> Vec<u64> {
        let mut announced_ids = Vec::new();
        for (&path_id, row) in &mut self.delivered {
            if let PublishPhase::Removed { announced } = row {
                if !*announced {
                    *announced = true;
                    announced_ids.push(path_id);
                }
            }
        }
        announced_ids
    }
    /// One path's publish decision and its row update, taken together: the row
    /// advances only on the entry the batch carries, and the entry's kind is
    /// read from the row it replaces.
    ///
    /// `None` means the row already agrees with this report, or a pending
    /// removal fact has not been announced yet — the removal wins, so no figures
    /// are published for the path until the announcing publish runs.
    fn stage_published(&mut self, path_id: u64, report: &SolvePathResult) -> Option<StageOutcome> {
        let outcome = match self.delivered.get(&path_id) {
            Some(PublishPhase::Removed { announced: false }) => return None,
            Some(PublishPhase::Published { report: published }) if published == report => {
                return None;
            }
            Some(PublishPhase::Published { .. }) => StageOutcome::Updated(report.clone()),
            Some(PublishPhase::Removed { announced: true }) | None => {
                StageOutcome::Fresh(report.clone())
            }
        };
        self.delivered.insert(
            path_id,
            PublishPhase::Published {
                report: report.clone(),
            },
        );
        Some(outcome)
    }
}
impl DeliveryPolicy {
    /// `DEGENBOT_STREAMING_DELIVERY` — emit ONE above
    /// -threshold result as an immediate single-entry batch, advancing the
    /// path's row. Per-entry deltas compose with the regular debounce sweep
    /// (which still owns `expired`/`removed` and the metadata-only
    /// end-of-cycle batch): a streamed entry has already published its row, so
    /// the sweep stages it as unchanged instead of re-shipping it.
    /// Semantics mirror [`Self::diff_and_send`]: anchor gate + profit window
    /// and the same [`Self::stage_published`] discrimination. No-op without a
    /// live channel and after engine close (the lifecycle batch contract).
    pub fn emit_single_result_batch(
        &mut self,
        stamp: SolveStamp,
        metadata: &BlockMetadata,
        path_id: u64,
        result: &SolvePathResult,
        payload: Option<&SimulatedPathResult>,
        owner: AdmissionSeam,
    ) -> BatchSend {
        let results_block = stamp.block;
        let solve_anchor = stamp.anchor;
        let mut fresh: Vec<(u64, SolvePathResult)> = Vec::new();
        let mut updated: Vec<(u64, SolvePathResult)> = Vec::new();
        if results_block != 0 && self.admit(owner, path_id, result, metadata) {
            match self.stage_published(path_id, result) {
                Some(StageOutcome::Fresh(report)) => fresh.push((path_id, report)),
                Some(StageOutcome::Updated(report)) => updated.push((path_id, report)),
                None => {}
            }
        }
        // A streamed entry carries its own payload.
        let payloads: HashMap<u64, SimulatedPathResult> =
            payload.map_or_default(|p| HashMap::from([(path_id, p.clone())]));
        // The publish's exporter lineage, captured ONCE under the entered
        // block span and carried on the batch: a streaming entry's downstream
        // spans attach exactly this block, never a neighbouring one.
        let lineage = lineage_for(results_block, solve_anchor);
        let batch = ResultBatch {
            solve_block: results_block,
            solve_anchor,
            timestamp: metadata.timestamp,
            base_fee_per_gas: metadata.base_fee_per_gas,
            gas_used: metadata.gas_used,
            gas_limit: metadata.gas_limit,
            fresh,
            updated,
            expired: Vec::new(),
            removed: Vec::new(),
            payloads,
            lineage,
        };
        self.lifecycle.send_batch(batch)
    }
}
/// Set the sender for the result batch channel (machine-direct free-function
/// route). The solve itself is channel-free — this only attaches the optional
/// delivery sink.
#[cfg(test)]
pub(crate) fn set_result_channel(
    engine: &mut ArbitrageEngine,
    tx: mpsc::UnboundedSender<SessionEvent>,
) {
    // Test seam: the wiring is attach-once, so a decline here is a caller bug
    // the test that made it will surface on its own assertions.
    let _ = engine.delivery.set_result_channel(tx);
}
/// Set the profit thresholds for the result batch channel (machine-direct
/// free-function route).
pub(crate) fn set_profit_thresholds(
    engine: &mut ArbitrageEngine,
    min_profit: U256,
    max_profit: U256,
) {
    engine
        .delivery
        .set_profit_thresholds(min_profit, max_profit);
}
/// Compute the incremental diff and send a batch to Python (machine-direct
/// free-function route). The [`DeliveryPolicy`] consumes the solve output
/// (`latest_results`) as its input.
///
/// The cold-start `results_block` anchor is established by the pump's
/// `set_solve_anchor(current_block)` seed at resume (the settled resume
/// boundary — a completed, fully-applied block within the backfill window).
/// The [`DeliveryPolicy`] refuses to publish at block 0 (safety net) if no
/// anchor has been seeded yet.
pub(crate) fn compute_diff_and_send(engine: &mut ArbitrageEngine, metadata: &BlockMetadata) {
    let results_block = engine.cycle.cursor.coordinates().results_block;
    // The store holds a report per path; the delivery diff is about the
    // figures (the status rode to the store, where an operator/telemetry read
    // can see it), so the snapshot carries the report's result.
    let results_snapshot: HashMap<u64, SolvePathResult> = engine
        .cycle
        .results
        .iter()
        .map(|r| (*r.key(), r.value().result.clone()))
        .collect();
    // Drain the worker-resolved inline payloads for this publish;
    // the delivery ships the entries for the delivered paths and drops the
    // rest.
    let inline_payloads: HashMap<u64, crate::arb_engine::inline_sim::SimulatedPathResult> = engine
        .cycle
        .inline_payloads
        .iter()
        .map(|e| (*e.key(), e.value().clone()))
        .collect();
    engine.cycle.inline_payloads.clear();
    // the anchored gate comes from the block cursor.
    let anchored = engine.cycle.cursor.coordinates().is_anchored();
    // The floor's counting seam for this batch: the walk's inline gate owns the
    // count when it is armed — its suppressions are the ones that prevented the
    // sims, and the window's re-floor of those candidates is the same decision.
    let owner = AdmissionSeam::of_cycle(engine.cycle.inline_sim_posture());
    let coordinates = engine.cycle.cursor.coordinates();
    engine.delivery.diff_and_send(
        &results_snapshot,
        SolveStamp {
            block: results_block,
            anchor: coordinates.results_anchor,
        },
        anchored,
        metadata,
        &inline_payloads,
        owner,
    );
}
/// The batch's exporter lineage: the publish's span context at `block`, naming
/// the exact solve anchor when the solve resolved one. Both the batch's
/// [`crate::arb_engine::ResultBatch::solve_anchor`] and this lineage are built
/// from the ONE value the caller read off the cursor, so a consumer can never
/// see two identities for one batch.
fn lineage_for(
    block: u64,
    anchor: Option<degenbot_core::canonical_head::ChainAnchor>,
) -> crate::telemetry::BlockLineage {
    let lineage = crate::telemetry::BlockLineage::capture(block);
    match anchor {
        Some(anchor) => lineage.with_anchor(anchor),
        None => lineage,
    }
}

/// De-register a path from the engine (machine-direct free-function route).
///
/// Removes the path from the solve state (its registry entry, the
/// `pool_to_paths` reverse index, `path_resolved`, `results`,
/// `pending_new_paths`) and hands the path's publish row to the
/// [`DeliveryPolicy`]. The path's pools are **not** removed from the
/// sub-engines — other paths may still reference them.
///
/// The de-registered path ID is recorded and announced in the next batch's
/// `removed` field, exactly once.
///
/// Returns `true` if the path existed and this call removed it.
pub(crate) fn deregister_path(engine: &mut ArbitrageEngine, path_id: u64) -> bool {
    // Remove from the registry: drops the entry, prunes the reverse rows it
    // emptied, and clears the dedup signature.
    let removed = engine.registry.remove(path_id);
    let existed = removed.is_some();
    // The path-deregistration coupling (resolve companions,
    // results, pending-new carry) is the cycle's `forget`.
    engine.cycle.forget(path_id);
    // Record for the next batch (delivery-policy half)
    engine.delivery.on_path_deregistered(path_id, existed);
    existed
}
#[expect(clippy::expect_used)]
#[cfg(test)]
mod tests {
    use super::*;
    use crate::arb_engine::admission_floor;
    use ::degenbot_pools::solve::{HopGasProfile, MEASURED_GAS_FLOOR};
    use alloy::primitives::U256;
    /// Build a minimal `SolvePathResult` with the given profit (other fields
    /// are irrelevant to the delivery-policy diff logic).
    fn solve_result(profit: u64) -> SolvePathResult {
        SolvePathResult {
            optimal_input: U256::from(1000),
            profit: U256::from(profit),
            hop_outputs: Vec::new(),
            consumed_inputs: Vec::new(),
            state_nonces: Vec::new(),
            solver_pool_states: Vec::new(),
            ..Default::default()
        }
    }
    /// Core claim: the delivery policy is a **pure consumer** of the
    /// solve output — feed it a hand-built results map (no `ArbitrageEngine`
    /// involved) and it computes the true incremental diff against what Python
    /// has already seen, then advances the rows.
    #[test]
    fn diff_and_send_consumes_solve_output_independent_of_engine() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut policy = DeliveryPolicy::default();
        let _ = policy.set_result_channel(tx);
        let mut results: HashMap<u64, SolvePathResult> = HashMap::new();
        results.insert(1, solve_result(500));
        results.insert(2, solve_result(0)); // below threshold (min=0 is strict `>`)
        results.insert(3, solve_result(900));
        // Pretend Python already saw path 3 at an older value.
        policy.delivered.insert(
            3,
            PublishPhase::Published {
                report: solve_result(700),
            },
        );
        policy.diff_and_send(
            &results,
            SolveStamp {
                block: 42,
                anchor: None,
            },
            true,
            &BlockMetadata::default(),
            &HashMap::default(),
            AdmissionSeam::DeliveryWindow,
        );
        let batch = crate::arb_engine::test_harness::expect_batch(rx.try_recv())
            .expect("diff_and_send with a channel sends");
        assert_eq!(batch.solve_block, 42);
        // 1 is fresh (never published); 3 changed → updated (not fresh).
        assert!(batch.fresh.iter().any(|(id, _)| *id == 1));
        assert!(batch.updated.iter().any(|(id, _)| *id == 3));
        assert!(
            !batch.fresh.iter().any(|(id, _)| *id == 2),
            "below-threshold profit must be excluded from fresh"
        );
        // The rows advance to the above-threshold subset only.
        assert!(policy.is_published(1));
        assert!(policy.is_published(3));
        assert!(
            !policy.is_published(2),
            "below-threshold path must not be published"
        );
    }
    /// Standalone contract: with NO `result_tx` attached, `diff_and_send`
    /// must not panic and must still advance the row — exactly the
    /// engine-without-channel path a standalone Rust consumer exercises.
    #[test]
    fn diff_and_send_without_channel_publishes_the_row_without_sending() {
        let mut policy = DeliveryPolicy::default();
        let mut results: HashMap<u64, SolvePathResult> = HashMap::new();
        results.insert(1, solve_result(500));
        policy.diff_and_send(
            &results,
            SolveStamp {
                block: 7,
                anchor: None,
            },
            true,
            &BlockMetadata::default(),
            &HashMap::default(),
            AdmissionSeam::DeliveryWindow,
        );
        assert!(policy.is_published(1));
    }
    /// Solve-anchor guard (`bot_run.log` 0x841820 code-less panic): a batch
    /// whose candidates are published with `solve_block = results_block = 0`
    /// makes the strategy sim every tracked pool at block 0 (EOA → `KECCAK_EMPTY`
    /// → Sim DB invariant panic). Registration-time eager solves populate
    /// `results` before any real solve has advanced `results_block`. So a 0
    /// anchor must (a) publish an EMPTY batch — no fresh/updated candidates —
    /// and (b) NOT advance those candidates' rows, so the first real solve
    /// re-delivers them at a valid block.
    #[test]
    fn diff_and_send_with_zero_anchor_defers_candidates_and_does_not_commit() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut policy = DeliveryPolicy::default();
        let _ = policy.set_result_channel(tx);
        let mut results: HashMap<u64, SolvePathResult> = HashMap::new();
        results.insert(1, solve_result(500)); // above threshold, would be fresh if anchored
                                              // results_block == 0 (cold start, no solve yet): batch is EMPTY.
        policy.diff_and_send(
            &results,
            SolveStamp {
                block: 0,
                anchor: None,
            },
            false,
            &BlockMetadata::default(),
            &HashMap::default(),
            AdmissionSeam::DeliveryWindow,
        );
        let batch = crate::arb_engine::test_harness::expect_batch(rx.try_recv())
            .expect("zero-anchor still sends metadata batch");
        assert!(
            batch.fresh.is_empty(),
            "no candidates at an un-anchored solve"
        );
        assert!(
            batch.updated.is_empty(),
            "no candidates at an un-anchored solve"
        );
        assert_eq!(batch.solve_block, 0);
        assert!(
            !policy.is_published(1),
            "un-anchored candidates must stay pending, not be published"
        );
        // First real solve advances results_block to 42: the deferred candidate
        // is now published fresh at a valid anchor.
        policy.diff_and_send(
            &results,
            SolveStamp {
                block: 42,
                anchor: None,
            },
            true,
            &BlockMetadata::default(),
            &HashMap::default(),
            AdmissionSeam::DeliveryWindow,
        );
        let batch = crate::arb_engine::test_harness::expect_batch(rx.try_recv())
            .expect("anchored solve delivers");
        assert!(
            batch.fresh.iter().any(|(id, _)| *id == 1),
            "candidate re-delivered once anchored"
        );
        assert_eq!(batch.solve_block, 42);
        assert!(policy.is_published(1));
    }
    /// One deregistration reaches the driver in exactly one batch, and the row
    /// it leaves behind is terminal: a second publish announces nothing, and a
    /// path that never existed is never announced at all.
    #[test]
    fn a_removed_path_is_published_once_and_stays_removed() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut policy = DeliveryPolicy::default();
        let _ = policy.set_result_channel(tx);
        policy.delivered.insert(
            1,
            PublishPhase::Published {
                report: solve_result(500),
            },
        );
        policy.on_path_deregistered(1, true);
        assert_eq!(
            policy.phase(1),
            Some(&PublishPhase::Removed { announced: false }),
            "a deregistration replaces the published figures with the removed fact"
        );
        publish_sweep(&mut policy, &HashMap::default(), 42);
        let batch = crate::arb_engine::test_harness::expect_batch(rx.try_recv())
            .expect("the announcing batch sends");
        assert_eq!(batch.removed, vec![1], "the removal is announced once");
        assert!(
            !batch.expired.contains(&1),
            "a removed path is not also an expired one"
        );
        assert_eq!(
            policy.phase(1),
            Some(&PublishPhase::Removed { announced: true })
        );
        publish_sweep(&mut policy, &HashMap::default(), 43);
        let second = crate::arb_engine::test_harness::expect_batch(rx.try_recv())
            .expect("the next batch still sends");
        assert!(
            second.removed.is_empty(),
            "a removed path stays removed without a second announcement"
        );
        assert_eq!(
            policy.phase(1),
            Some(&PublishPhase::Removed { announced: true }),
            "the terminal row is not dropped by the announcement"
        );
    }
    /// The sweep over a block with no candidates, run through the policy's own
    /// publish door.
    fn publish_sweep(
        policy: &mut DeliveryPolicy,
        results: &HashMap<u64, SolvePathResult>,
        block: u64,
    ) {
        policy.diff_and_send(
            results,
            SolveStamp {
                block,
                anchor: None,
            },
            block != 0,
            &BlockMetadata::default(),
            &HashMap::default(),
            AdmissionSeam::DeliveryWindow,
        );
    }

    /// A solved result that carries the census the floor prices: two V2 hops
    /// (a flat leg each) with the given margin.
    fn solve_result_with_gas(profit: u64) -> SolvePathResult {
        SolvePathResult {
            optimal_input: U256::from(1_000u64),
            profit: U256::from(profit),
            hop_outputs: Vec::new(),
            consumed_inputs: Vec::new(),
            state_nonces: Vec::new(),
            solver_pool_states: Vec::new(),
            gas_hops: vec![HopGasProfile::V2, HopGasProfile::V2],
            ..Default::default()
        }
    }

    fn metadata_at_base_fee(base_fee: u64) -> BlockMetadata {
        BlockMetadata {
            base_fee_per_gas: Some(base_fee),
            ..Default::default()
        }
    }

    /// The window's floor for that result at that block, from the same table
    /// the policy reads.
    fn floor_wei(profit: u64, base_fee: u64) -> U256 {
        let result = solve_result_with_gas(profit);
        MEASURED_GAS_FLOOR
            .floor_wei(&result.gas_hops, u128::from(base_fee))
            .expect("a V2 path is priced")
    }

    /// The delivery window with a batch of above/below-floor results ships
    /// exactly the above-floor set: the gas floor (not a static constant) is
    /// what separates them, a result sitting exactly ON the floor is excluded
    /// (the min bound stays strict), and the rows advance to that same
    /// set so the next batch does not re-publish the floored candidate.
    #[test]
    fn the_window_ships_exactly_the_above_floor_set() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut policy = DeliveryPolicy::default();
        let _ = policy.set_result_channel(tx);

        let base_fee = 12_000_000_000u64;
        let metadata = metadata_at_base_fee(base_fee);

        // The floor is DATA: the path's own shape priced at this block's base
        // fee (two V2 legs + per-hop transfers + the settlement frame).
        let expected_floor = U256::from(176_364u64) * U256::from(base_fee);
        assert_eq!(floor_wei(0, base_fee), expected_floor);

        let mut results: HashMap<u64, SolvePathResult> = HashMap::new();
        // Below the floor (the phantom class: a real margin that cannot pay
        // the path's gas).
        results.insert(
            1,
            solve_result_with_gas(
                u64::try_from(expected_floor / U256::from(2u64)).expect("fixture fits u64"),
            ),
        );
        // Exactly ON the floor — excluded, the min bound is strict.
        results.insert(
            2,
            solve_result_with_gas(u64::try_from(expected_floor).expect("fixture fits u64")),
        );
        // One wei over the floor — the cheapest admitted candidate.
        results.insert(
            3,
            solve_result_with_gas(
                u64::try_from(expected_floor + U256::ONE).expect("fixture fits u64"),
            ),
        );
        // Comfortably above the floor.
        results.insert(
            4,
            solve_result_with_gas(
                u64::try_from(expected_floor * U256::from(4u64)).expect("fixture fits u64"),
            ),
        );

        policy.diff_and_send(
            &results,
            SolveStamp {
                block: 42,
                anchor: None,
            },
            true,
            &metadata,
            &HashMap::default(),
            AdmissionSeam::DeliveryWindow,
        );

        let batch = crate::arb_engine::test_harness::expect_batch(rx.try_recv())
            .expect("an anchored batch sends");
        let mut shipped: Vec<u64> = batch.fresh.iter().map(|(id, _)| *id).collect();
        shipped.sort_unstable();
        assert_eq!(
            shipped,
            vec![3, 4],
            "only the candidates strictly above the gas floor ship"
        );
        assert!(!batch.expired.iter().any(|id| [1, 2].contains(id)));

        // The floored candidates never entered the published set; the admitted
        // ones did, so a second identical batch ships nothing.
        assert!(policy.is_published(3));
        assert!(policy.is_published(4));
        assert!(!policy.is_published(1));
        assert!(!policy.is_published(2));

        policy.diff_and_send(
            &results,
            SolveStamp {
                block: 43,
                anchor: None,
            },
            true,
            &metadata,
            &HashMap::default(),
            AdmissionSeam::DeliveryWindow,
        );
        let second = crate::arb_engine::test_harness::expect_batch(rx.try_recv())
            .expect("the metadata batch still sends");
        assert!(
            second.fresh.is_empty(),
            "admitted candidates do not re-ship"
        );
        assert!(second.updated.is_empty(), "unchanged values do not re-ship");
    }

    /// The window stays the SECOND GATE when the walk's inline gate owns the
    /// count: a candidate the inline seam already floored is still excluded from
    /// the batch (the base fee can move between the solve and the publish, and a
    /// row must not advance on a candidate the batch will not carry) — only the
    /// COUNT moves upstream, so the window's echo is not counted twice.
    #[test]
    fn an_armed_inline_gate_keeps_the_windows_gate() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut policy = DeliveryPolicy::default();
        let _ = policy.set_result_channel(tx);
        let base_fee = 12_000_000_000u64;
        let metadata = metadata_at_base_fee(base_fee);
        let floor = floor_wei(0, base_fee);
        let mut results: HashMap<u64, SolvePathResult> = HashMap::new();
        results.insert(
            1,
            solve_result_with_gas(u64::try_from(floor / U256::from(2u64)).expect("fixture fits")),
        );
        results.insert(
            2,
            solve_result_with_gas(u64::try_from(floor + U256::ONE).expect("fixture fits")),
        );
        let owner = AdmissionSeam::of_cycle(InlineSimPosture::Armed);
        assert_eq!(owner, AdmissionSeam::InlineSim);
        policy.diff_and_send(
            &results,
            SolveStamp {
                block: 42,
                anchor: None,
            },
            true,
            &metadata,
            &HashMap::default(),
            owner,
        );
        let batch = crate::arb_engine::test_harness::expect_batch(rx.try_recv())
            .expect("an anchored batch sends");
        assert_eq!(
            batch.fresh.iter().map(|(id, _)| *id).collect::<Vec<u64>>(),
            vec![2],
            "the window still excludes the floored candidate"
        );
        assert!(
            !policy.is_published(1),
            "a floored candidate never enters the published set"
        );
        assert!(policy.is_published(2));
    }

    /// The floor is PER BLOCK: the same result that ships at a low base fee is
    /// floored (and expires) at a high one — the window is data, so a gas-price
    /// move alone changes admission.
    #[test]
    fn a_higher_base_fee_floors_a_previously_admitted_candidate() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut policy = DeliveryPolicy::default();
        let _ = policy.set_result_channel(tx);

        let profit =
            u64::try_from(floor_wei(0, 5_000_000_000u64) + U256::ONE).expect("fixture fits u64");
        let mut results: HashMap<u64, SolvePathResult> = HashMap::new();
        results.insert(7, solve_result_with_gas(profit));

        policy.diff_and_send(
            &results,
            SolveStamp {
                block: 10,
                anchor: None,
            },
            true,
            &metadata_at_base_fee(5_000_000_000),
            &HashMap::default(),
            AdmissionSeam::DeliveryWindow,
        );
        let batch = crate::arb_engine::test_harness::expect_batch(rx.try_recv())
            .expect("batch at the low base fee");
        assert_eq!(batch.fresh.len(), 1, "cheap-gas block admits the candidate");

        // The same candidate at a base fee whose floor exceeds its margin.
        policy.diff_and_send(
            &results,
            SolveStamp {
                block: 11,
                anchor: None,
            },
            true,
            &metadata_at_base_fee(20_000_000_000),
            &HashMap::default(),
            AdmissionSeam::DeliveryWindow,
        );
        let batch = crate::arb_engine::test_harness::expect_batch(rx.try_recv())
            .expect("batch at the high base fee");
        assert!(batch.fresh.is_empty(), "nothing fresh at the higher fee");
        assert_eq!(
            batch.expired,
            vec![7],
            "the now-floored candidate expires out of the published set"
        );
        assert!(!policy.is_published(7));
    }

    /// A result whose solve reported no hop projection (a family with no
    /// measured row, or a hand-built result) has no gas floor: the window
    /// falls back to the static minimum rather than guessing a cost.
    #[test]
    fn a_result_without_a_gas_projection_uses_the_static_minimum() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut policy = DeliveryPolicy::default();
        policy.set_profit_thresholds(U256::from(100u64), U256::MAX);
        let _ = policy.set_result_channel(tx);

        let metadata = metadata_at_base_fee(30_000_000_000u64);
        let mut results: HashMap<u64, SolvePathResult> = HashMap::new();
        results.insert(1, solve_result(50)); // below min_profit
        results.insert(2, solve_result(101)); // above min_profit
        assert!(results.get(&2).is_some_and(|r| r.gas_hops.is_empty()));

        policy.diff_and_send(
            &results,
            SolveStamp {
                block: 42,
                anchor: None,
            },
            true,
            &metadata,
            &HashMap::default(),
            AdmissionSeam::DeliveryWindow,
        );
        let batch =
            crate::arb_engine::test_harness::expect_batch(rx.try_recv()).expect("batch sends");
        assert_eq!(
            batch.fresh.iter().map(|(id, _)| *id).collect::<Vec<u64>>(),
            vec![2],
            "an unpriced path keeps the pre-existing static window"
        );
    }

    /// The gas term only ever RAISES the floor: a static minimum above the gas
    /// floor stays the effective floor (the operator's knob is a floor, not a
    /// replacement).
    #[test]
    fn the_static_minimum_and_the_gas_floor_compose_by_max() {
        let mut policy = DeliveryPolicy::default();
        let metadata = metadata_at_base_fee(1u64);
        let gas_floor = floor_wei(0, 1);
        let result =
            solve_result_with_gas(u64::try_from(gas_floor + U256::ONE).expect("fixture fits u64"));

        assert_eq!(
            admission_floor::admission_floor(&result, policy.min_profit, metadata.base_fee_per_gas),
            gas_floor,
            "with min_profit at zero the gas floor is the floor"
        );

        policy.set_profit_thresholds(gas_floor * U256::from(2u64), U256::MAX);
        assert_eq!(
            admission_floor::admission_floor(&result, policy.min_profit, metadata.base_fee_per_gas),
            gas_floor * U256::from(2u64),
            "a static minimum above the gas floor wins"
        );
        assert!(
            !policy.admit(AdmissionSeam::DeliveryWindow, 1, &result, &metadata),
            "a candidate between the gas floor and the raised static minimum is excluded"
        );
    }

    /// The closed channel is terminal, so a batch's Removed facts are discarded
    /// with it — but the send NAMES them instead of losing them silently. The
    /// row is already `Removed { announced: true }` when the send runs, so this
    /// report is the fact's last observation: a later publish does not repeat it.
    #[test]
    fn a_removed_fact_landing_on_a_closed_channel_is_reported_not_lost() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut policy = DeliveryPolicy::default();
        let _ = policy.set_result_channel(tx);
        policy.delivered.insert(
            1,
            PublishPhase::Published {
                report: solve_result(500),
            },
        );
        policy.on_path_deregistered(1, true);
        let _ = policy.lifecycle.close();

        let sent = policy.diff_and_send(
            &HashMap::default(),
            SolveStamp {
                block: 42,
                anchor: None,
            },
            true,
            &BlockMetadata::default(),
            &HashMap::default(),
            AdmissionSeam::DeliveryWindow,
        );
        assert_eq!(
            sent,
            BatchSend::Closed(crate::arb_engine::delivery_lifecycle::DiscardedBatch {
                removed: vec![1],
            }),
            "the discarded batch names the removed fact it carried"
        );
        assert!(rx.try_recv().is_err(), "a closed channel carries nothing");
        assert_eq!(
            policy.phase(1),
            Some(&PublishPhase::Removed { announced: true }),
            "the row is already announced, so the report above is the fact's last chance"
        );

        // The removal was consumed by that publish: the next one carries no
        // removed fact, so its discard report is empty rather than a repeat.
        let next = policy.diff_and_send(
            &HashMap::default(),
            SolveStamp {
                block: 43,
                anchor: None,
            },
            true,
            &BlockMetadata::default(),
            &HashMap::default(),
            AdmissionSeam::DeliveryWindow,
        );
        assert_eq!(
            next.discarded()
                .map(|discarded| discarded.removed.as_slice()),
            Some(&[][..]),
            "a later publish does not repeat the lost fact"
        );
    }
    /// Expiry is a retraction, not a deferred re-send: a published path the
    /// block stops admitting gives up its figures in that same batch, and a
    /// later re-admission ships `fresh` with the CURRENT report — never an
    /// `updated` measured against the superseded one.
    #[test]
    fn a_published_path_that_stops_being_admitted_expires_without_a_stale_fresh() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut policy = DeliveryPolicy::default();
        let _ = policy.set_result_channel(tx);
        let low = 5_000_000_000u64;
        let high = 20_000_000_000u64;
        let low_metadata = metadata_at_base_fee(low);
        let first_profit = u64::try_from(floor_wei(0, low) + U256::ONE).expect("fixture fits u64");

        let mut first: HashMap<u64, SolvePathResult> = HashMap::new();
        first.insert(1, solve_result_with_gas(first_profit));
        policy.diff_and_send(
            &first,
            SolveStamp {
                block: 42,
                anchor: None,
            },
            true,
            &low_metadata,
            &HashMap::default(),
            AdmissionSeam::DeliveryWindow,
        );
        let batch = crate::arb_engine::test_harness::expect_batch(rx.try_recv())
            .expect("the cheap-gas block admits the candidate");
        assert_eq!(
            batch.fresh.iter().map(|(id, _)| *id).collect::<Vec<u64>>(),
            vec![1]
        );
        assert_eq!(
            policy.phase(1),
            Some(&PublishPhase::Published {
                report: solve_result_with_gas(first_profit),
            })
        );

        policy.diff_and_send(
            &first,
            SolveStamp {
                block: 43,
                anchor: None,
            },
            true,
            &metadata_at_base_fee(high),
            &HashMap::default(),
            AdmissionSeam::DeliveryWindow,
        );
        let batch = crate::arb_engine::test_harness::expect_batch(rx.try_recv())
            .expect("the expensive-gas block still sends");
        assert_eq!(
            batch.expired,
            vec![1],
            "the now-floored candidate expires out of the published set"
        );
        assert!(
            policy.phase(1).is_none(),
            "an expired path holds no figures and keeps no row"
        );

        let second_profit =
            u64::try_from(floor_wei(0, low) * U256::from(4u64)).expect("fixture fits u64");
        let mut second: HashMap<u64, SolvePathResult> = HashMap::new();
        second.insert(1, solve_result_with_gas(second_profit));
        policy.diff_and_send(
            &second,
            SolveStamp {
                block: 44,
                anchor: None,
            },
            true,
            &low_metadata,
            &HashMap::default(),
            AdmissionSeam::DeliveryWindow,
        );
        let batch = crate::arb_engine::test_harness::expect_batch(rx.try_recv())
            .expect("the re-admitted candidate ships");
        assert_eq!(
            batch.fresh,
            vec![(1, solve_result_with_gas(second_profit))],
            "the re-admitted path ships fresh with the current figures"
        );
        assert!(
            batch.updated.is_empty(),
            "no entry is measured against the superseded figures"
        );
    }

    /// One row, two writers: the streaming entry and the debounced sweep agree
    /// on the same key — the sweep that follows a streamed entry finds the row
    /// already published and ships nothing, and both leave identical rows.
    #[test]
    fn streaming_and_debounced_publish_agree_on_one_row() {
        let base_fee = 12_000_000_000u64;
        let metadata = metadata_at_base_fee(base_fee);
        let profit =
            u64::try_from(floor_wei(0, base_fee) * U256::from(4u64)).expect("fixture fits u64");
        let report = solve_result_with_gas(profit);
        let mut results: HashMap<u64, SolvePathResult> = HashMap::new();
        results.insert(1, report.clone());

        let (stream_tx, mut stream_rx) = mpsc::unbounded_channel();
        let mut streamed = DeliveryPolicy::default();
        let _ = streamed.set_result_channel(stream_tx);
        streamed.emit_single_result_batch(
            SolveStamp {
                block: 42,
                anchor: None,
            },
            &metadata,
            1,
            &report,
            None,
            AdmissionSeam::DeliveryWindow,
        );
        let batch = crate::arb_engine::test_harness::expect_batch(stream_rx.try_recv())
            .expect("the streamed entry sends");
        assert_eq!(
            batch.fresh.iter().map(|(id, _)| *id).collect::<Vec<u64>>(),
            vec![1],
            "the streamed entry is the path's first publish"
        );
        streamed.diff_and_send(
            &results,
            SolveStamp {
                block: 42,
                anchor: None,
            },
            true,
            &metadata,
            &HashMap::default(),
            AdmissionSeam::DeliveryWindow,
        );
        let batch = crate::arb_engine::test_harness::expect_batch(stream_rx.try_recv())
            .expect("the debounced sweep still sends its metadata batch");
        assert!(
            batch.fresh.is_empty() && batch.updated.is_empty(),
            "the sweep does not re-ship the streamed figures"
        );

        let (sweep_tx, mut sweep_rx) = mpsc::unbounded_channel();
        let mut swept = DeliveryPolicy::default();
        let _ = swept.set_result_channel(sweep_tx);
        swept.diff_and_send(
            &results,
            SolveStamp {
                block: 42,
                anchor: None,
            },
            true,
            &metadata,
            &HashMap::default(),
            AdmissionSeam::DeliveryWindow,
        );
        let batch = crate::arb_engine::test_harness::expect_batch(sweep_rx.try_recv())
            .expect("the sweep-only policy sends");
        assert_eq!(
            batch.fresh.iter().map(|(id, _)| *id).collect::<Vec<u64>>(),
            vec![1]
        );

        assert_eq!(
            streamed.phase(1),
            swept.phase(1),
            "both writers leave the same row behind"
        );
        assert_eq!(
            streamed.phase(1),
            Some(&PublishPhase::Published { report }),
            "the row is the figures the driver last received"
        );
    }

    /// A re-registration opens a NEW lifecycle on the same key: the row the
    /// deregistration left behind publishes `fresh` rather than `updated` against
    /// the withdrawn figures, and a re-registered path this block does not admit
    /// publishes nothing at all.
    #[test]
    fn re_registration_starts_held_not_published() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut policy = DeliveryPolicy::default();
        let _ = policy.set_result_channel(tx);
        let base_fee = 12_000_000_000u64;
        let metadata = metadata_at_base_fee(base_fee);
        let profit =
            u64::try_from(floor_wei(0, base_fee) * U256::from(4u64)).expect("fixture fits u64");
        let mut results: HashMap<u64, SolvePathResult> = HashMap::new();
        results.insert(1, solve_result_with_gas(profit));

        policy.diff_and_send(
            &results,
            SolveStamp {
                block: 42,
                anchor: None,
            },
            true,
            &metadata,
            &HashMap::default(),
            AdmissionSeam::DeliveryWindow,
        );
        let batch = crate::arb_engine::test_harness::expect_batch(rx.try_recv())
            .expect("the first publish sends");
        assert_eq!(
            batch.fresh.iter().map(|(id, _)| *id).collect::<Vec<u64>>(),
            vec![1]
        );

        policy.on_path_deregistered(1, true);
        policy.diff_and_send(
            &HashMap::default(),
            SolveStamp {
                block: 43,
                anchor: None,
            },
            true,
            &metadata,
            &HashMap::default(),
            AdmissionSeam::DeliveryWindow,
        );
        let batch = crate::arb_engine::test_harness::expect_batch(rx.try_recv())
            .expect("the announcing publish sends");
        assert_eq!(batch.removed, vec![1]);

        let mut floored: HashMap<u64, SolvePathResult> = HashMap::new();
        floored.insert(1, solve_result_with_gas(1));
        policy.diff_and_send(
            &floored,
            SolveStamp {
                block: 44,
                anchor: None,
            },
            true,
            &metadata,
            &HashMap::default(),
            AdmissionSeam::DeliveryWindow,
        );
        let batch = crate::arb_engine::test_harness::expect_batch(rx.try_recv())
            .expect("the floored re-registration still sends");
        assert!(
            batch.fresh.is_empty(),
            "a re-registered path under the floor publishes nothing"
        );
        assert_eq!(
            policy.phase(1),
            Some(&PublishPhase::Removed { announced: true }),
            "the re-registered path holds no published figures"
        );

        policy.diff_and_send(
            &results,
            SolveStamp {
                block: 45,
                anchor: None,
            },
            true,
            &metadata,
            &HashMap::default(),
            AdmissionSeam::DeliveryWindow,
        );
        let batch = crate::arb_engine::test_harness::expect_batch(rx.try_recv())
            .expect("the re-admitted re-registration ships");
        assert_eq!(
            batch.fresh.iter().map(|(id, _)| *id).collect::<Vec<u64>>(),
            vec![1],
            "a re-registered path publishes fresh"
        );
        assert!(
            batch.updated.is_empty(),
            "a re-registered path is never measured against its withdrawn figures"
        );
    }
}
