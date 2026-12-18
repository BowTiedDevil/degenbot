//! The unified reorg-journal dispatch over every registered family (ADR-016).
//!
//! One trait-dispatching method per journal op over every `PoolEntry` variant,
//! through `PoolEntry::as_reorg_state(_mut)`. The per-family state structs own
//! the journal mechanics; this module owns the dispatch, so a caller never
//! names a family to roll back. `restore` returns the journal's own typed error
//! rather than a per-family restore-result type, which keeps those types inside
//! the impls that produce them.

use super::{BotState, JournalError, PoolEntry, ReorgPoolState};

/// A pool whose bulk reorg restore was refused.
#[derive(Debug)]
pub struct RestoreAllError {
    /// The pool whose restore refused.
    pub pool_id: u64,
    /// The journal's refusal.
    pub error: JournalError,
}

impl std::fmt::Display for RestoreAllError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "restore refused for pool {}: {:?}",
            self.pool_id, self.error
        )
    }
}

impl std::error::Error for RestoreAllError {}

impl BotState {
    /// Restore **every** registered pool's state to just before `target`.
    ///
    /// Bulk restore helper. The engine's reorg path is per-event
    /// `ReorgCoordinator::dispatch_reorg_log` (per-pool `restore_before_block`),
    /// not this bulk call: this helper survives as a `BotState` API (used by
    /// tests + available for ad-hoc bulk rollback), not on the hot path.
    ///
    /// Pools with no journal delta at/after `target` are left as-is (idempotent
    /// a reorg touches only a subset of pools). Returns the count of pools
    /// that were rolled back, or the first refused restore with its pool id.
    ///
    /// # Errors
    /// [`RestoreAllError`] when a pool that needs rollback refuses
    /// (`NoStatePriorToBlock`): a refused restore is never counted as a
    /// successful no-op.
    pub fn restore_all_pools_before_block(
        &mut self,
        target: u64,
    ) -> Result<usize, RestoreAllError> {
        let pool_ids: Vec<u64> = self.pools.keys().collect();
        let mut restored = 0usize;
        for pool_id in pool_ids {
            // Peek the per-pool newest delta block without a mutable borrow
            // (ADR-016). Only pools with a delta at/after the reorg target
            // need rollback; untouched pools keep their current state
            // (idempotent restore), and an empty journal reports `None`.
            let needs_restore = self
                .pools
                .get(pool_id)
                .and_then(PoolEntry::as_reorg_state)
                .and_then(ReorgPoolState::newest_block)
                .is_some_and(|b| b >= target);
            if !needs_restore {
                continue;
            }

            // Dispatch through the unified trait path; a genuine refusal is
            // returned with the pool id instead of collapsing into "did not
            // restore".
            let Some(result) = self.restore_pool_before_block(pool_id, target) else {
                continue;
            };
            match result {
                Ok(()) => restored += 1,
                Err(error) => return Err(RestoreAllError { pool_id, error }),
            }
        }
        Ok(restored)
    }

    /// Restore `pool_id`'s state to the landed-at state strictly before
    /// `block`, dispatching through `ReorgPoolState::restore_before_block`.
    /// Returns `None` if the pool is not registered.
    ///
    /// A caller needing the restored values (the `PyO3` wrapper, which marshals
    /// a tuple to Python) reads the struct's current fields after restore —
    /// the post-restore fields ARE the landed-at (before) values the
    /// per-family return types previously carried.
    ///
    /// # Errors
    ///
    /// `NoStatePriorToBlock` if the pool's journal holds no state prior to
    /// the target. Every family reports that one error, but which targets land
    /// in it is family-dependent: a genesis-anchored journal (V2, Curve,
    /// Balancer, Aerodrome) refuses a target at or before its earliest
    /// surviving delta, while an anchorless V3/V4 journal refuses only an EMPTY
    /// one (a first delta at the target restores to registration state).
    pub fn restore_pool_before_block(
        &mut self,
        pool_id: u64,
        block: u64,
    ) -> Option<Result<(), JournalError>> {
        Some(
            self.pools
                .get_mut(pool_id)?
                .as_reorg_state_mut()?
                .restore_before_block(block),
        )
    }

    /// Discard reorg journal deltas earlier than `block`, dispatching through
    /// `ReorgPoolState::discard_before_block`. Returns `None` if the pool is
    /// not registered. Does NOT mutate the live state fields (only trims old
    /// history).
    ///
    /// # Errors
    ///
    /// `NoStateAtOrAfterBlock` if the target is past the newest delta.
    pub fn discard_pool_before_block(
        &mut self,
        pool_id: u64,
        block: u64,
    ) -> Option<Result<(), JournalError>> {
        Some(
            self.pools
                .get_mut(pool_id)?
                .as_reorg_state_mut()?
                .discard_before_block(block),
        )
    }

    /// Number of deltas in the reorg journal, dispatching through
    /// `ReorgPoolState::journal_len`. Returns `None` if the pool is not
    /// registered.
    #[must_use]
    pub fn pool_journal_len(&self, pool_id: u64) -> Option<usize> {
        Some(self.pools.get(pool_id)?.as_reorg_state()?.journal_len())
    }

    /// Peek the newest reorg-journal delta block for `pool_id` without
    /// mutating anything. `None` when unregistered or the journal is empty.
    /// Used by `ReorgCoordinator` to label idempotent no-op restores
    /// (newest delta strictly below the reorg target) in its
    /// `degenbot.reorg.restore` spans.
    #[must_use]
    pub fn newest_journal_block(&self, pool_id: u64) -> Option<u64> {
        self.pools
            .get(pool_id)
            .and_then(PoolEntry::as_reorg_state)
            .and_then(ReorgPoolState::newest_block)
    }

    /// Does `pool_id`'s journal have state at or before `block`?
    /// `false` → a too-deep reorg; `ReorgCoordinator` returns
    /// `Err(NoStatePriorToBlock)` and the pump shuts down gracefully.
    ///
    /// The predicate is **family-dependent** because the journals differ in
    /// whether they carry a genesis anchor:
    ///
    /// - **V2** carries a genesis delta (pushed at registration, `before ==
    ///   after`). There is genuinely no state *prior to* the genesis block, so
    ///   a target at or before the earliest (genesis) delta is too-deep:
    ///   `earliest < block`.
    /// - **V3/V4** push **no** genesis delta at registration. The "before"
    ///   values of the first forward event ARE the registration state, so
    ///   `restore_before_block(B)` handles a single delta at `B` (and any
    ///   target below the earliest delta) by popping down to registration
    ///   state. The only too-deep case is an empty journal → `!is_empty()`.
    ///
    /// A pool whose newest delta is below `block` (idempotent no-op restore)
    /// returns `true` under both predicates.
    #[must_use]
    pub fn has_state_prior_to(&self, pool_id: u64, block: u64) -> bool {
        let Some(entry) = self.pools.get(pool_id) else {
            // Pool not registered → no journal → the reorg can't restore it.
            // Treat as "has state" (no-op) so the caller proceeds to the normal
            // pool-not-found no-op path rather than a fail-stop.
            return true;
        };
        let journals = entry.as_reorg_state();
        journals.is_none_or(|journal| journal.has_state_prior_to(block))
    }
}

#[cfg(test)]
#[expect(clippy::expect_used)]
mod tests {
    use alloy::primitives::{aliases::U112, Address, B256};
    use degenbot_core::fee::fee_ratio;

    use super::*;
    use crate::RegisterV2PoolParams;

    #[test]
    fn restore_all_propagates_a_refused_restore_instead_of_counting_zero() {
        let mut core = BotState::new();
        let address = Address::from([0x77u8; 20]);
        let pool_id = core
            .register_v2_pool(&RegisterV2PoolParams {
                address,
                token0: Address::from([0x01u8; 20]),
                token1: Address::from([0x02u8; 20]),
                reserve0: U112::from(1_000u64),
                reserve1: U112::from(2_000u64),
                fee_token0: fee_ratio(997, 1_000),
                fee_token1: fee_ratio(997, 1_000),
                factory: Address::ZERO,
                deployer: Address::ZERO,
                init_hash: B256::ZERO,
                update_block: 10,
                variant: degenbot_uniswap::dex_identity::DexVariant::UniswapV2,
                stable_swap: false,
            })
            .expect("V2 registration");
        let err = core
            .restore_all_pools_before_block(10)
            .expect_err("genesis-anchored restore at genesis must refuse");
        assert_eq!(err.pool_id, pool_id);
        assert_eq!(err.error, JournalError::NoStatePriorToBlock { block: 10 });
    }
}
