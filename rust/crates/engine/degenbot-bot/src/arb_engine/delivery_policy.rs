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
use super::delivery_lifecycle::{BatchSend, DeliveryLifecycle, PayloadStore, StoreResidue};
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
    /// A row is written **only** by [`DeliveryPolicy::commit`] (which applies
    /// the writes the batch it ships justifies, in the same publish) and by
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
/// One publish, held as a PLAN until the ordering door admits it: the batch AND
/// the row writes it justifies, kept apart so a refusal cannot advance a row.
///
/// The rows are the delivery policy's only memory of what the driver holds, so
/// writing them for a batch that never left would silence the very entries the
/// next publish owes the driver (WGRVKK-F08).
struct PublishPlan {
    /// The batch this publish would send.
    batch: ResultBatch,
    /// Removal facts this publish announces; each row's `announced` flips on
    /// commit.
    announcing: Vec<u64>,
    /// Published rows this block stops admitting; dropped on commit.
    expiring: Vec<u64>,
    /// The rows this publish advances — exactly the entries the batch carries.
    staging: Vec<(u64, SolvePathResult)>,
    /// The payload-store entries this publish's drain destroys that the batch
    /// does not carry ([`StoreResidue`]): staging for paths the publish never
    /// admitted. Empty for a publish that clears no store (the streamed
    /// entry's), because nothing there is destroyed by the send.
    store_residue: StoreResidue,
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
        self.lifecycle.attach_unclocked(tx)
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
    /// The stamp carries the solve block the batch is stamped with, and whether
    /// that block is dispatchable is [`is_dispatchable`]'s call — so this path
    /// and the streaming one cannot disagree about it.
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
        metadata: &BlockMetadata,
        inline_payloads: &HashMap<u64, SimulatedPathResult>,
        owner: AdmissionSeam,
    ) -> BatchSend {
        let plan = self.plan_publish(results, stamp, metadata, inline_payloads, owner);
        self.deliver(plan)
    }

    /// Ship one planned publish, taking the ordering door's verdict FIRST.
    ///
    /// The door's only input is the block the batch is stamped with
    /// ([`SolveStamp::block`]), which is known before any row is touched — so a
    /// refused publish cannot have advanced one: the rows stand as they were and
    /// the next publish re-derives the same diff once the block clock is on the
    /// stream (retry-by-republish). The refusal still names the facts it held
    /// ([`BatchSend::OutOfOrder`]).
    fn deliver(&mut self, mut plan: PublishPlan) -> BatchSend {
        if let Some(refusal) = self.lifecycle.refusal(plan.batch.solve_block) {
            let refused = BatchSend::refused_before_staging(&plan.batch, refusal);
            refused.report();
            return refused;
        }
        // The store half of this publish is part of the same act as the batch:
        // take it before `commit` consumes the plan, so the door can record what
        // the drain destroys. A held publish stages nothing, so it drains nothing
        // and has nothing to record.
        let store_residue = std::mem::take(&mut plan.store_residue);
        let batch = self.commit(plan);
        self.lifecycle.send_batch_draining(batch, store_residue)
    }

    /// Apply the row writes one publish justifies: exactly the entries the batch
    /// carries advance, and the removal facts it announces flip in the same pass.
    /// Only [`Self::deliver`] calls this, and only after the ordering door
    /// admitted the batch.
    fn commit(&mut self, plan: PublishPlan) -> ResultBatch {
        for path_id in &plan.announcing {
            if let Some(PublishPhase::Removed { announced }) = self.delivered.get_mut(path_id) {
                *announced = true;
            }
        }
        for path_id in &plan.expiring {
            self.delivered.remove(path_id);
        }
        for (path_id, report) in plan.staging {
            self.delivered
                .insert(path_id, PublishPhase::Published { report });
        }
        plan.batch
    }

    /// The batch projection of the rows, as a PLAN: the one pass over this
    /// block's solve output that classifies each admitted result against its row,
    /// names the published rows the block no longer admits, and names the
    /// removals still pending — WITHOUT writing a row.
    ///
    /// The writes it justifies are the plan's `announcing`/`expiring`/`staging`;
    /// [`Self::commit`] applies them, and only [`Self::deliver`] calls that, after
    /// the ordering door admitted the batch.
    fn plan_publish(
        &self,
        results: &HashMap<u64, SolvePathResult>,
        stamp: SolveStamp,
        metadata: &BlockMetadata,
        inline_payloads: &HashMap<u64, SimulatedPathResult>,
        owner: AdmissionSeam,
    ) -> PublishPlan {
        let results_block = stamp.block;
        let solve_anchor = stamp.anchor;
        // The dispatchability rule and the reasoning behind it have ONE home
        // ([{`is_dispatchable`}]): a block no solve has anchored yet defers its
        // candidates, and this publish says so once.
        if !is_dispatchable(stamp) && !results.is_empty() {
            op_warn!(
                domain = solver,
                results = results.len(),
                "delivery: deferring {} candidate(s) — no solve anchor yet (results_block=0)",
                results.len(),
            );
        }
        // The removal facts this publish announces (each row's `announced` flips
        // on commit). Announced even at an un-anchored block: a deregistration is
        // not a candidate, so the solve-anchor guard has nothing to defer.
        let announcing = self.pending_removals();
        let mut fresh: Vec<(u64, SolvePathResult)> = Vec::new();
        let mut updated: Vec<(u64, SolvePathResult)> = Vec::new();
        let mut expiring: Vec<u64> = Vec::new();
        if is_dispatchable(stamp) {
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
            expiring = self
                .delivered
                .iter()
                .filter(|(&id, row)| {
                    matches!(row, PublishPhase::Published { .. }) && !admitted.contains(&id)
                })
                .map(|(&id, _)| id)
                .collect();
            for (&id, report) in results {
                if !admitted.contains(&id) {
                    continue;
                }
                match self.plan_staged(id, report, true) {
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
        // The store entries this publish's drain destroys WITHOUT the batch
        // carrying them: a payload staged for a path the publish does not admit
        // is staging no row promised, and the drain is wholesale, so a terminal
        // discard owes them a name beside the batch's own payloads.
        let store_residue = StoreResidue::new(
            inline_payloads
                .keys()
                .copied()
                .filter(|id| !payloads.contains_key(id)),
        );
        // The publish's exporter lineage, captured ONCE under the entered
        // block span and carried on the batch so every downstream span of this
        // block's work (simulate fan-out, verifier, submit) attaches exactly
        // it, never a neighbouring block's trace family.
        let lineage = lineage_for(results_block, solve_anchor);
        // The rows this publish advances are exactly the entries the batch
        // carries, read off the classification instead of re-derived.
        let staging: Vec<(u64, SolvePathResult)> =
            fresh.iter().chain(updated.iter()).cloned().collect();
        PublishPlan {
            batch: ResultBatch {
                solve_block: results_block,
                solve_anchor,
                timestamp: metadata.timestamp,
                base_fee_per_gas: metadata.base_fee_per_gas,
                gas_used: metadata.gas_used,
                gas_limit: metadata.gas_limit,
                fresh,
                updated,
                expired: expiring.clone(),
                removed: announcing.clone(),
                payloads,
                lineage,
            },
            announcing,
            expiring,
            staging,
            store_residue,
        }
    }
    /// The removal facts that have not been announced yet, by id. One
    /// deregistration reaches the driver in exactly one batch — the plan carries
    /// them and [`Self::commit`] flips each row's `announced` in the same pass —
    /// and the row stays removed afterwards.
    fn pending_removals(&self) -> Vec<u64> {
        self.delivered
            .iter()
            .filter(|(_, row)| matches!(row, PublishPhase::Removed { announced: false }))
            .map(|(&path_id, _)| path_id)
            .collect()
    }
    /// One path's publish decision, read from its row: the entry the batch would
    /// carry, or `None` when the row already agrees with the report.
    ///
    /// `announces_removals` says whether THIS publish also announces the path's
    /// pending removal — the sweep does, the streaming bridge does not
    /// (announcements are the sweep's) — so the figures phase read here is the
    /// one the committed row will have: a pending removal announced in this very
    /// batch publishes `fresh` beside its removal fact, while one the streaming
    /// bridge meets waits for the announcing publish (the removal wins).
    ///
    /// Read only: [`Self::commit`] writes the row the entry was classified
    /// against, so a refused publish leaves every row as it found it.
    fn plan_staged(
        &self,
        path_id: u64,
        report: &SolvePathResult,
        announces_removals: bool,
    ) -> Option<StageOutcome> {
        let outcome = match self.delivered.get(&path_id) {
            Some(PublishPhase::Removed { announced: false }) if !announces_removals => return None,
            Some(PublishPhase::Published { report: published }) if published == report => {
                return None;
            }
            Some(PublishPhase::Published { .. }) => StageOutcome::Updated(report.clone()),
            Some(PublishPhase::Removed { .. }) | None => StageOutcome::Fresh(report.clone()),
        };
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
    /// Semantics mirror [`Self::diff_and_send`]: anchor gate + profit window,
    /// the same [`Self::plan_staged`] discrimination, and the same ordering
    /// door taken before the row moves. No-op without a live channel and after
    /// engine close (the lifecycle batch contract).
    pub fn emit_single_result_batch(
        &mut self,
        stamp: SolveStamp,
        metadata: &BlockMetadata,
        path_id: u64,
        result: &SolvePathResult,
        payload: Option<&SimulatedPathResult>,
        owner: AdmissionSeam,
    ) -> BatchSend {
        let plan = self.plan_single_result(stamp, metadata, path_id, result, payload, owner);
        self.deliver(plan)
    }

    /// The streaming bridge's plan: one entry, classified against its row and
    /// held until the ordering door admits it, exactly as the sweep's is.
    ///
    /// Announcements are the sweep's, so a pending removal withholds the entry
    /// ([`Self::plan_staged`] with `announces_removals = false`).
    fn plan_single_result(
        &self,
        stamp: SolveStamp,
        metadata: &BlockMetadata,
        path_id: u64,
        result: &SolvePathResult,
        payload: Option<&SimulatedPathResult>,
        owner: AdmissionSeam,
    ) -> PublishPlan {
        let results_block = stamp.block;
        let solve_anchor = stamp.anchor;
        let mut fresh: Vec<(u64, SolvePathResult)> = Vec::new();
        let mut updated: Vec<(u64, SolvePathResult)> = Vec::new();
        if is_dispatchable(stamp) && self.admit(owner, path_id, result, metadata) {
            match self.plan_staged(path_id, result, false) {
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
        // The one row this publish advances is exactly the entry it carries.
        let staging: Vec<(u64, SolvePathResult)> =
            fresh.iter().chain(updated.iter()).cloned().collect();
        PublishPlan {
            batch: ResultBatch {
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
            },
            announcing: Vec::new(),
            expiring: Vec::new(),
            staging,
            // The streamed entry's publish clears no store, so nothing beyond
            // its own payload is destroyed and no residue can be named.
            store_residue: StoreResidue::default(),
        }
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
/// Whether a solve stamp names a block the delivery may dispatch at.
///
/// A `0` block means no real solve has anchored the batch yet: the strategy
/// sims each candidate at its `solve_block` (= the stamp's block), so a 0 would
/// execute every tracked pool as an EOA at block 0 (`eth_getCode(0)` →
/// `KECCAK_EMPTY` → the Sim DB invariant panic). `results_block` is only
/// advanced by a real solve (`rebuild_and_solve_affected` /
/// `solve_all_paths`); registration-time eager solves
/// (`register_and_solve_path`) and backfill (the Backfilled phase runs no solve)
/// leave it 0 until the first live `on_drain` solve. Until then a publish
/// carries an EMPTY batch (metadata only) and advances NO row, so the deferred
/// candidates are re-delivered once a real solve anchors them.
///
/// The debounced sweep and the streaming single-entry batch both read this ONE
/// rule, over the block cursor's own anchor reading.
#[must_use]
const fn is_dispatchable(stamp: SolveStamp) -> bool {
    stamp.block != 0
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
    // Snapshot the worker-resolved inline payloads for this publish;
    // the delivery ships the entries for the delivered paths and drops the
    // rest.
    let inline_payloads: HashMap<u64, crate::arb_engine::inline_sim::SimulatedPathResult> = engine
        .cycle
        .inline_payloads
        .iter()
        .map(|e| (*e.key(), e.value().clone()))
        .collect();
    // The floor's counting seam for this batch: the walk's inline gate owns the
    // count when it is armed — its suppressions are the ones that prevented the
    // sims, and the window's re-floor of those candidates is the same decision.
    let owner = AdmissionSeam::of_cycle(engine.cycle.inline_sim_posture());
    let coordinates = engine.cycle.cursor.coordinates();
    let outcome = engine.delivery.diff_and_send(
        &results_snapshot,
        SolveStamp {
            block: results_block,
            anchor: coordinates.results_anchor,
        },
        metadata,
        &inline_payloads,
        owner,
    );
    // The store drains on the publish that SHIPS its payloads, and an ordering
    // refusal ships none: it holds the batch for the next publish, which
    // re-derives the same candidates from the ROWS — and the rows carry no
    // payloads. Draining before the door answered would leave that retry with a
    // candidate it can no longer simulate. The rule is the outcome's own
    // (`BatchSend::payload_store`), so a terminal discard drains the store in the
    // same decision that names — on the discard record — every payload it
    // destroys: the batch's own, whose rows advanced with it, AND the store
    // residue for paths this publish never admitted, which the plan handed to the
    // door beside them (`StoreResidue`). The drain is wholesale and the channel is
    // terminal, so that residue has no later observation to appear in — which is
    // what makes the one record the whole loss.
    if outcome.payload_store() == PayloadStore::Spent {
        engine.cycle.inline_payloads.clear();
    }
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
    use crate::arb_engine::block_cursor::BlockCoordinates;
    use crate::arb_engine::delivery_lifecycle::{DiscardedBatch, HeldBatch};
    use crate::arb_engine::session_events::SequenceRefusal;
    use ::degenbot_pools::solve::{HopGasProfile, MEASURED_GAS_FLOOR};
    use alloy::primitives::U256;
    use degenbot_core::channel_lifecycle::SendOutcome;
    /// A block whose base fee a gas consumer can READ: `metered()`
    /// states no base fee at all, and the floor now refuses an unpriced block
    /// (an unread base fee is an absence, never a zero gas term), so a delivery
    /// test that expects candidates to publish must state one.
    fn metered() -> BlockMetadata {
        BlockMetadata {
            timestamp: 1,
            base_fee_per_gas: Some(1_000_000_000),
            gas_used: 0,
            gas_limit: 30_000_000,
        }
    }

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
    /// ONE dispatchability rule for both publish paths: the block the debounced
    /// sweep defers (no solve has anchored it) is the block the streaming path
    /// refuses, and the anchored block both publish.
    #[test]
    fn both_publish_paths_agree_a_block_without_a_solve_anchor_is_undispatchable() {
        let metadata = metered();
        let result = solve_result(500);
        let mut results: HashMap<u64, SolvePathResult> = HashMap::new();
        results.insert(1, result.clone());

        for (results_block, dispatchable) in [(0u64, false), (42u64, true)] {
            // The cursor's ONE reading builds the stamp both paths read.
            let coordinates = BlockCoordinates {
                results_block,
                results_anchor: None,
                last_processed_block: None,
                last_solved_block: 0,
                has_logs_this_block: false,
            };
            assert_eq!(
                coordinates.is_anchored(),
                dispatchable,
                "the cursor's anchor reading agrees with the stamp it builds"
            );
            let stamp = SolveStamp {
                block: coordinates.results_block,
                anchor: coordinates.results_anchor,
            };
            let published = if dispatchable { vec![1] } else { Vec::new() };

            let (sweep_tx, mut sweep_rx) = mpsc::unbounded_channel();
            let mut sweep = DeliveryPolicy::default();
            let _ = sweep.set_result_channel(sweep_tx);
            let _ = sweep.diff_and_send(
                &results,
                stamp,
                &metadata,
                &HashMap::default(),
                AdmissionSeam::DeliveryWindow,
            );
            let swept = crate::arb_engine::test_harness::expect_batch(sweep_rx.try_recv())
                .expect("the sweep publishes a batch even when it defers the candidates");
            assert_eq!(
                swept.fresh.iter().map(|(id, _)| *id).collect::<Vec<u64>>(),
                published,
                "the sweep publishes exactly the dispatchable block's candidates"
            );

            let (stream_tx, mut stream_rx) = mpsc::unbounded_channel();
            let mut stream = DeliveryPolicy::default();
            let _ = stream.set_result_channel(stream_tx);
            let _ = stream.emit_single_result_batch(
                stamp,
                &metadata,
                1,
                &result,
                None,
                AdmissionSeam::DeliveryWindow,
            );
            let streamed = crate::arb_engine::test_harness::expect_batch(stream_rx.try_recv())
                .expect("the streaming path publishes a batch");
            assert_eq!(
                streamed
                    .fresh
                    .iter()
                    .map(|(id, _)| *id)
                    .collect::<Vec<u64>>(),
                published,
                "the streaming path reads the SAME rule as the sweep"
            );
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
            &metered(),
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
            &metered(),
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
            &metered(),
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
            &metered(),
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
            &metered(),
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
            &metered(),
            &HashMap::default(),
            AdmissionSeam::DeliveryWindow,
        );
        assert_eq!(
            sent,
            BatchSend::Closed(crate::arb_engine::delivery_lifecycle::DiscardedBatch {
                removed: vec![1],
                payloads: Vec::new(),
                store_residue: StoreResidue::default(),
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
            &metered(),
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

    /// A block tick, for a test that publishes through the ORDERED door.
    fn notification(number: u64) -> crate::arb_engine::BlockNotification {
        crate::arb_engine::BlockNotification {
            number,
            timestamp: 1,
            base_fee_per_gas: Some(1_000_000_000),
            gas_used: 0,
            gas_limit: 30_000_000,
        }
    }

    /// WGRVKK-F08 (sweep bridge): the ordering door's refusal must not be a
    /// one-way loss. A publish refused because the stream has not carried its
    /// block clock cannot have advanced a row — the candidate stays eligible, so
    /// the publish that follows the clock ships it as the fresh entry it always
    /// was (retry-by-republish: one candidate, one row, no duplicate).
    #[test]
    fn a_publish_refused_by_the_ordering_door_holds_its_candidates_for_the_next_publish() {
        let metadata = metered();
        let mut policy = DeliveryPolicy::default();
        // The ORDERED door: the policy publishes on the session's one stream and
        // no header edge has carried a clock yet.
        let source = policy.lifecycle.source_handle();
        let (tx, mut rx) = mpsc::unbounded_channel();
        source
            .attach(tx)
            .expect("the session's ordered door attaches");

        let mut results: HashMap<u64, SolvePathResult> = HashMap::new();
        results.insert(1, solve_result(500));
        // A deregistration awaiting its one announcement: the terminal fact class
        // that has no re-derivation at all, so a hold must name it too.
        policy.on_path_deregistered(2, true);
        let stamp = SolveStamp {
            block: 42,
            anchor: None,
        };

        let refused = policy.diff_and_send(
            &results,
            stamp,
            &metadata,
            &HashMap::default(),
            AdmissionSeam::DeliveryWindow,
        );
        assert_eq!(
            refused,
            BatchSend::OutOfOrder {
                held: HeldBatch {
                    fresh: vec![1],
                    updated: Vec::new(),
                    expired: Vec::new(),
                    removed: vec![2],
                },
                refusal: SequenceRefusal::BatchBeforeBlock {
                    batch_block: 42,
                    clock: None,
                },
            },
            "the refusal names the facts it held, so nothing vanishes silently"
        );
        assert!(
            !policy.is_published(1),
            "a refused publish must advance NO row, or the candidate is lost for good"
        );
        assert_eq!(
            policy.phase(2),
            Some(&PublishPhase::Removed { announced: false }),
            "a refused publish must not spend the removal's one announcement"
        );
        assert!(
            rx.try_recv().is_err(),
            "the refused batch never reached the transport"
        );

        // The clock arrives, and the retry is the same publish.
        assert_eq!(source.send_block(notification(42)), SendOutcome::Delivered);
        assert_eq!(
            policy.diff_and_send(
                &results,
                stamp,
                &metadata,
                &HashMap::default(),
                AdmissionSeam::DeliveryWindow,
            ),
            BatchSend::Delivered,
            "the retried publish is admitted once the clock is on the stream"
        );
        assert!(
            matches!(rx.try_recv(), Ok(SessionEvent::Block(block)) if block.number == 42),
            "the block arm precedes the batch"
        );
        let batch = crate::arb_engine::test_harness::expect_batch(rx.try_recv())
            .expect("the retried publish delivers its batch");
        assert_eq!(
            batch.fresh,
            vec![(1, solve_result(500))],
            "the held candidate lands on the retry, as the fresh entry it was"
        );
        assert!(
            batch.updated.is_empty(),
            "the held candidate is not also re-shipped as an update"
        );
        assert_eq!(
            batch.removed,
            vec![2],
            "the held removal fact is announced exactly once, by the retry"
        );
        assert_eq!(
            policy.phase(1),
            Some(&PublishPhase::Published {
                report: solve_result(500)
            }),
            "the row agrees with the one batch that landed"
        );
        assert_eq!(
            policy.phase(2),
            Some(&PublishPhase::Removed { announced: true })
        );
        assert!(rx.try_recv().is_err(), "one candidate, one batch");
    }

    /// WGRVKK-F08 (streaming bridge): the single-result streaming path stages its
    /// row before it sends exactly as the sweep does, so it carries the same
    /// hole — a refused streaming entry must hold its row, not consume it.
    #[test]
    fn a_streamed_entry_refused_by_the_ordering_door_holds_its_row_for_the_next_publish() {
        let metadata = metered();
        let mut policy = DeliveryPolicy::default();
        let source = policy.lifecycle.source_handle();
        let (tx, mut rx) = mpsc::unbounded_channel();
        source
            .attach(tx)
            .expect("the session's ordered door attaches");

        let report = solve_result(500);
        let stamp = SolveStamp {
            block: 42,
            anchor: None,
        };

        let refused = policy.emit_single_result_batch(
            stamp,
            &metadata,
            1,
            &report,
            None,
            AdmissionSeam::DeliveryWindow,
        );
        assert_eq!(
            refused,
            BatchSend::OutOfOrder {
                held: HeldBatch {
                    fresh: vec![1],
                    updated: Vec::new(),
                    expired: Vec::new(),
                    removed: Vec::new(),
                },
                refusal: SequenceRefusal::BatchBeforeBlock {
                    batch_block: 42,
                    clock: None,
                },
            },
            "the refusal names the entry it held, so nothing vanishes silently"
        );
        assert!(
            policy.phase(1).is_none(),
            "a refused streamed entry must leave no row behind"
        );
        assert!(
            rx.try_recv().is_err(),
            "the refused entry never reached the transport"
        );

        assert_eq!(source.send_block(notification(42)), SendOutcome::Delivered);
        assert_eq!(
            policy.emit_single_result_batch(
                stamp,
                &metadata,
                1,
                &report,
                None,
                AdmissionSeam::DeliveryWindow,
            ),
            BatchSend::Delivered,
            "the retried streamed entry is admitted once the clock is on the stream"
        );
        assert!(
            matches!(rx.try_recv(), Ok(SessionEvent::Block(block)) if block.number == 42),
            "the block arm precedes the batch"
        );
        let batch = crate::arb_engine::test_harness::expect_batch(rx.try_recv())
            .expect("the retried streamed entry delivers");
        assert_eq!(
            batch.fresh,
            vec![(1, report.clone())],
            "the held entry lands on the retry as the fresh entry it was"
        );
        assert_eq!(
            policy.phase(1),
            Some(&PublishPhase::Published { report }),
            "the row agrees with the one batch that landed"
        );

        // One row, two writers: the sweep that follows finds the row published
        // and re-ships nothing.
        let mut results: HashMap<u64, SolvePathResult> = HashMap::new();
        results.insert(1, solve_result(500));
        policy.diff_and_send(
            &results,
            stamp,
            &metadata,
            &HashMap::default(),
            AdmissionSeam::DeliveryWindow,
        );
        let sweep = crate::arb_engine::test_harness::expect_batch(rx.try_recv())
            .expect("the sweep still sends its metadata batch");
        assert!(
            sweep.fresh.is_empty() && sweep.updated.is_empty(),
            "the sweep does not re-ship the retried entry"
        );
    }

    /// ONE inline-sim payload, so a batch's `payloads` map is NON-empty: the
    /// condition a payload-preservation test has to state, because an empty map
    /// survives any amount of clearing.
    fn inline_payload(path_id: u64) -> SimulatedPathResult {
        SimulatedPathResult {
            path_id,
            gross_profit: U256::from(1_000u64),
            net_profit: U256::from(900u64),
            gas_used: 300_000,
            priority_fee: 2,
            base_fee_next: 30,
            execute_calldata: vec![1, 2, 3],
            access_list: None,
            captured_swaps: Vec::new(),
            hop_count: 1,
            failure: None,
        }
    }

    /// The debounced sweep drains the engine's payload store (`inline_payloads`)
    /// once per publish, and the ordering refusal re-derives the batch from the
    /// ROWS — which carry no payloads. So the store is an input the refusal
    /// cannot reconstruct: it drains on the publish the door admitted, never on
    /// one the door held.
    #[test]
    fn a_refused_publish_keeps_its_inline_payloads_so_the_retry_delivers_the_candidate_with_its_payload(
    ) {
        use crate::arb_engine::solve_cycle::{ClampReport, ClampStatus};

        let mut engine = ArbitrageEngine::new();
        let source = engine.delivery.lifecycle.source_handle();
        let (tx, mut rx) = mpsc::unbounded_channel();
        source
            .attach(tx)
            .expect("the session's ordered door attaches");

        let path_id = 7u64;
        engine.cycle.results.insert(
            path_id,
            ClampReport::for_test(solve_result(500), ClampStatus::Exact),
        );
        engine.cycle.cursor.set_results_block_for_test(42);
        engine
            .cycle
            .inline_payloads
            .insert(path_id, inline_payload(path_id));

        // No header edge has carried the block clock, so the publish is refused
        // before it stages anything.
        compute_diff_and_send(&mut engine, &metered());
        assert!(
            engine.cycle.inline_payloads.contains_key(&path_id),
            "a refused publish holds its batch, so the payload that batch would have shipped \
             must still be in the store"
        );
        assert!(
            !engine.delivery.delivered.contains_key(&path_id),
            "the refusal advanced no row"
        );
        assert!(
            rx.try_recv().is_err(),
            "the refused batch never reached the transport"
        );

        assert_eq!(source.send_block(notification(42)), SendOutcome::Delivered);
        assert!(
            matches!(rx.try_recv(), Ok(SessionEvent::Block(block)) if block.number == 42),
            "the block arm precedes the batch"
        );
        compute_diff_and_send(&mut engine, &metered());
        let batch = crate::arb_engine::test_harness::expect_batch(rx.try_recv())
            .expect("the retried publish delivers its batch");
        assert_eq!(
            batch.fresh.iter().map(|(id, _)| *id).collect::<Vec<u64>>(),
            vec![path_id],
            "the held candidate lands on the retry"
        );
        assert_eq!(
            batch.payloads.get(&path_id),
            Some(&inline_payload(path_id)),
            "the retry delivers the candidate with the payload the refusal held"
        );
    }

    /// The streaming bridge reads the payload its batch carries from the SAME
    /// store, at the merge site, so a refusal leaves the entry deliverable only
    /// if the store survives it — and the sweep that runs beside the stream is
    /// the writer that would drain it.
    #[test]
    fn a_refused_streamed_publish_keeps_its_inline_payloads_so_the_retry_delivers_the_candidate_with_its_payload(
    ) {
        use crate::arb_engine::solve_cycle::{ClampReport, ClampStatus};

        let mut engine = ArbitrageEngine::new();
        let source = engine.delivery.lifecycle.source_handle();
        let (tx, mut rx) = mpsc::unbounded_channel();
        source
            .attach(tx)
            .expect("the session's ordered door attaches");

        let path_id = 7u64;
        let report = solve_result(500);
        engine.cycle.results.insert(
            path_id,
            ClampReport::for_test(report.clone(), ClampStatus::Exact),
        );
        engine.cycle.cursor.set_results_block_for_test(42);
        engine
            .cycle
            .inline_payloads
            .insert(path_id, inline_payload(path_id));

        // The sweep at the same unclocked block runs first and is refused: the
        // streamed entry's payload is still the store's to keep.
        compute_diff_and_send(&mut engine, &metered());
        let payload_now = engine
            .cycle
            .inline_payloads
            .get(&path_id)
            .map(|e| e.value().clone());
        assert_eq!(
            payload_now,
            Some(inline_payload(path_id)),
            "a refused sweep must not drain the store the streaming bridge reads"
        );

        let stamp = SolveStamp {
            block: 42,
            anchor: None,
        };
        let seam = AdmissionSeam::of_cycle(engine.cycle.inline_sim_posture());
        let refused = engine.delivery.emit_single_result_batch(
            stamp,
            &metered(),
            path_id,
            &report,
            payload_now.as_ref(),
            seam,
        );
        assert!(
            matches!(refused, BatchSend::OutOfOrder { .. }),
            "the streamed entry is refused by the ordering door: {refused:?}"
        );
        assert!(
            !engine.delivery.delivered.contains_key(&path_id),
            "a refused streamed entry advances no row"
        );
        assert!(
            rx.try_recv().is_err(),
            "the refused entry never reached the transport"
        );

        assert_eq!(source.send_block(notification(42)), SendOutcome::Delivered);
        assert!(
            matches!(rx.try_recv(), Ok(SessionEvent::Block(block)) if block.number == 42),
            "the block arm precedes the batch"
        );
        let payload_now = engine
            .cycle
            .inline_payloads
            .get(&path_id)
            .map(|e| e.value().clone());
        let seam = AdmissionSeam::of_cycle(engine.cycle.inline_sim_posture());
        assert_eq!(
            engine.delivery.emit_single_result_batch(
                stamp,
                &metered(),
                path_id,
                &report,
                payload_now.as_ref(),
                seam,
            ),
            BatchSend::Delivered,
            "the retried streamed entry is admitted once the clock is on the stream"
        );
        let batch = crate::arb_engine::test_harness::expect_batch(rx.try_recv())
            .expect("the retried streamed entry delivers");
        assert_eq!(
            batch.payloads.get(&path_id),
            Some(&inline_payload(path_id)),
            "the retried streamed entry carries the payload the refusal held"
        );
    }

    /// The two transport answers that END a batch: the stream was already closed,
    /// or its receiver had vanished by the time the batch arrived.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum TerminalArm {
        Closed,
        ReceiverGone,
    }

    impl TerminalArm {
        /// The arm's name, so a failure says which arm lost the payload.
        const fn name(self) -> &'static str {
            match self {
                Self::Closed => "Closed",
                Self::ReceiverGone => "ReceiverGone",
            }
        }

        /// The record a publish must return for a batch that carried each of
        /// `carried`'s payloads, drained the store residue `residue`, and had no
        /// removal fact.
        fn discarded(self, carried: &[u64], residue: &[u64]) -> BatchSend {
            let discarded = DiscardedBatch {
                removed: Vec::new(),
                payloads: carried.to_vec(),
                store_residue: StoreResidue::new(residue.iter().copied()),
            };
            match self {
                Self::Closed => BatchSend::Closed(discarded),
                Self::ReceiverGone => BatchSend::ReceiverGone(discarded),
            }
        }
    }

    /// A writer that keeps what a captured subscriber rendered — the seam for a
    /// report line that no return value carries.
    #[derive(Clone, Default)]
    struct Rendered(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for Rendered {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0
                .lock()
                .expect("the capture mutex is not poisoned")
                .extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl Rendered {
        fn text(&self) -> String {
            String::from_utf8_lossy(&self.0.lock().expect("the capture mutex is not poisoned"))
                .into_owned()
        }
    }

    /// What the production drain left of the payload store a publish drew from:
    /// whether a payload the batch carried survived it, and whether one the
    /// publish never selected (the residue) did.
    struct StoreAfterDrain {
        carried: bool,
        residue: bool,
    }

    /// Drive ONE publish into a terminal transport arm with a payload staged for
    /// every carried path, plus `residue_ids` staged WITHOUT a result — the
    /// store entries a publish of this block never admits. Returns the outcome it
    /// reported and what the drain left of the store.
    fn terminal_publish(
        arm: TerminalArm,
        carried_ids: &[u64],
        residue_ids: &[u64],
        rendered: &Rendered,
    ) -> (BatchSend, StoreAfterDrain) {
        use crate::arb_engine::solve_cycle::{ClampReport, ClampStatus};

        let mut engine = ArbitrageEngine::new();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let source = engine.delivery.lifecycle.source_handle();
        source
            .attach(tx)
            .expect("the session's ordered door attaches");
        assert_eq!(source.send_block(notification(42)), SendOutcome::Delivered);
        assert!(
            matches!(rx.try_recv(), Ok(SessionEvent::Block(block)) if block.number == 42),
            "the batch's clock is on the stream, so only the transport can answer"
        );
        match arm {
            TerminalArm::Closed => {
                let _ = engine.delivery.lifecycle.close();
            }
            TerminalArm::ReceiverGone => drop(rx),
        }

        for &path_id in carried_ids {
            engine.cycle.results.insert(
                path_id,
                ClampReport::for_test(solve_result(500), ClampStatus::Exact),
            );
            engine
                .cycle
                .inline_payloads
                .insert(path_id, inline_payload(path_id));
        }
        // The residue: a payload with no result behind it, so this block's
        // publish has no entry for the path and the batch cannot carry it.
        for &path_id in residue_ids {
            engine
                .cycle
                .inline_payloads
                .insert(path_id, inline_payload(path_id));
        }
        engine.cycle.cursor.set_results_block_for_test(42);

        let results: HashMap<u64, SolvePathResult> = engine
            .cycle
            .results
            .iter()
            .map(|r| (*r.key(), r.value().result.clone()))
            .collect();
        let payloads: HashMap<u64, SimulatedPathResult> = engine
            .cycle
            .inline_payloads
            .iter()
            .map(|e| (*e.key(), e.value().clone()))
            .collect();
        let seam = AdmissionSeam::of_cycle(engine.cycle.inline_sim_posture());
        let writer = rendered.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::DEBUG)
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        let outcome = tracing::subscriber::with_default(subscriber, || {
            let outcome = engine.delivery.diff_and_send(
                &results,
                SolveStamp {
                    block: 42,
                    anchor: None,
                },
                &metered(),
                &payloads,
                seam,
            );
            // The production route owns the store: the same publish that lost the
            // payloads is the one that drains them.
            compute_diff_and_send(&mut engine, &metered());
            outcome
        });
        for &path_id in carried_ids {
            assert_eq!(
                engine.delivery.phase(path_id),
                Some(&PublishPhase::Published {
                    report: solve_result(500)
                }),
                "the rows advanced with the batch that never landed"
            );
        }
        // The premise the residue arm rests on: the publish never admitted the
        // path, so no row promised its payload and the batch cannot carry it.
        for &path_id in residue_ids {
            assert_eq!(
                engine.delivery.phase(path_id),
                None,
                "fixture: a residue path is one this publish never admitted"
            );
        }
        (
            outcome,
            StoreAfterDrain {
                carried: carried_ids
                    .iter()
                    .any(|path_id| engine.cycle.inline_payloads.contains_key(path_id)),
                residue: residue_ids
                    .iter()
                    .any(|path_id| engine.cycle.inline_payloads.contains_key(path_id)),
            },
        )
    }

    /// A discard is a loss the ROWS cannot repeat: `commit` advanced them with the
    /// batch, and the publisher drains the payload store the batch was staged
    /// from. So a batch that meets a closed stream — or a receiver that vanished
    /// — must name the inline payloads it destroys: the candidate's resolved
    /// calldata for this block, which no later publish can reconstruct.
    #[test]
    fn a_discarded_batch_reports_the_inline_payloads_it_destroys() {
        // Two payloads, so the record is the batch's whole map (sorted) rather
        // than one entry that happened to be the only one.
        let path_ids = [7u64, 9u64];
        for arm in [TerminalArm::Closed, TerminalArm::ReceiverGone] {
            let rendered = Rendered::default();
            let (outcome, after) = terminal_publish(arm, &path_ids, &[], &rendered);

            assert_eq!(
                outcome,
                arm.discarded(&path_ids, &[]),
                "the {} arm names the payloads it destroyed",
                arm.name()
            );
            assert!(
                !after.carried,
                "the {} arm's publish drains the store it could not ship",
                arm.name()
            );
            let report = rendered.text();
            assert!(
                report.contains("payloads=[7, 9]"),
                "the {} arm's report must name the payloads it destroyed: {report}",
                arm.name()
            );
        }
    }

    /// The store a publisher drains is WIDER than the batch it ships: a payload
    /// staged for a path this publish never admitted is staging no row promised,
    /// but the drain that spends the store is wholesale, so a terminal arm
    /// destroys that residue too. Destroyed-and-unnamed is the exact loss the
    /// discard record exists to prevent, so a terminal drain must inventory the
    /// whole store it destroys, not only the batch's map.
    #[test]
    fn a_terminal_drain_reports_the_store_residue_it_destroys() {
        // One carried payload and TWO residue ids: the record must be the
        // store's leftover set, not one entry that happened to be behind.
        let carried = [7u64];
        let residue = [11u64, 13u64];
        for arm in [TerminalArm::Closed, TerminalArm::ReceiverGone] {
            let rendered = Rendered::default();
            let (outcome, after) = terminal_publish(arm, &carried, &residue, &rendered);

            assert!(
                !after.carried,
                "premise: the {} arm's publish drains the batch's own payloads",
                arm.name()
            );
            assert!(
                !after.residue,
                "the {} arm's drain destroys the residue it never selected",
                arm.name()
            );
            assert_eq!(
                outcome.discarded().map(|record| &record.store_residue.ids),
                Some(&vec![11, 13]),
                "the {} arm's record must inventory the residue its drain destroys",
                arm.name()
            );
            assert_eq!(
                outcome.discarded().map(|record| record.payloads.as_slice()),
                Some(&carried[..]),
                "the {} arm still names exactly the payloads the batch carried",
                arm.name()
            );
            let report = rendered.text();
            assert!(
                report.contains("store_residue=[11, 13]"),
                "the {} arm's report must name the residue its drain destroys: {report}",
                arm.name()
            );
        }
    }
}
