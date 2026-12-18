//! `ReorgCoordinator` — optimistic per-event journal rollback (ADR-006 D4).
//!
//! The path is per-event and per-pool (the shape `dispatch_log` has), never a
//! bulk restore that treats one `removed: true` log as "every pool + every
//! resolved hop + every path pool":
//!
//! - Pump, on a WS log with `removed: true`, calls
//!   `self.reorg_coordinator.dispatch_reorg_log(&log, reorg_parent.as_ref())`
//!   — reorg is a coordinator concern, never a stage-hook seam. The engine
//!   re-solves at the next drained-settle gate from the freshly recorded
//!   `EpochDelta`.
//! - `ReorgCoordinator::dispatch_reorg_log` decodes the log to resolve the
//!   target `pool_id` (V2/V3 via `pool_id_by_address`, V4 via
//!   `pool_id_by_key`), RESTORES that pool's state via
//!   `BotState::restore_before_block` (every family reports `Result`), and
//!   records the pool into the `EpochDelta` (the sole dirt owner), returning
//!   `Ok(ReorgOutcome::Restored)` or `Ok(ReorgOutcome::IdempotentNoop)`.
//!
//! **Optimistic + order-insensitive.** The WS `removed: true` replay ordering
//! is unspecified by any standard. `ReorgJournal::restore_before_block` is
//! idempotent + order-insensitive (the trait and family impls in
//! `degenbot-pools/src/state/state_history.rs`): newest `< B` → no-op; newest
//! `≥ B` → while-loop pops every `back().block() >= B`. Chronological /
//! reverse-chronological / out-of-order all land at the same state.
//!
//! **`max_depth` graceful shutdown (NOT panic).** A `removed: true` event the
//! journal cannot serve → `Err(NoStatePriorToBlock)`, classified by
//! `has_state_prior_to` before any restore and re-checked from the restore's
//! own refusal. What that means is per family (see [`ReorgError`]): a
//! genesis-anchored journal rejects a target at or before its earliest
//! surviving delta, an anchorless V3/V4 journal only an empty one.
//! `dispatch_reorg_log` returns `Result<ReorgOutcome, ReorgError>`; the pump
//! treats `Restored` and `IdempotentNoop` as handled and on `Err` logs it,
//! sets its shutdown flag, and exits the loop — graceful shutdown, not a task
//! panic. Skipping a too-deep pool silently would leave stale state, a
//! correctness bug, so the restore is refused rather than skipped.
//!
//! **Lock order (D2):** `ReorgCoordinator` holds `Arc<Bot>`; restore takes
//! the `BotState` write guard (under the `Bot`'s shared `RwLock`), applies +
//! writes the landed-at state, then RELEASES before recording the touched
//! pool into the `EpochDelta`.

use alloy::rpc::types::Log;
use degenbot_core::{op_error, op_warn};
use std::sync::Arc;

use crate::bot_core::Bot;
#[cfg(test)]
use degenbot_core::fee::fee_ratio;

/// A reorg the journal cannot serve: it holds no state prior to the target.
///
/// What that means is per family, matching `BotState::has_state_prior_to` in
/// `degenbot-substrate`: a **genesis-anchored** journal (V2, Curve, Balancer,
/// Aerodrome) refuses a target at or before its earliest surviving delta,
/// while an **anchorless** V3/V4 journal refuses only an EMPTY one — its first
/// delta at the target pops back to registration state. Either way the pool
/// cannot be restored, so the pump shuts down gracefully.
#[derive(Debug)]
pub enum ReorgError {
    /// `pool_id`'s journal has no state at or before `block`.
    NoStatePriorToBlock { pool_id: u64, block: u64 },
}

/// The per-event state outcome of a reorg restore (modulo the too-deep error,
/// which is always an `Err`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReorgOutcome {
    /// The journal popped at least one delta; the pool's live state changed.
    Restored,
    /// No state changed: idempotent replay (newest delta already before the
    /// target) or the event resolved to an unregistered pool.
    IdempotentNoop,
}

impl ReorgCoordinator {
    /// Decode `log` (reusing the dispatch decoders), resolve its `pool_id`
    /// WITHOUT applying it forward, restore that pool's state to just before
    /// `log`'s block, then record it into the epoch `EpochDelta`.
    ///
    /// Telemetry: every resolved event emits a
    /// `degenbot.reorg.restore` span parented under `parent` (the pump's open
    /// `degenbot.reorg.window` episode span; `None` = detached — tests or
    /// out-of-window callers). The outcome (`reorg.action`) distinguishes a
    /// real journal rollback from an idempotent replay no-op and from an
    /// untracked pool, and the too-deep fault records an exception on the
    /// span before the caller shuts the pump down.
    ///
    /// Returns `Ok(ReorgOutcome)` on success (including the no-op cases).
    ///
    /// The removed event's CONTENT is unused — only its block number + pool
    /// identity (the journal's stored "before" values are the source of truth).
    ///
    /// # Errors
    ///
    /// Returns `Err(NoStatePriorToBlock)` when the pool's journal holds no
    /// state prior to the target — the refusal [`ReorgError`] documents per
    /// family. The pump shuts down gracefully.
    pub fn dispatch_reorg_log(
        &self,
        log: &Log,
        parent: Option<&tracing::Span>,
    ) -> Result<ReorgOutcome, ReorgError> {
        let bot = &*self.bot;
        // Decode the log to identify the target pool. Reuses the same decoder
        // registry as forward `dispatch_log` — a removed log carries the same
        // topics/data; we just don't `apply` it forward.
        let Some(decoded) = bot.try_decode_log(log) else {
            // Unrecognized / no decoder matches → no-op (same as forward
            // dispatch's unrecognized-path). A reorg for an unknown event
            // family is harmless. (No `restore` span: nothing decoded, so
            // there is no pool or kind to attribute.)
            return Ok(ReorgOutcome::IdempotentNoop);
        };
        let block = decoded.block_number();
        // one span per reorg event, named + attributed at the
        // boundary where the journal decision is made. The pump parent enters
        // the window span for the duration of this call, but the explicit
        // `parent:` link keeps the child correct even if that changes.
        let span = tracing::info_span!(
            parent: parent.and_then(tracing::Span::id),
            "degenbot.reorg.restore",
            reorg.block = block,
            reorg.action = tracing::field::Empty,
        );
        let _guard = span.enter();
        let Some(pool_id) = bot.resolve_pool_id(&decoded) else {
            // Pool not registered → no-op (parallel to forward dispatch's
            // `apply returns None` path). A pool outside the registry has no
            // epoch-ledger entry to record. Visible on the event span — an
            // untracked-pool replay is itself diagnostic.
            span.record("reorg.action", "unregistered_noop");
            return Ok(ReorgOutcome::IdempotentNoop);
        };
        span.record("pool.id", pool_id);

        // Classify too-deep before restoring: one predicate spans every
        // journal shape (genesis-anchored vs. anchorless), so all families
        // take the same `Err` path with no mutation attempted.
        if !bot.has_state_prior_to(pool_id, block) {
            span.record("reorg.action", "too_deep");
            op_error!(
                domain = pump,
                pool_id,
                block,
                "ReorgCoordinator: too-deep reorg — no journal state at or before the target"
            );
            return Err(ReorgError::NoStatePriorToBlock { pool_id, block });
        }
        // Idempotent-noop detection: the newest journal delta for
        // this pool is already strictly before the target, so the restore is a
        // guaranteed no-op pop (state history is order-insensitive). Recorded
        // as its own action — the share of redundant replay events is itself
        // diagnostic of the node's replay behavior.
        let newest_delta = bot.newest_journal_block(pool_id);
        let idempotent = newest_delta.is_some_and(|b| b < block);
        // The verb's refusal is the second chance to catch a journal that no
        // longer serves the target; nothing below records an outcome until it
        // returns `Ok`.
        self.restore_or_too_deep(&span, pool_id, block)?;
        if idempotent {
            span.record("reorg.action", "idempotent_noop");
            // restored pool re-enters the epoch ledger (its family
            // comes from the decode — no BotState classification).
            bot.record_pool_state_changed(pool_id, decoded.hop_type(), block);
            return Ok(ReorgOutcome::IdempotentNoop);
        }
        span.record("reorg.action", "restored");
        // `restore_pool_before_block` released the write guard internally;
        // record the pool into the epoch ledger (the engine re-solves at the
        // next drain tick; no separate reorg path in the engine).
        //
        // Visible per-pool unwind signal: confirms the coordinator did work —
        // without this the only observable symptom was a cancelled publish,
        // which leaves "duplicate block" indistinguishable from a reorg vs.
        // an unreliable-WS duplication. `warn!` (not `info!`) because a chain
        // reorg is an operator-actionable event, not routine traffic.
        op_warn!(
            domain = pump,
            pool_id,
            block,
            "ReorgCoordinator: restored pool to its pre-block state + recorded it in the epoch ledger"
        );
        bot.record_pool_state_changed(pool_id, decoded.hop_type(), block);
        Ok(ReorgOutcome::Restored)
    }

    /// Restore `pool_id` before `block`, mapping the journal's refusal onto
    /// [`ReorgError::NoStatePriorToBlock`] and recording
    /// `reorg.action = too_deep` on `span` — exactly once per refused reorg.
    ///
    /// The pre-classification in `dispatch_reorg_log` reads the journal under
    /// its own read guard and the verb takes its own write guard, so a journal
    /// that shrank between the two (a concurrent discard, a `max_depth` trim)
    /// refuses here instead of at the pre-check.
    fn restore_or_too_deep(
        &self,
        span: &tracing::Span,
        pool_id: u64,
        block: u64,
    ) -> Result<(), ReorgError> {
        match self.bot.restore_pool_before_block(pool_id, block) {
            Ok(()) => Ok(()),
            Err(err) => {
                span.record("reorg.action", "too_deep");
                op_error!(
                    domain = pump,
                    pool_id,
                    block,
                    restore.error = ?err,
                    "ReorgCoordinator: the journal refused the restore — no state prior to the target"
                );
                Err(ReorgError::NoStatePriorToBlock { pool_id, block })
            }
        }
    }
}

/// Thin struct wrapping `Arc<Bot>` — gives the ADR-006-named helper a real
/// home + its own test seam. Holds no own state; restoration delegates to
/// `BotState`, decode to `LogDispatcher`.
pub struct ReorgCoordinator {
    bot: Arc<Bot>,
}

impl ReorgCoordinator {
    #[must_use]
    pub fn new(bot: Arc<Bot>) -> Self {
        Self { bot }
    }
}

#[expect(clippy::unwrap_used, clippy::expect_used)]
#[cfg(test)]
mod tests {
    use super::*;
    use crate::bot_core::Bot;
    use ::degenbot_pools::{ReorgJournal, V2BlockDelta};
    use alloy::primitives::{aliases::U112, Address, Bytes, I256, U128, U256};
    use alloy::rpc::types::Log;
    use degenbot_pools::solve::HopType;
    use degenbot_pools::AffectedKey;
    use degenbot_pools::RegisterV2PoolParams;
    use hashbrown::HashMap;
    use std::sync::Arc;

    // Coordinator-level restores across arrival orders: each case drives a
    // removed `Sync` log through `dispatch_reorg_log` (decode -> restore ->
    // record), so a journal contract change fails in the crate that owns it
    // while the coordinator path keeps its own coverage.

    fn v2_genesis(block: u64, r0: u64, r1: u64) -> V2BlockDelta {
        V2BlockDelta {
            block,
            reserve0_before: U112::from(r0),
            reserve1_before: U112::from(r1),
            reserve0_after: U112::from(r0),
            reserve1_after: U112::from(r1),
        }
    }
    /// Duplicate removed event (same pool, same block) is a coordinator
    /// idempotent no-op: the first call restores to registration state and the
    /// second reports `IdempotentNoop` without moving state.
    #[test]
    fn duplicate_removed_event_is_an_idempotent_noop() {
        let pool_addr = Address::from([0x44u8; 20]);
        let (bot, pool_id) = bot_with_v2(pool_addr, 5);
        bot.dispatch_log(&make_sync_log(
            pool_addr,
            U256::from(1_500),
            U256::from(2_500),
            7,
            false,
        ));
        let coordinator = ReorgCoordinator::new(Arc::clone(&bot));
        let removed = make_sync_log(pool_addr, U256::ZERO, U256::ZERO, 7, true);
        assert!(matches!(
            coordinator
                .dispatch_reorg_log(&removed, None)
                .expect("first restore"),
            ReorgOutcome::Restored
        ));
        assert!(matches!(
            coordinator
                .dispatch_reorg_log(&removed, None)
                .expect("second restore"),
            ReorgOutcome::IdempotentNoop
        ));
        assert_eq!(
            bot.state_arc()
                .read_at(degenbot_substrate::state_lock::LockSite::Core)
                .pool_reserves(pool_id),
            Some((U256::from(1_000), U256::from(2_000), 5)),
            "state stays at registration reserves"
        );
    }

    /// Chronological removed events (D then C, D > C) unwind two single
    /// blocks through the coordinator, landing at pre-C.
    #[test]
    fn chronological_removed_events_land_at_pre_c() {
        let pool_addr = Address::from([0x45u8; 20]);
        let (bot, pool_id) = bot_with_v2(pool_addr, 5);
        bot.dispatch_log(&make_sync_log(
            pool_addr,
            U256::from(1_500),
            U256::from(2_500),
            6,
            false,
        ));
        bot.dispatch_log(&make_sync_log(
            pool_addr,
            U256::from(1_900),
            U256::from(2_900),
            8,
            false,
        ));
        let coordinator = ReorgCoordinator::new(Arc::clone(&bot));
        let removed = |block| make_sync_log(pool_addr, U256::ZERO, U256::ZERO, block, true);
        assert!(matches!(
            coordinator
                .dispatch_reorg_log(&removed(8), None)
                .expect("restore before 8"),
            ReorgOutcome::Restored
        ));
        assert_eq!(
            bot.state_arc()
                .read_at(degenbot_substrate::state_lock::LockSite::Core)
                .pool_reserves(pool_id),
            Some((U256::from(1_500), U256::from(2_500), 6)),
            "land at block-6 after-state"
        );
        assert!(matches!(
            coordinator
                .dispatch_reorg_log(&removed(6), None)
                .expect("restore before 6"),
            ReorgOutcome::Restored
        ));
        assert_eq!(
            bot.state_arc()
                .read_at(degenbot_substrate::state_lock::LockSite::Core)
                .pool_reserves(pool_id),
            Some((U256::from(1_000), U256::from(2_000), 5)),
            "land at genesis (pre-C)"
        );
    }

    /// Reverse-chronological removed events (C then D): the first call pops
    /// both at-or-after-block-6 deltas, the second is an idempotent no-op, and
    /// state stays at pre-C.
    #[test]
    fn reverse_chronological_removed_events_land_at_pre_c() {
        let pool_addr = Address::from([0x46u8; 20]);
        let (bot, pool_id) = bot_with_v2(pool_addr, 5);
        bot.dispatch_log(&make_sync_log(
            pool_addr,
            U256::from(1_500),
            U256::from(2_500),
            6,
            false,
        ));
        bot.dispatch_log(&make_sync_log(
            pool_addr,
            U256::from(1_900),
            U256::from(2_900),
            8,
            false,
        ));
        let coordinator = ReorgCoordinator::new(Arc::clone(&bot));
        let removed = |block| make_sync_log(pool_addr, U256::ZERO, U256::ZERO, block, true);
        assert!(matches!(
            coordinator
                .dispatch_reorg_log(&removed(6), None)
                .expect("restore before 6"),
            ReorgOutcome::Restored
        ));
        assert_eq!(
            bot.state_arc()
                .read_at(degenbot_substrate::state_lock::LockSite::Core)
                .pool_reserves(pool_id),
            Some((U256::from(1_000), U256::from(2_000), 5)),
            "land at genesis"
        );
        assert!(matches!(
            coordinator
                .dispatch_reorg_log(&removed(8), None)
                .expect("restore before 8 (no-op)"),
            ReorgOutcome::IdempotentNoop
        ));
        assert_eq!(
            bot.state_arc()
                .read_at(degenbot_substrate::state_lock::LockSite::Core)
                .pool_reserves(pool_id),
            Some((U256::from(1_000), U256::from(2_000), 5)),
            "no-op: still at genesis"
        );
    }

    /// A too-deep reorg (target at/below the journal's
    /// genesis) returns `Err(NoStatePriorToBlock)` — the coordinator propagates
    /// this so the pump can shut down gracefully (NOT panic).
    #[test]
    fn too_deep_reorg_returns_no_state_prior_error() {
        let mut j = ReorgJournal::<V2BlockDelta>::new(8);
        j.push_delta(v2_genesis(5, 1_000, 2_000));
        let err = j.restore_before_block(5).unwrap_err();
        assert!(matches!(
            err,
            ::degenbot_pools::JournalError::NoStatePriorToBlock { block: 5 }
        ));
        let err = j.restore_before_block(3).unwrap_err();
        assert!(matches!(
            err,
            ::degenbot_pools::JournalError::NoStatePriorToBlock { block: 3 }
        ));
    }

    // --- Coordinator end-to-end: decode → restore → record delta. A
    //     registered V2 pool + a real Sync log + a
    //     removed-flag variant. Verifies the per-event restore + the epoch
    //     ledger record.

    /// The V2 `Sync` topic, duplicated here from `degenbot_decoders::v2_sync_decoder`
    /// to keep the test self-contained.
    const V2_SYNC_TOPIC: alloy::primitives::B256 = alloy::primitives::b256!(
        "0x1c411e9a96e071241c2f21f7726b17ae89e3cab4c78be50e062b03a9fffbbad1"
    );

    /// Build a V2 `Sync` log for `pool_address` carrying `(reserve0, reserve1)`,
    /// at `block_number`, with `removed` set as requested.
    fn make_sync_log(
        pool_address: Address,
        reserve0: U256,
        reserve1: U256,
        block_number: u64,
        removed: bool,
    ) -> Log {
        // Test helper: emits a raw V2 `Sync(uint112,uint112)` log as 64
        // bytes of ABI data (two 32-byte left-padded words). The decoder
        // narrows to `U112` on decode — this helper keeps the `U256` ABI
        // word shape so the bytes match on-chain log data.
        let data = {
            let mut data = Vec::with_capacity(64);
            data.extend_from_slice(&reserve0.to_be_bytes::<32>());
            data.extend_from_slice(&reserve1.to_be_bytes::<32>());
            data
        };
        let inner = alloy::primitives::Log::new_unchecked(
            pool_address,
            vec![V2_SYNC_TOPIC],
            Bytes::from(data),
        );
        Log {
            inner,
            block_hash: None,
            block_number: Some(block_number),
            block_timestamp: None,
            transaction_hash: None,
            transaction_index: None,
            log_index: None,
            removed,
        }
    }

    /// Build a `Bot` with a V2 pool registered at `update_block`, returning
    /// `(bot, pool_id)`.
    fn bot_with_v2(pool_addr: Address, update_block: u64) -> (Arc<Bot>, u64) {
        let bot = Arc::new(Bot::new(1));
        let pool_id = bot
            .state_arc()
            .write_at(degenbot_substrate::state_lock::LockSite::Core)
            .register_v2_pool(&RegisterV2PoolParams {
                address: pool_addr,
                token0: Address::from([0xa0u8; 20]),
                token1: Address::from([0xa1u8; 20]),
                reserve0: U112::from(1_000),
                reserve1: U112::from(2_000),
                fee_token0: fee_ratio(997, 1000),
                fee_token1: fee_ratio(997, 1000),
                factory: Address::from([0xf0u8; 20]),
                update_block,
                variant: degenbot_pools::DexVariant::UniswapV2,
                stable_swap: false,
                deployer: Address::ZERO,
                init_hash: alloy::primitives::B256::ZERO,
            })
            .expect("test setup: V2 registration");
        (bot, pool_id)
    }

    /// Coordinator e2e: a `removed: true` V2 Sync log at
    /// block 7 restores the pool's state to the genesis reserves (block 5),
    /// then records the restored pool into the SAME epoch ledger a forward
    /// Sync records into. The per-event path lands at the same state as the
    /// bulk `handle_reorg` would have, but for just the targeted pool.
    #[test]
    fn dispatch_reorg_log_restores_pool_and_records_delta() {
        let pool_addr = Address::from([0x11u8; 20]);
        let (bot, pool_id) = bot_with_v2(pool_addr, 5);

        // Forward Sync at block 7 — misprices the pool (reserves change).
        // This seeds the journal: genesis(5) → transition(7).
        bot.dispatch_log(&make_sync_log(
            pool_addr,
            U256::from(1_500),
            U256::from(2_500),
            7,
            false,
        ));
        assert!(
            bot.active_delta()
                .snapshot_keys()
                .contains(&AffectedKey::new(HopType::V2, pool_id)),
            "forward dispatch recorded the pool into the EpochDelta"
        );
        assert_eq!(
            bot.state_arc()
                .read_at(degenbot_substrate::state_lock::LockSite::Core)
                .pool_reserves(pool_id),
            Some((U256::from(1_500), U256::from(2_500), 7)),
            "forward Sync applied"
        );

        // Reorg: a removed-flag Sync log at block 7 rolls it back to genesis.
        let coordinator = ReorgCoordinator::new(Arc::clone(&bot));
        coordinator
            .dispatch_reorg_log(
                &make_sync_log(
                    pool_addr,
                    U256::from(1_500), // content unused — block + pool identity matter
                    U256::from(2_500),
                    7,
                    true,
                ),
                None,
            )
            .expect("restore before 7 succeeds");
        assert!(
            bot.active_delta()
                .snapshot_keys()
                .contains(&AffectedKey::new(HopType::V2, pool_id)),
            "reorg re-recorded the restored pool into the EpochDelta"
        );
        assert_eq!(
            bot.state_arc()
                .read_at(degenbot_substrate::state_lock::LockSite::Core)
                .pool_reserves(pool_id),
            Some((U256::from(1_000), U256::from(2_000), 5)),
            "reorg rolled back to genesis reserves"
        );
    }

    /// Coordinator e2e: a too-deep reorg — the removed log's
    /// block is at the journal's genesis → `Err(NoStatePriorToBlock)` (the
    /// pump will shut down gracefully on this). Verify the pool's state is
    /// left UNCHANGED (no partial restore).
    #[test]
    fn dispatch_reorg_log_too_deep_returns_err_and_leaves_state_unchanged() {
        let pool_addr = Address::from([0x22u8; 20]);
        let (bot, pool_id) = bot_with_v2(pool_addr, 5);
        // No forward dispatch → journal has only the genesis(5) delta.
        let coordinator = ReorgCoordinator::new(Arc::clone(&bot));

        // Removed log at block 5 (== genesis) → too-deep.
        let err = coordinator
            .dispatch_reorg_log(
                &make_sync_log(pool_addr, U256::from(1_500), U256::from(2_500), 5, true),
                None,
            )
            .unwrap_err();
        match err {
            ReorgError::NoStatePriorToBlock { pool_id: p, block } => {
                assert_eq!(p, pool_id);
                assert_eq!(block, 5);
            }
        }
        // State untouched (the genesis reserves).
        assert_eq!(
            bot.state_arc()
                .read_at(degenbot_substrate::state_lock::LockSite::Core)
                .pool_reserves(pool_id),
            Some((U256::from(1_000), U256::from(2_000), 5)),
            "too-deep reorg left state unchanged"
        );
    }

    // --- The verb's refusal is reported, not swallowed -----------------------

    /// Bot level: a V3 pool that has received no forward event has an EMPTY
    /// journal, so the restore reports the refusal instead of returning
    /// silently (the journal's typed error reaches the caller).
    #[test]
    fn bot_restore_reports_a_refused_v3_restore() {
        let pool_addr = Address::from([0x36u8; 20]);
        let (bot, pool_id) = bot_with_v3(pool_addr, 5);

        let err = bot
            .restore_pool_before_block(pool_id, 7)
            .expect_err("an empty V3 journal holds no state prior to any target");

        assert!(matches!(
            err,
            degenbot_pools::JournalError::NoStatePriorToBlock { block: 7 }
        ));
    }

    /// Bot level: a genesis-anchored V2 journal refuses a target at its genesis
    /// block. This is the too-deep refusal the pump shuts down on, so it must
    /// reach the caller rather than vanish into a silent no-op.
    #[test]
    fn bot_restore_reports_a_refused_v2_restore() {
        let pool_addr = Address::from([0x37u8; 20]);
        let (bot, pool_id) = bot_with_v2(pool_addr, 5);

        let err = bot
            .restore_pool_before_block(pool_id, 5)
            .expect_err("no state lands before the genesis delta");

        assert!(matches!(
            err,
            degenbot_pools::JournalError::NoStatePriorToBlock { block: 5 }
        ));
    }

    /// An unregistered pool is the documented no-op arm: nothing to refuse and
    /// no journal to roll back.
    #[test]
    fn bot_restore_of_an_unregistered_pool_is_ok() {
        let bot = Arc::new(Bot::new(1));
        assert!(bot.restore_pool_before_block(u64::MAX, 7).is_ok());
    }

    /// The restore-layer refusal — the pre-classification read a journal that
    /// still had deltas, the verb found none (a concurrent discard or a
    /// `max_depth` trim between the two guards). The coordinator takes the same
    /// too-deep path and records no epoch dirt, so such a race can never be
    /// recorded as `restored`.
    #[test]
    fn a_refused_restore_takes_the_too_deep_path_and_records_no_dirt() {
        let pool_addr = Address::from([0x38u8; 20]);
        let (bot, pool_id) = bot_with_v3(pool_addr, 5);
        let coordinator = ReorgCoordinator::new(Arc::clone(&bot));
        let span = tracing::info_span!(
            "degenbot.reorg.restore",
            reorg.block = 7u64,
            reorg.action = tracing::field::Empty,
        );

        let err = coordinator
            .restore_or_too_deep(&span, pool_id, 7)
            .expect_err("an empty V3 journal refuses the restore");

        assert!(matches!(
            err,
            ReorgError::NoStatePriorToBlock { pool_id: refused, block: 7 } if refused == pool_id
        ));
        assert!(
            !bot.active_delta()
                .snapshot_keys()
                .contains(&AffectedKey::new(HopType::V3, pool_id)),
            "a refused restore records no epoch dirt"
        );
    }

    // ── V3 mirror helpers ───────────────────────────────────────────
    //
    // V3/V4 journals have NO genesis anchor (registration pushes no delta),
    // so the "before" values of the FIRST forward event ARE the registration
    // state. A too-deep reorg is therefore ONLY the empty-journal case —
    // `restore_before_block(block)` reports `NoStatePriorToBlock` for an empty
    // journal, and handles single-delta-at-target by popping it and returning
    // registration state. The pre-check must reflect that, not the V2 rule.

    /// Build a `Bot` with a V3 pool registered at `update_block` (no tick data,
    /// `Sparse` coverage). Registration scalars:
    /// `sqrt_price` = 1<<96, liquidity = `1_000_000`, tick = 0.
    fn bot_with_v3(pool_addr: Address, update_block: u64) -> (Arc<Bot>, u64) {
        use degenbot_pools::{PoolTickCoverage, RegisterV3PoolParams};
        let bot = Arc::new(Bot::new(1));
        let pool_id = bot
            .state_arc()
            .write_at(degenbot_substrate::state_lock::LockSite::Core)
            .register_v3_pool(&RegisterV3PoolParams {
                address: pool_addr,
                token0: Address::from([0xa0u8; 20]),
                token1: Address::from([0xa1u8; 20]),
                fee: 3_000,
                tick_spacing: 60,
                factory: Address::from([0xf0u8; 20]),
                sqrt_price_x96: U256::from(1u128) << 96,
                liquidity: 1_000_000,
                tick: 0,
                tick_data: HashMap::new(),
                update_block,
                tick_data_block: None,
                coverage: PoolTickCoverage::Sparse,
                fetcher: None,
                ..Default::default()
            })
            .expect("test setup: V3 registration");
        (bot, pool_id)
    }

    /// Build a V3 `Swap` log. `sender`/`recipient`/`amount0`/`amount1` are
    /// filler — the reorg path only consumes `pool_address` + `block_number`
    /// + the `removed` flag (the journal's stored "before" values are truth).
    fn make_v3_swap_log(
        pool_address: Address,
        sqrt_price_x96: U256,
        liquidity: u128,
        tick: i32,
        block_number: u64,
        removed: bool,
    ) -> Log {
        use degenbot_decoders::v3_swap_decoder::V3_SWAP_TOPIC;
        let sender = Address::from([0xbbu8; 20]);
        let recipient = Address::from([0xccu8; 20]);
        let amount0 = I256::try_from(-1_000_i128).unwrap();
        let amount1 = I256::try_from(4_000_i128).unwrap();
        let mut data = Vec::with_capacity(160);
        data.extend_from_slice(&amount0.to_be_bytes::<32>());
        data.extend_from_slice(&amount1.to_be_bytes::<32>());
        data.extend_from_slice(&sqrt_price_x96.to_be_bytes::<32>());
        let liq_bytes = U128::from(liquidity).to_be_bytes::<16>();
        let mut liq_word = [0u8; 32];
        liq_word[16..32].copy_from_slice(&liq_bytes);
        data.extend_from_slice(&liq_word);
        let tick_i256 = I256::try_from(i128::from(tick)).unwrap();
        data.extend_from_slice(&tick_i256.to_be_bytes::<32>());

        let inner = alloy::primitives::Log::new_unchecked(
            pool_address,
            vec![V3_SWAP_TOPIC, sender.into_word(), recipient.into_word()],
            Bytes::from(data),
        );
        Log {
            inner,
            block_hash: None,
            block_number: Some(block_number),
            block_timestamp: None,
            transaction_hash: None,
            transaction_index: None,
            log_index: None,
            removed,
        }
    }

    /// A V3 pool whose journal holds ONLY the forward swap at the reorg
    /// target block restores to registration state — not fail-stop as
    /// "too-deep". V3 journals carry no genesis anchor: the first delta's
    /// `scalar_priors` ARE the registration scalars, so
    /// `restore_before_block(B)` pops it and returns registration state.
    #[test]
    fn dispatch_reorg_log_v3_single_delta_at_target_restores_to_registration() {
        let pool_addr = Address::from([0x33u8; 20]);
        let (bot, pool_id) = bot_with_v3(pool_addr, 5);

        let reg_sqrt = U256::from(1u128) << 96;

        // Forward V3 Swap at block 7 — moves scalars off registration + seeds
        // the journal with its single delta (block 7, scalar_priors = registration).
        let new_sqrt = U256::from(2u128) << 96;
        bot.dispatch_log(&make_v3_swap_log(
            pool_addr, new_sqrt, 2_000_000, 50, 7, false,
        ));
        assert!(
            bot.active_delta()
                .snapshot_keys()
                .contains(&AffectedKey::new(HopType::V3, pool_id)),
            "forward swap recorded the pool into the EpochDelta"
        );
        {
            let state = bot.state_arc();
            let guard = state.read_at(degenbot_substrate::state_lock::LockSite::Core);
            let s = guard
                .pool_slice::<degenbot_pools::V3PoolState>(pool_id)
                .expect("registered");
            assert_eq!(s.sqrt_price_x96, new_sqrt);
            assert_eq!(s.liquidity, 2_000_000);
            assert_eq!(s.tick, 50);
            assert_eq!(
                s.journal.len(),
                1,
                "V3 registration pushes no genesis — one delta after the swap"
            );
        }

        // Reorg: removed-flag V3 Swap log at block 7 (the only journal delta).
        let coordinator = ReorgCoordinator::new(Arc::clone(&bot));
        coordinator
            .dispatch_reorg_log(
                &make_v3_swap_log(pool_addr, new_sqrt, 2_000_000, 50, 7, true),
                None,
            )
            .expect("single-delta-at-target restores, is NOT too-deep");
        assert!(
            bot.active_delta()
                .snapshot_keys()
                .contains(&AffectedKey::new(HopType::V3, pool_id)),
            "reorg re-recorded the restored pool into the EpochDelta"
        );
        {
            let state = bot.state_arc();
            let guard = state.read_at(degenbot_substrate::state_lock::LockSite::Core);
            let s = guard
                .pool_slice::<degenbot_pools::V3PoolState>(pool_id)
                .expect("registered");
            assert_eq!(
                s.sqrt_price_x96, reg_sqrt,
                "scalars rolled back to registration"
            );
            assert_eq!(s.liquidity, 1_000_000);
            assert_eq!(s.tick, 0);
            assert_eq!(
                s.journal.len(),
                0,
                "the block-7 delta was popped — journal now empty"
            );
            // Two-stamp exact-restore: update_block rewinds to its
            // exact pre-swap value (5 = the registration block the swap's
            // delta recorded as `update_block_before`), NOT the popped delta's
            // block (7). The scalars are the registration state.
            assert_eq!(s.update_block, 5);
            assert_eq!(s.tick_data_block, 5);
        }
    }

    /// The flip side of the single-delta-at-target regression: a V3 pool that
    /// has received NO forward event has an EMPTY journal. `has_state_prior_to`
    /// MUST return `false` here (→ `Err(NoStatePriorToBlock)` → graceful
    /// shutdown) even after the V3/V4 predicate relaxation. This pins that the
    /// relaxed predicate didn't drop the empty-journal case — only an empty
    /// V3/V4 journal is too-deep.
    #[test]
    fn dispatch_reorg_log_v3_empty_journal_is_too_deep() {
        let pool_addr = Address::from([0x34u8; 20]);
        let (bot, pool_id) = bot_with_v3(pool_addr, 5);
        // No forward dispatch → V3 journal is empty (registration pushes no
        // genesis delta, unlike V2).
        assert!(bot
            .state_arc()
            .read_at(degenbot_substrate::state_lock::LockSite::Core)
            .pool_slice::<degenbot_pools::V3PoolState>(pool_id)
            .unwrap()
            .journal
            .is_empty());

        let coordinator = ReorgCoordinator::new(Arc::clone(&bot));
        let err = coordinator
            .dispatch_reorg_log(
                &make_v3_swap_log(pool_addr, U256::from(2u128) << 96, 2_000_000, 50, 5, true),
                None,
            )
            .unwrap_err();
        match err {
            ReorgError::NoStatePriorToBlock { pool_id: p, block } => {
                assert_eq!(p, pool_id);
                assert_eq!(block, 5);
            }
        }
        // State untouched — the registration scalars survive.
        let state = bot.state_arc();
        let guard = state.read_at(degenbot_substrate::state_lock::LockSite::Core);
        let s = guard
            .pool_slice::<degenbot_pools::V3PoolState>(pool_id)
            .expect("registered");
        assert_eq!(s.sqrt_price_x96, U256::from(1u128) << 96);
        assert_eq!(s.liquidity, 1_000_000);
        assert_eq!(s.tick, 0);
        assert!(s.journal.is_empty(), "empty journal left untouched");
    }

    // ── V4 mirror ────────────────────────────────────────────────────
    //
    // V4 uses the same `V3BlockDelta` journal shape as V3 (no genesis anchor),
    // so a V4 pool alongside a V3 pool needs the same single-delta-at-target
    // restore and the same empty-journal guard.

    /// Build a `Bot` with a V4 pool registered under `pool_manager` + `pool_id`
    /// at `update_block` (no tick data, `Sparse` coverage). Registration
    /// scalars: `sqrt_price` = 1<<96, liq = `1_000_000`, tick = 0.
    fn bot_with_v4(
        pool_manager: Address,
        pool_id: degenbot_decoders::v4_swap_decoder::V4PoolId,
        update_block: u64,
    ) -> (Arc<Bot>, u64) {
        use degenbot_pools::PoolTickCoverage;
        use degenbot_pools::{RegisterV4PoolParams, V4PoolKey};
        let bot = Arc::new(Bot::new(1));
        let pool_id = bot
            .state_arc()
            .write_at(degenbot_substrate::state_lock::LockSite::Core)
            .register_v4_pool(&RegisterV4PoolParams {
                pool_manager,
                pool_id,
                pool_key: V4PoolKey {
                    currency0: Address::from([0xa0u8; 20]),
                    currency1: Address::from([0xa1u8; 20]),
                    fee: 3_000,
                    tick_spacing: 60,
                    hooks: Address::from([0xf0u8; 20]),
                },
                state_view: Address::ZERO,
                protocol_fee: 0,
                sqrt_price_x96: U256::from(1u128) << 96,
                liquidity: 1_000_000,
                tick: 0,
                tick_data: HashMap::new(),
                update_block,
                tick_data_block: None,
                coverage: PoolTickCoverage::Sparse,
                fetcher: None,
                known_bitmap_words: Vec::new(),
            })
            .expect("V4 pool registers");
        (bot, pool_id)
    }

    /// Build a V4 `Swap` log emitted by `pool_manager`. `sender`/`amount0`/
    /// `amount1`/`fee` are filler — the reorg path consumes only
    /// `pool_manager` (the log emitter) + `pool_id` (topic[1]) + `block_number`
    /// + the `removed` flag.
    fn make_v4_swap_log(
        pool_manager: Address,
        pool_id: degenbot_decoders::v4_swap_decoder::V4PoolId,
        sqrt_price_x96: U256,
        liquidity: u128,
        tick: i32,
        block_number: u64,
        removed: bool,
    ) -> Log {
        use alloy::primitives::B256;
        use degenbot_decoders::v4_swap_decoder::V4_SWAP_TOPIC;
        let sender = Address::from([0xbbu8; 20]);
        let amount0 = I256::try_from(-1_000_i128).unwrap();
        let amount1 = I256::try_from(4_000_i128).unwrap();
        let fee: u32 = 3_000;
        let mut data = Vec::with_capacity(192);
        data.extend_from_slice(&amount0.to_be_bytes::<32>());
        data.extend_from_slice(&amount1.to_be_bytes::<32>());
        data.extend_from_slice(&sqrt_price_x96.to_be_bytes::<32>());
        let liq_bytes = U128::from(liquidity).to_be_bytes::<16>();
        let mut liq_word = [0u8; 32];
        liq_word[16..32].copy_from_slice(&liq_bytes);
        data.extend_from_slice(&liq_word);
        let tick_i256 = I256::try_from(i128::from(tick)).unwrap();
        data.extend_from_slice(&tick_i256.to_be_bytes::<32>());
        let mut fee_word = [0u8; 32];
        fee_word[28..32].copy_from_slice(&fee.to_be_bytes());
        data.extend_from_slice(&fee_word);

        let inner = alloy::primitives::Log::new_unchecked(
            pool_manager,
            vec![V4_SWAP_TOPIC, B256::from(pool_id), sender.into_word()],
            Bytes::from(data),
        );
        Log {
            inner,
            block_hash: None,
            block_number: Some(block_number),
            block_timestamp: None,
            transaction_hash: None,
            transaction_index: None,
            log_index: None,
            removed,
        }
    }

    /// V4 mirror of `dispatch_reorg_log_v3_single_delta_at_target_restores_to_registration`:
    /// a V4 pool whose only journal delta is the forward swap at the reorg
    /// target block restores to registration state. Confirms the
    /// `has_state_prior_to` split covers V4 (same `V3BlockDelta` journal shape,
    /// no genesis anchor).
    #[test]
    fn dispatch_reorg_log_v4_single_delta_at_target_restores_to_registration() {
        let pool_manager = Address::from([0x44u8; 20]);
        let pool_id_bytes: degenbot_decoders::v4_swap_decoder::V4PoolId = [0xeeu8; 32];
        let (bot, pool_id) = bot_with_v4(pool_manager, pool_id_bytes, 5);

        let reg_sqrt = U256::from(1u128) << 96;
        let new_sqrt = U256::from(2u128) << 96;

        // Forward V4 Swap at block 7.
        bot.dispatch_log(&make_v4_swap_log(
            pool_manager,
            pool_id_bytes,
            new_sqrt,
            2_000_000,
            50,
            7,
            false,
        ));
        assert!(
            bot.active_delta()
                .snapshot_keys()
                .contains(&AffectedKey::new(HopType::V4, pool_id)),
            "forward swap recorded the pool into the EpochDelta"
        );
        {
            let state = bot.state_arc();
            let guard = state.read_at(degenbot_substrate::state_lock::LockSite::Core);
            let s = guard
                .pool_slice::<degenbot_pools::V4PoolState>(pool_id)
                .expect("registered");
            assert_eq!(s.sqrt_price_x96, new_sqrt);
            assert_eq!(s.journal.len(), 1, "V4 registration pushes no genesis");
        }

        // Reorg: removed-flag V4 Swap at block 7 (the only journal delta).
        let coordinator = ReorgCoordinator::new(Arc::clone(&bot));
        coordinator
            .dispatch_reorg_log(
                &make_v4_swap_log(
                    pool_manager,
                    pool_id_bytes,
                    new_sqrt,
                    2_000_000,
                    50,
                    7,
                    true,
                ),
                None,
            )
            .expect("V4 single-delta-at-target restores, is NOT too-deep");
        assert!(
            bot.active_delta()
                .snapshot_keys()
                .contains(&AffectedKey::new(HopType::V4, pool_id)),
            "reorg re-recorded the restored pool into the EpochDelta"
        );
        {
            let state = bot.state_arc();
            let guard = state.read_at(degenbot_substrate::state_lock::LockSite::Core);
            let s = guard
                .pool_slice::<degenbot_pools::V4PoolState>(pool_id)
                .expect("registered");
            assert_eq!(
                s.sqrt_price_x96, reg_sqrt,
                "V4 scalars rolled back to registration"
            );
            assert_eq!(s.liquidity, 1_000_000);
            assert_eq!(s.tick, 0);
            assert_eq!(s.journal.len(), 0);
        }
    }

    /// V4 mirror of the empty-journal guard: a V4 pool with no forward event
    /// has an empty journal → too-deep (the restore reports
    /// `NoStatePriorToBlock`).
    #[test]
    fn dispatch_reorg_log_v4_empty_journal_is_too_deep() {
        let pool_manager = Address::from([0x44u8; 20]);
        let pool_id_bytes: degenbot_decoders::v4_swap_decoder::V4PoolId = [0xefu8; 32];
        let (bot, pool_id) = bot_with_v4(pool_manager, pool_id_bytes, 5);
        assert!(bot
            .state_arc()
            .read_at(degenbot_substrate::state_lock::LockSite::Core)
            .pool_slice::<degenbot_pools::V4PoolState>(pool_id)
            .unwrap()
            .journal
            .is_empty());

        let coordinator = ReorgCoordinator::new(Arc::clone(&bot));
        let err = coordinator
            .dispatch_reorg_log(
                &make_v4_swap_log(
                    pool_manager,
                    pool_id_bytes,
                    U256::from(2u128) << 96,
                    2_000_000,
                    50,
                    7,
                    true,
                ),
                None,
            )
            .unwrap_err();
        match err {
            ReorgError::NoStatePriorToBlock { pool_id: p, block } => {
                assert_eq!(p, pool_id);
                assert_eq!(block, 7);
            }
        }
        let state = bot.state_arc();
        let guard = state.read_at(degenbot_substrate::state_lock::LockSite::Core);
        let s = guard
            .pool_slice::<degenbot_pools::V4PoolState>(pool_id)
            .expect("registered");
        assert_eq!(s.sqrt_price_x96, U256::from(1u128) << 96);
        assert!(s.journal.is_empty());
    }
}
