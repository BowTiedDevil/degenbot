//! Fee-on-transfer (FoT) token suspicion — attribution leaf.
//!
//! A fee-on-transfer token deducts a fee from the sender's balance *during
//! transfer*, so the pool's `swap()` receives less than the executor sent.
//! Three distinct failure signatures, one per Uniswap family:
//!
//! | Family | Where it reverts | `classify_revert` label | Reverting frame |
//! |--------|------------------|------------------------|-----------------|
//! | V3     | `swap()` IIA check `balance_before + amount_owed <= balance_after` | `IIA` (selector `0x49494100`) | root `execute()` reverts — `captured_swaps` EMPTY |
//! | V4     | `settle()` delta accounting comes up short | `CurrencyNotSettled` (selector `0x5212cba1`) | root `execute()` reverts — `captured_swaps` EMPTY |
//! | V2     | **often does NOT revert** — K-invariant over final balances may still hold with the fee-included balance; the captured `Swap` output differs from `hop_outputs[i]` | (none — the existing `is_solver_calc_failure` mismatch path) | non-reverting — `captured_swaps` POPULATED |
//!
//! This prototype leaf answers the spike's first question: can a `SimFailure`
//! plus the path's `HopInfo` list attribute the failure to a SPECIFIC token
//! (the failing hop's input token, selected by `zfo` direction — `token0` if
//! `zfo`, else `token1`)? The attribution is a pure lookup off the hop list,
//! no engine accessor required — the dispatch path already builds
//! `path_info_by_id: HashMap<u64, PathInfo>` in `dispatch/feedback.rs`'s
//! `record_fot_suspicions`.
//!
//! # Classification source
//!
//! The `reverting_frame.label` is produced by
//! `degenbot_decoders::revert::classify_revert`, which (via
//! `lookup::split('(').next()`) returns the bare base name: `"IIA"` /
//! `"CurrencyNotSettled"`. The membership check is therefore a direct `==`
//! rather than a prefix/contains test. The spike confirms no other labels
//! (e.g. `PoolNotInitialized`, `PriceLimitOutOfBounds`) co-occur with FoT-class
//! failures on mainnet before this leaf is promoted to production.
//!
//! # Non-goal — below-threshold / no-profit results
//!
//! Gas-unprofitable results (EVM `execute()` succeeded, every hop's swap
//! committed, just unprofitable after gas) are actionable valid transactions
//! — out of scope for FoT attribution. Only genuine execution-level failures
//! feed this classifier: `reverting_frame`-bearing failures (V3/V4 IIA /
//! CurrencyNotSettled) + captured-swap-mismatch failures (the V2 non-reverting
//! case). The dispatch feedback iterates the batch's failure rows only.

use std::collections::{HashMap, HashSet};

use alloy::primitives::{Address, U256};
use degenbot_execution::HopInfo;

use crate::pool_divergence::{hop_pool_key, is_solver_calc_failure, PoolDivergenceKey};
use crate::simulator::{RevertingFrame, SimFailure};

/// The set of `reverting_frame.label` values that indicate a fee-on-transfer
/// token consumed the input mid-swap. Sourced from
/// `degenbot_decoders::revert::classify_revert` (the bare base names after
/// `lookup`'s `.split('(').next()` normalization).
///
/// # Mainnet-validated (live experiment)
///
/// - `UniswapV2: K` — the V2 pool's own K-invariant revert (Error(string)
///   message). Fires when the FoT fee shorted the input, making `x*y < k`
///   on the pool's final balances. This is the ACTUAL V2 FoT signal
///   (confirmed with RFI on mainnet — 20 failures across 2 distinct pools,
///   0 successes). The V2 pool reverts BEFORE the executor's IIA assertion
///   fires, so the label is the POOL's, not the executor's.
/// - `IIA` — the `cmd_executor`'s own IIA assertion (selector `0x49494100`).
///   Fires for a V3-pooled FoT token (the V3 `swap()` IIA check). Inferred
///   from the selector table but NOT mainnet-validated (no V3 FoT pool was
///   exercised in the spike — all test tokens were V2-paired).
/// - `CurrencyNotSettled` — the V4 PoolManager's delta-accounting assertion
///   (`0x5212cba1`). Fires for a V4-pooled FoT token. Also inferred, NOT
///   mainnet-validated.
///
/// # Noise floor (NOT zero for `UniswapV2: K`)
///
/// `UniswapV2: K` is a COMMON revert — it fires for stale state +
/// thin-margin races + FoT. A single `UniswapV2: K` revert does NOT imply
/// FoT. The disambiguation is the `FeeOnTransferRegistry`'s confirmation
/// threshold: ≥ K distinct reverting POOLS for the same token, with 0
/// successes for any path involving that token (a permanent token property,
/// not a single stale pool). The registry tracks the reverting pool address
/// alongside the token to distinguish token-level persistence (FoT) from
/// pool-level persistence (stale state).
const FOT_REVERT_LABELS: &[&str] = &["IIA", "CurrencyNotSettled", "UniswapV2: K"];

/// Attribute a `SimFailure` to the input token of the failing hop AND the
/// failing pool's chain-identity key, if the failure's
/// `reverting_frame.label` is a FoT signature (`IIA` for V3,
/// `CurrencyNotSettled` for V4, `UniswapV2: K` for V2 — confirmed by a
/// mainnet experiment with RFI). Returns `None` for
/// non-FoT-classifiable failures, missing `reverting_frame`, or when the
/// reverting pool cannot be matched to a hop in `hops` (or its V4 `poolId`
/// hex is malformed).
///
/// Returns `(token, pool_key)` so the [`FeeOnTransferRegistry`] can track the
/// DISTINCT failing pool identities per token — the disambiguation between
/// FoT (fails across ≥ K distinct pools, 0 successes) and stale-state (fails
/// at 1 pool only, token succeeds elsewhere). The pool identity is the hop's
/// [`PoolDivergenceKey`] via [`hop_pool_key`], NOT the reverting frame's raw
/// `target`: every V4 pool shares one PoolManager
/// address, so keying on `frame.target` collapsed every V4 pool to a single
/// `failing_pools` entry and the K=2 threshold could never fire (a V4 FoT
/// token was structurally un-confirmable). Keying by hop mirrors
/// [`diverging_pool_keys`](crate::diverging_pool_keys): V2/V3 by pool address
/// (identical to `frame.target`), V4 by the `poolId` bytes32 from
/// `V4HopInfo.pool_id_hex`.
///
/// `hops` is the path's `HopInfo` list (the dispatch path's
/// `path_info_by_id[pid].hops`). The failing hop is the one the frame
/// identifies (see [`hop_for_frame`]): a V2/V3 pool by its address, a V4 pool by
/// the `(PoolManager, poolId)` pair the failing frame's `PoolManager.swap`
/// calldata names — so two V4 hops through one shared `PoolManager` stay
/// distinguishable. The input token is selected by the hop's `zfo` direction:
/// `token0_address` (V2/V3) / `currency0_address` (V4) when `zfo == true`, else
/// `token1` / `currency1`.
///
/// A multi-V4-hop path whose frame carries no usable pool identity (the revert
/// came from another `PoolManager` entry point, or a hop's `pool_id_hex` is
/// malformed) returns `None`: the manager alone cannot say which pool failed, and
/// attributing the first hop would record a suspicion against a pool that did not
/// fail.
#[must_use]
pub fn fot_suspected_token_from_reverting_frame(
    failure: &SimFailure,
    hops: &[HopInfo],
) -> Option<(Address, PoolDivergenceKey)> {
    let frame = failure.reverting_frame.as_ref()?;
    if !FOT_REVERT_LABELS.contains(&frame.label.as_str()) {
        return None;
    }
    // The failing pool's identity is the hop's POOL KEY (`hop_pool_key`) —
    // not `frame.target` (the shared PoolManager for V4) — so a V4 token's
    // distinct failing pools are distinct `poolId`s and the K=2 threshold can
    // actually fire. A malformed V4 `pool_id_hex` → `hop_pool_key` → `None` →
    // skip (never flag a pool we can't identify — same as divergence).
    let hop = hop_for_frame(hops, frame)?;
    hop_pool_key(hop).map(|pool_key| (hop_input_token(hop), pool_key))
}

/// The V2 non-reverting FoT case — the swap committed, K-invariant held (no
/// revert), but the captured swap output is SHORTER than the solver's
/// `hop_outputs[i]` because the fee ate some of the input. Reuses the existing
/// `is_solver_calc_failure` mismatch path + attributes via the mismatching
/// hop's input token + POOL KEY. Returns `None` when the failure is not
/// `SolverCalc`-class or the mismatching hop isn't found.
///
/// **DEAD CODE for the FoT case** (spike finding F4): V2 FoT
/// tokens revert at the root frame (the pool's own `UniswapV2: K` revert)
/// BEFORE any `Swap` event fires, so `captured_swaps` is always empty for
/// V2 FoT failures. This arm is kept for a potential non-reverting
/// forced-mismatch scenario but is structurally unreachable for the FoT
/// case; the `PoolDivergence` feature owns the captured-swap-mismatch path.
/// Mirrors `diverging_pool_keys` — zips captured_swaps ↔ hop_outputs ↔ hops
/// (the triple-length guard), returns the input token + POOL KEY of the
/// first mismatch. The pool key is the hop's [`PoolDivergenceKey`] (via
/// [`hop_pool_key`]), NOT `swap.emitter` — the shared PoolManager for V4, so
/// keying on the emitter would re-create the V4-collapse gap here
/// too.
#[must_use]
pub fn fot_suspected_token_from_swap_mismatch(
    failure: &SimFailure,
    hops: &[HopInfo],
) -> Option<(Address, PoolDivergenceKey)> {
    if !is_solver_calc_failure(failure) {
        return None;
    }
    let Some(hop_outputs) = failure.hop_outputs.as_deref() else {
        return None;
    };
    if failure.captured_swaps.len() != hop_outputs.len() || hop_outputs.len() != hops.len() {
        return None;
    }
    failure
        .captured_swaps
        .iter()
        .zip(hop_outputs.iter())
        .zip(hops.iter())
        .find_map(|((swap, expected), hop)| {
            // The family-aware output side, the same reading
            // `diverging_pool_keys` takes.
            if swap.output_amount() == Some(U256::from(*expected)) {
                None
            } else {
                // Use the hop's POOL KEY (not `swap.emitter`) so the failing-
                // pool identity is the V4 `poolId`, consistent with the
                // reverting-frame path; a malformed V4 `pool_id_hex` → None →
                // skip.
                hop_pool_key(hop).map(|pool_key| (hop_input_token(hop), pool_key))
            }
        })
}

/// Convenience wrapper — the V3/V4 reverting case OR the V2 swap-mismatch
/// case, whichever fires first (the V2 case requires `captured_swaps`
/// populated, which the V3/V4 root-frame revert empty-captures, so the two
/// are mutually exclusive in practice). Returns `(token, pool_key)` so the
/// [`FeeOnTransferRegistry`] can track distinct failing pools (V2/V3 by
/// address, V4 by `poolId` — see [`fot_suspected_token_from_reverting_frame`]).
#[must_use]
pub fn fot_suspected_token(
    failure: &SimFailure,
    hops: &[HopInfo],
) -> Option<(Address, PoolDivergenceKey)> {
    fot_suspected_token_from_reverting_frame(failure, hops)
        .or_else(|| fot_suspected_token_from_swap_mismatch(failure, hops))
}

/// The input token for a hop, selected by its `zfo` direction (`token0` if
/// `zfo`, else `token1`). Returns `Some` for every hop variant — kept
/// separate from the target-matching lookup so a future "V2 only"
/// attribution can reuse it.
#[must_use]
pub fn hop_input_token(hop: &HopInfo) -> Address {
    match hop {
        HopInfo::V2(v2) => {
            if v2.zfo {
                v2.token0_address
            } else {
                v2.token1_address
            }
        }
        HopInfo::V3(v3) => {
            if v3.zfo {
                v3.token0_address
            } else {
                v3.token1_address
            }
        }
        HopInfo::V4(v4) => {
            if v4.zfo {
                v4.currency0_address
            } else {
                v4.currency1_address
            }
        }
    }
}

/// The output token for a hop — the OTHER side of the `token0`/`token1`
/// pair selected by `zfo` (the mirror of [`hop_input_token`]: `token1` if
/// `zfo`, else `token0`). Used by the dispatch FoT-success recording so a
/// committed swap clears EVERY token on the path, not only the hop
/// inputs — a token at any position that transferred without shorting a leg
/// demonstrably is not a fee-on-transfer token.
#[must_use]
pub fn hop_output_token(hop: &HopInfo) -> Address {
    match hop {
        HopInfo::V2(v2) => {
            if v2.zfo {
                v2.token1_address
            } else {
                v2.token0_address
            }
        }
        HopInfo::V3(v3) => {
            if v3.zfo {
                v3.token1_address
            } else {
                v3.token0_address
            }
        }
        HopInfo::V4(v4) => {
            if v4.zfo {
                v4.currency1_address
            } else {
                v4.currency0_address
            }
        }
    }
}

/// The hop a reverting frame identifies.
///
/// V2/V3 pools are named by the frame's `target` — their own contract address,
/// exact by construction, and unchanged.
///
/// A V4 pool is NOT named by an address: every V4 pool lives inside one shared
/// `PoolManager`, so `target` names the manager. The exact identity is the
/// frame's decoded [`RevertingFrame::pool_id`] (the `keccak256(PoolKey)` of the
/// failing `PoolManager.swap` calldata), which must match the hop's own
/// `poolId` under that same manager.
///
/// Without a decoded pool identity — the revert came from `settle`/`take`/another
/// `PoolManager` entry point, or the calldata was not a canonical `swap` — only
/// an UNAMBIGUOUS V4 hop through that manager can be attributed. Several V4 hops
/// through one manager with no identity is ambiguous: this returns `None` rather
/// than the first hop, because the first hop's pool would be a guess and the
/// registry's distinct-pool threshold is built on exact identities.
///
/// Returns `None` when no hop matches — the reverting pool isn't on this path (a
/// dispatch bookkeeping bug, or the frame's target was an inner callback
/// contract).
fn hop_for_frame<'a>(hops: &'a [HopInfo], frame: &RevertingFrame) -> Option<&'a HopInfo> {
    // An identity naming a V4 pool cannot be a V2/V3 pool's address: the frame's
    // calldata was a `PoolManager.swap`, which no V2/V3 pool answers.
    if let Some(pool_id) = frame.pool_id {
        let identity = PoolDivergenceKey::V4(pool_id);
        return hops.iter().find(|hop| {
            matches!(hop, HopInfo::V4(v4) if v4.pool_manager_address == frame.target)
                && hop_pool_key(hop) == Some(identity)
        });
    }

    if let Some(hop) = hops.iter().find(|hop| match hop {
        HopInfo::V2(v2) => v2.pool_address == frame.target,
        HopInfo::V3(v3) => v3.pool_address == frame.target,
        HopInfo::V4(_) => false,
    }) {
        return Some(hop);
    }

    // The manager fallback: unambiguous only when one V4 hop routes through it.
    let mut manager_hops = hops
        .iter()
        .filter(|hop| matches!(hop, HopInfo::V4(v4) if v4.pool_manager_address == frame.target));
    let hop = manager_hops.next()?;
    if manager_hops.next().is_some() {
        return None;
    }
    Some(hop)
}

// ─────────────────────────────────────────────────────────────────────────
// FeeOnTransferRegistry — the Rust-core storage object
// ─────────────────────────────────────────────────────────────────────────

/// The decay window (in blocks) after which a token with no fresh
/// suspicions clears (mirrors `POOL_DIVERGENCE_DECAY_BLOCKS`). A token
/// flagged FoT stays flagged for `FOT_DECAY_BLOCKS` of clean history before
/// paths route through it again.
pub const FOT_DECAY_BLOCKS: u64 = 100;

/// The distinct-pool confirmation threshold — the minimum number of DISTINCT
/// reverting pool addresses for the same token (across distinct paths,
/// within [`FOT_DECAY_BLOCKS`] blocks) before the token is flagged FoT.
///
/// # Spike calibration
///
/// The noise floor on `UniswapV2: K` is NOT zero — CRV (a non-FoT whitelisted
/// token) also reverted persistently with the same label, but at 1 pool only
/// (stale state). RFI (real FoT) failed at 2 distinct pools with 0 successes.
/// K=2 distinct pools + 0 successes is the disambiguation.
pub const FOT_SUSPICION_THRESHOLD_POOLS: usize = 2;

/// The per-token record tracked by [`FeeOnTransferRegistry`]. Carries the
/// distinct failing pool identities + whether any path involving the token
/// has ever succeeded (within the decay window) + the last-flagged block.
///
/// The disambiguation between FoT and stale-state:
/// - FoT token: `failing_pools.len() >= K` AND `has_any_success == false`
///   (a permanent token property — fails regardless of which pool).
/// - Stale-state pool: `failing_pools.len() < K` (fails at 1 pool only; the
///   token succeeds through other pools).
#[derive(Debug, Clone, Default)]
pub struct FotTokenRecord {
    /// The distinct failing pool identities that reverted involving this
    /// token as the input — keyed by [`PoolDivergenceKey`] (V2/V3 pool
    /// address, V4 `poolId` bytes32) so a V4 token's distinct failing pools
    /// are distinct `poolId`s, NOT one shared PoolManager address — without
    /// that keying the V4 K=2 threshold could never fire.
    pub failing_pools: HashSet<PoolDivergenceKey>,
    /// Sticky within the decay window — once `true`, `is_fot` returns
    /// `false` until the record decays.
    pub has_any_success: bool,
    /// The last block a suspicion was recorded (for the decay window).
    pub last_flagged_block: u64,
}

/// Fee-on-transfer token registry — a Rust-core memo keyed on token
/// `Address`, tracking the distinct reverting pool addresses per token +
/// whether any path involving the token has ever succeeded. The dispatch
/// leaf skips paths whose any hop's input token `is_fot`; the feedback loop
/// records suspicions (failing paths) + successes (succeeded paths).
///
/// # Revisit trigger — remove once the engine models FoT directly
///
/// Runtime suspicion is the only source of a FoT verdict today: a token with
/// no evidence is never FoT, and the K=2-distinct-pool threshold is what
/// eventually protects candidates from a fee-on-transfer token. This
/// mechanism exists only because the engine and pool trackers do not model
/// transfer fees — once they carry FoT state (a token whose pools deduct on
/// transfer is identifiable there), the suspicion registry and its dispatch
/// skip can be deleted rather than maintained here.
///
/// # Why this shape (not the `PoolDivergence` shape)
///
/// `PoolDivergence` tracks `(pool_key → last-flagged-block)` — a simple
/// block counter, because a single `SolverCalc` flag is sufficient
/// (the solver's state was wrong, period). FoT is different: the
/// `UniswapV2: K` label fires for stale state + thin-margin + FoT alike,
/// so a single revert cannot classify a token. The disambiguation is
/// token-vs-pool persistence (≥ K distinct pools, 0 successes), which
/// requires tracking the distinct failing pool addresses + the success flag.
#[derive(Debug, Default, Clone)]
pub struct FeeOnTransferRegistry {
    /// `token` → per-token record (distinct failing pools + success flag).
    records: HashMap<Address, FotTokenRecord>,
    /// Total paths skipped via the FoT registry (for logging parity with
    /// `PoolDivergence::total_divergent_dropped`).
    total_fot_dropped: u64,
}

impl FeeOnTransferRegistry {
    /// Construct a fresh, empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Record that `token` flagged a FoT suspicion at the pool identified by
    /// `pool_key` at `current_block`. Adds the pool identity to the token's
    /// failing-pool set + updates `last_flagged_block`. The key is the hop's
    /// [`PoolDivergenceKey`] (V2/V3 address, V4 `poolId`) — seeing the V4
    /// `poolId` rather than the shared PoolManager is what lets the K=2
    /// distinct-pool threshold fire for a V4 FoT token.
    pub fn record_suspicion(
        &mut self,
        token: Address,
        pool_key: PoolDivergenceKey,
        current_block: u64,
    ) {
        let record = self.records.entry(token).or_default();
        record.failing_pools.insert(pool_key);
        record.last_flagged_block = current_block;
    }

    /// Record that a path involving `token` SUCCEEDED at `current_block`.
    /// Sets `has_any_success = true` (sticky within the decay window) — the
    /// 0-success disambiguator. A true FoT token can never succeed (the fee
    /// always shorts the input), so a single success clears the token.
    pub fn record_success(&mut self, token: Address, current_block: u64) {
        let record = self.records.entry(token).or_default();
        record.has_any_success = true;
        record.last_flagged_block = current_block;
    }

    /// Is `token` FoT-confirmed as of `current_block`? Returns `true` iff:
    /// - the token has accumulated ≥ [`FOT_SUSPICION_THRESHOLD_POOLS`] distinct
    ///   reverting pool addresses,
    /// - AND no path involving the token has succeeded (`!has_any_success`),
    /// - AND the last suspicion was within [`FOT_DECAY_BLOCKS`] blocks.
    ///
    /// A token with no record has no evidence and returns `false`.
    #[must_use]
    pub fn is_fot(&self, token: Address, current_block: u64) -> bool {
        self.records
            .get(&token)
            .is_some_and(|r| Self::confirmed_within_window(r, current_block))
    }

    /// Total paths skipped via the FoT registry (mirrors
    /// `PoolDivergence::total_divergent_dropped`).
    #[must_use]
    pub fn total_fot_dropped(&self) -> u64 {
        self.total_fot_dropped
    }

    /// Increment the dropped-path tally (called by the dispatch leaf when a
    /// candidate is dropped because it routes through a FoT token).
    pub fn record_dropped(&mut self) {
        self.total_fot_dropped += 1;
    }

    /// The current confirmed-FoT token set (for the FFI getter + the
    /// `[fot]` rendering). One `(token, &record)` per confirmed-FoT token.
    /// Clears entries past the decay window.
    #[must_use]
    pub fn fot_tokens(&self, current_block: u64) -> Vec<(Address, &FotTokenRecord)> {
        self.records
            .iter()
            .filter(|(_, record)| Self::confirmed_within_window(record, current_block))
            .map(|(token, record)| (*token, record))
            .collect()
    }

    /// The confirmation predicate shared by `is_fot` + `fot_tokens`.
    fn confirmed_within_window(record: &FotTokenRecord, current_block: u64) -> bool {
        !record.has_any_success
            && record.failing_pools.len() >= FOT_SUSPICION_THRESHOLD_POOLS
            && current_block.saturating_sub(record.last_flagged_block) < FOT_DECAY_BLOCKS
    }

    /// The raw record for `token`, if any (for inspection / FFI).
    #[must_use]
    pub fn record_for(&self, token: Address) -> Option<&FotTokenRecord> {
        self.records.get(&token)
    }
}

#[expect(clippy::unwrap_used, clippy::expect_used)]
#[cfg(test)]
mod tests {
    use super::*;
    use crate::simulator::RevertingFrame;
    use crate::CapturedSwap;
    use crate::PoolDivergenceKey;
    use alloy::primitives::{address, Bytes, B256};

    const V2_POOL: Address = address!("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
    const V3_POOL: Address = address!("cccccccccccccccccccccccccccccccccccccccc");
    const V4_PM: Address = address!("dddddddddddddddddddddddddddddddddddddddd");
    const TOKEN_IN: Address = address!("eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee");
    const TOKEN_OUT: Address = address!("ffffffffffffffffffffffffffffffffffffffff");
    // Two DISTINCT V4 poolIds through the SAME PoolManager (V4_PM) — the
    // The acceptance: a V4 token failing across 2 distinct
    // poolIds must reach FoT confirmation (keyed by poolId, not the
    // shared PoolManager address, so the K=2 threshold can fire).
    const V4_POOL_ID_A: &str = "0xabcd000000000000000000000000000000000000000000000000000000000001";
    const V4_POOL_ID_B: &str = "0xabcd000000000000000000000000000000000000000000000000000000000002";
    /// A third `poolId` no hop in the shared-manager fixtures routes through.
    const V4_POOL_ID_C: &str = "0xabcd000000000000000000000000000000000000000000000000000000000003";
    /// A second `PoolManager` deployment (the manager half of the identity).
    const V4_OTHER_PM: Address = address!("d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1");
    /// The second V4 pool's own currency pair, so an attribution to it is
    /// distinguishable from the first pool's in the returned token.
    const V4_TOKEN_B_IN: Address = address!("1212121212121212121212121212121212121212");
    const V4_TOKEN_B_OUT: Address = address!("3434343434343434343434343434343434343434");

    // zfo = true → input token = token0 / currency0
    fn v2_hop_zfo(pool: Address) -> HopInfo {
        HopInfo::V2(degenbot_execution::V2HopInfo {
            pool_address: pool,
            token0_address: TOKEN_IN,
            token1_address: TOKEN_OUT,
            fee: 30,
            zfo: true,
        })
    }
    // zfo = false → input token = token1 / currency1
    fn v2_hop_one_for_zero(pool: Address) -> HopInfo {
        HopInfo::V2(degenbot_execution::V2HopInfo {
            pool_address: pool,
            token0_address: TOKEN_OUT,
            token1_address: TOKEN_IN,
            fee: 30,
            zfo: false,
        })
    }
    fn v3_hop(pool: Address) -> HopInfo {
        HopInfo::V3(degenbot_execution::V3HopInfo {
            pool_address: pool,
            token0_address: TOKEN_IN,
            token1_address: TOKEN_OUT,
            fee: 3000,
            zfo: true,
        })
    }
    fn v4_hop(pm: Address, pool_id_hex: &str) -> HopInfo {
        v4_hop_currencies(pm, pool_id_hex, TOKEN_IN, TOKEN_OUT)
    }

    /// A V4 hop with its own currency pair, so an attribution to one of two
    /// hops sharing a `PoolManager` is visible in the returned token.
    fn v4_hop_currencies(
        pm: Address,
        pool_id_hex: &str,
        currency0: Address,
        currency1: Address,
    ) -> HopInfo {
        HopInfo::V4(degenbot_execution::V4HopInfo {
            pool_manager_address: pm,
            pool_id_hex: pool_id_hex.to_string(),
            currency0_address: currency0,
            currency1_address: currency1,
            fee: 3000,
            tick_spacing: 60,
            hook_address: Address::ZERO,
            zfo: true,
        })
    }

    // Pool-identity helpers — wrap a hop address / V4 poolId hex into a
    // `PoolDivergenceKey`, the failing-pool identity the FoT registry keys on.
    fn v2_key(a: Address) -> PoolDivergenceKey {
        PoolDivergenceKey::V2(a)
    }
    fn v3_key(a: Address) -> PoolDivergenceKey {
        PoolDivergenceKey::V3(a)
    }
    fn v4_id(hex: &str) -> B256 {
        let body = degenbot_core::hex_utils::strip_hex_prefix(hex).expect("valid 0x hex");
        let bytes = alloy::hex::decode(body).expect("valid 0x hex");
        B256::from(<[u8; 32]>::try_from(bytes.as_slice()).expect("32 bytes"))
    }

    fn v4_key(hex: &str) -> PoolDivergenceKey {
        PoolDivergenceKey::V4(v4_id(hex))
    }

    fn frame(label: &str, target: Address) -> RevertingFrame {
        RevertingFrame {
            depth: 2,
            target,
            selector: [0x49, 0x49, 0x41, 0x00],
            pool_id: None,
            revert_data: Bytes::default(),
            label: label.to_string(),
            outcome_kind: "revert",
            gas_used: 0,
        }
    }

    /// The same frame, but one whose `PoolManager.swap` calldata decoded the
    /// named pool identity — the `(PoolManager, poolId)` pair attribution gets.
    fn frame_naming_pool(label: &str, target: Address, pool_id_hex: &str) -> RevertingFrame {
        RevertingFrame {
            pool_id: Some(v4_id(pool_id_hex)),
            ..frame(label, target)
        }
    }

    fn failure_no_captures(label: &str, target: Address) -> SimFailure {
        failure_with_frame(frame(label, target))
    }

    fn failure_with_frame(frame: RevertingFrame) -> SimFailure {
        SimFailure {
            candidate_id: degenbot_execution::CandidateId::new(
                1,
                degenbot_execution::DeploymentId::new(1),
            ),
            bucket: frame.label.clone(),
            fail_index: Some(3),
            revert_data: Bytes::default(),
            reverting_frame: Some(frame),
            captured_swaps: Vec::new(),
            log_hook_firings: None,
            reverted_swaps: None,
            optimal_input: Some(1000),
            hop_outputs: Some(Vec::new()),
            call_trace: None,
            zero_capital: None,
        }
    }

    // =====================================================================
    // reverting-frame attribution (V3 IIA / V4 CurrencyNotSettled)
    // =====================================================================

    #[test]
    fn v3_iia_revert_attributes_to_input_token_zfo_true() {
        let hops = vec![v3_hop(V3_POOL)];
        let f = failure_no_captures("IIA", V3_POOL);
        assert_eq!(
            fot_suspected_token(&f, &hops),
            Some((TOKEN_IN, v3_key(V3_POOL)))
        );
    }

    #[test]
    fn v4_currency_not_settled_attributes_to_input_token() {
        let hops = vec![v4_hop(V4_PM, V4_POOL_ID_A)];
        let f = failure_no_captures("CurrencyNotSettled", V4_PM);
        // The reverting frame's target is the shared PoolManager (V4_PM), but
        // the failing-pool identity is the hop's V4 `poolId` (`V4_POOL_ID_A`) —
        // and that keying is what lets a V4 token reach K=2 confirmation.
        assert_eq!(
            fot_suspected_token(&f, &hops),
            Some((TOKEN_IN, v4_key(V4_POOL_ID_A)))
        );
    }

    #[test]
    fn fot_v4_two_hops_same_poolmanager_names_the_second_pool() {
        // Two DISTINCT V4 pools inside ONE `PoolManager`. The failing frame's
        // calldata names the SECOND pool, so attribution must pick it — both its
        // input token and its `poolId` are the evidence recorded against the
        // token.
        let hops = vec![
            v4_hop(V4_PM, V4_POOL_ID_A),
            v4_hop_currencies(V4_PM, V4_POOL_ID_B, V4_TOKEN_B_IN, V4_TOKEN_B_OUT),
        ];
        let f = failure_with_frame(frame_naming_pool("CurrencyNotSettled", V4_PM, V4_POOL_ID_B));

        assert_eq!(
            fot_suspected_token(&f, &hops),
            Some((V4_TOKEN_B_IN, v4_key(V4_POOL_ID_B)))
        );
    }

    #[test]
    fn fot_v4_two_hops_same_poolmanager_without_identity_returns_none() {
        // The manager alone names two candidate pools. Attributing either would
        // be a guess, and a guess records a suspicion against a pool that did
        // not fail.
        let hops = vec![v4_hop(V4_PM, V4_POOL_ID_A), v4_hop(V4_PM, V4_POOL_ID_B)];
        let f = failure_no_captures("CurrencyNotSettled", V4_PM);

        assert_eq!(fot_suspected_token(&f, &hops), None);
    }

    #[test]
    fn fot_v4_named_pool_absent_from_the_path_returns_none() {
        // The frame names a third pool, and the path routes two others through
        // the same manager: neither hop is the failing pool.
        let hops = vec![v4_hop(V4_PM, V4_POOL_ID_A), v4_hop(V4_PM, V4_POOL_ID_B)];
        let f = failure_with_frame(frame_naming_pool("CurrencyNotSettled", V4_PM, V4_POOL_ID_C));

        assert_eq!(fot_suspected_token(&f, &hops), None);
    }

    #[test]
    fn fot_v4_named_pool_under_a_different_manager_returns_none() {
        // The identity is the PAIR: the same `poolId` under another `PoolManager`
        // deployment is a different pool, so the manager must agree too.
        let hops = vec![v4_hop(V4_OTHER_PM, V4_POOL_ID_A)];
        let f = failure_with_frame(frame_naming_pool("CurrencyNotSettled", V4_PM, V4_POOL_ID_A));

        assert_eq!(fot_suspected_token(&f, &hops), None);
    }

    #[test]
    fn fot_v4_malformed_hop_pool_id_returns_none() {
        // The frame names pool B, but that hop's `pool_id_hex` does not parse:
        // its identity is unusable, so attribution refuses instead of falling
        // back to the other hop through the same manager.
        let hops = vec![
            v4_hop(V4_PM, V4_POOL_ID_A),
            v4_hop(V4_PM, "0xnot-a-pool-id"),
        ];
        let f = failure_with_frame(frame_naming_pool("CurrencyNotSettled", V4_PM, V4_POOL_ID_B));

        assert_eq!(fot_suspected_token(&f, &hops), None);
    }

    #[test]
    fn fot_v4_single_hop_falls_back_to_the_pool_manager() {
        // One V4 hop through the manager is unambiguous even when the frame
        // carries no decoded identity — a `PoolManager` revert from `settle` or
        // `take` names no pool at all.
        let hops = vec![v4_hop(V4_PM, V4_POOL_ID_A)];
        let f = failure_no_captures("CurrencyNotSettled", V4_PM);

        assert_eq!(
            fot_suspected_token(&f, &hops),
            Some((TOKEN_IN, v4_key(V4_POOL_ID_A)))
        );
    }

    #[test]
    fn fot_v4_single_hop_named_by_its_pool_id_attributes() {
        let hops = vec![v4_hop(V4_PM, V4_POOL_ID_A)];
        let f = failure_with_frame(frame_naming_pool("CurrencyNotSettled", V4_PM, V4_POOL_ID_A));

        assert_eq!(
            fot_suspected_token(&f, &hops),
            Some((TOKEN_IN, v4_key(V4_POOL_ID_A)))
        );
    }

    #[test]
    fn fot_two_hop_frame_records_the_actual_failing_pool() {
        // End to end: the SECOND hop fails, so the suspicion is recorded against
        // pool B — not pool A, the first hop through the same manager, which
        // never failed.
        let hops = vec![
            v4_hop(V4_PM, V4_POOL_ID_A),
            v4_hop_currencies(V4_PM, V4_POOL_ID_B, V4_TOKEN_B_IN, V4_TOKEN_B_OUT),
        ];
        let f = failure_with_frame(frame_naming_pool("CurrencyNotSettled", V4_PM, V4_POOL_ID_B));
        let mut reg = FeeOnTransferRegistry::new();

        let (token, pool_key) = fot_suspected_token(&f, &hops).expect("the failing hop");
        reg.record_suspicion(token, pool_key, 100);

        let record = reg.record_for(token).expect("a suspicion was recorded");
        assert_eq!(token, V4_TOKEN_B_IN);
        assert!(
            !reg.is_fot(token, 100),
            "one failing pool is not confirmation"
        );
        assert!(
            record.failing_pools.contains(&v4_key(V4_POOL_ID_B)),
            "the suspicion names the pool that failed"
        );
        assert!(
            !record.failing_pools.contains(&v4_key(V4_POOL_ID_A)),
            "the first hop's pool was never suspected"
        );
    }

    #[test]
    fn fot_mixed_path_keeps_v3_address_attribution() {
        // A V3 frame keeps matching by pool address even on a path that also
        // holds two V4 hops through one manager — the V4 ambiguity does not leak
        // into the V2/V3 address identity.
        let hops = vec![
            v3_hop(V3_POOL),
            v4_hop(V4_PM, V4_POOL_ID_A),
            v4_hop(V4_PM, V4_POOL_ID_B),
        ];
        let f = failure_no_captures("IIA", V3_POOL);

        assert_eq!(
            fot_suspected_token(&f, &hops),
            Some((TOKEN_IN, v3_key(V3_POOL)))
        );
    }

    #[test]
    fn v2_hop_zfo_false_attributes_to_token1() {
        // zfo = false → input token is token1 (= TOKEN_IN, the FoT token here).
        let hops = vec![v2_hop_one_for_zero(V2_POOL)];
        let f = failure_no_captures("IIA", V2_POOL);
        assert_eq!(
            fot_suspected_token(&f, &hops),
            Some((TOKEN_IN, v2_key(V2_POOL)))
        );
    }

    #[test]
    fn non_fot_label_returns_none() {
        let hops = vec![v3_hop(V3_POOL)];
        let f = failure_no_captures("PoolNotInitialized", V3_POOL);
        assert_eq!(fot_suspected_token(&f, &hops), None);
    }

    #[test]
    fn v2_k_invariant_revert_attributes_to_input_token() {
        // The V2 pool's own K-invariant revert (Error(string) "UniswapV2: K")
        // is the ACTUAL V2 FoT signal on mainnet (the mainnet spike experiment).
        // The reverting target is the V2 pair address; the attribution finds
        // the hop with that pool_address → returns its input token.
        let hops = vec![v2_hop_zfo(V2_POOL)];
        let f = failure_no_captures("UniswapV2: K", V2_POOL);
        assert_eq!(
            fot_suspected_token(&f, &hops),
            Some((TOKEN_IN, v2_key(V2_POOL)))
        );
    }

    #[test]
    fn missing_reverting_frame_returns_none() {
        let hops = vec![v3_hop(V3_POOL)];
        let mut f = failure_no_captures("IIA", V3_POOL);
        f.reverting_frame = None;
        assert_eq!(fot_suspected_token(&f, &hops), None);
    }

    #[test]
    fn reverting_target_not_in_hops_returns_none() {
        // The reverting frame's target isn't any hop's pool — a dispatch
        // bookkeeping mismatch / an inner callback contract revert. Never
        // flag a token in this case.
        let hops = vec![v3_hop(V3_POOL)];
        let f = failure_no_captures("IIA", address!("9999999999999999999999999999999999999999"));
        assert_eq!(fot_suspected_token(&f, &hops), None);
    }

    #[test]
    fn multi_hop_path_attributes_to_the_reverting_hops_token() {
        // Two V3 hops; the second one reverts.
        let hops = vec![
            v3_hop(V3_POOL),
            v3_hop(address!("3333333333333333333333333333333333333333")),
        ];
        let f = failure_no_captures("IIA", address!("3333333333333333333333333333333333333333"));
        // The second hop's input token = TOKEN_IN (its zfo == true).
        let second_pool = address!("3333333333333333333333333333333333333333");
        assert_eq!(
            fot_suspected_token(&f, &hops),
            Some((TOKEN_IN, v3_key(second_pool)))
        );
    }

    // =====================================================================
    // V2 swap-mismatch attribution (captured_swaps populated, no revert)
    // =====================================================================

    fn swap_output_short(family: degenbot_simulation::SwapFamily, out: i128) -> CapturedSwap {
        use alloy::primitives::I256;
        CapturedSwap {
            emitter: V2_POOL,
            family,
            // exact-input: amount0 negative (paid), amount1 positive (received).
            amount0: I256::try_from(-1000).unwrap(),
            amount1: I256::try_from(out).unwrap(),
            sqrt_price_x96: U256::ZERO,
            liquidity: U256::ZERO,
            tick: 0,
        }
    }

    fn failure_with_swap_mismatch(
        captured: Vec<CapturedSwap>,
        hop_outputs: Vec<u128>,
    ) -> SimFailure {
        SimFailure {
            candidate_id: degenbot_execution::CandidateId::new(
                1,
                degenbot_execution::DeploymentId::new(1),
            ),
            bucket: "solver-calc-mismatch".to_string(),
            fail_index: Some(3),
            revert_data: Bytes::default(),
            reverting_frame: None, // V2 case: no revert.
            captured_swaps: captured,
            log_hook_firings: None,
            reverted_swaps: None,
            optimal_input: Some(1000),
            hop_outputs: Some(hop_outputs),
            call_trace: None,
            zero_capital: None,
        }
    }

    #[test]
    fn v2_swap_mismatch_attributes_to_input_token() {
        // Solver expected 3000 out; captured output 2950 (the FoT ate 50).
        let hops = vec![v2_hop_zfo(V2_POOL)];
        let f = failure_with_swap_mismatch(
            vec![swap_output_short(degenbot_simulation::SwapFamily::V2, 2950)],
            vec![3000],
        );
        assert_eq!(
            fot_suspected_token(&f, &hops),
            Some((TOKEN_IN, v2_key(V2_POOL)))
        );
    }

    #[test]
    fn v2_swap_match_returns_none() {
        // No mismatch — the swap output matches the solver's expected.
        let hops = vec![v2_hop_zfo(V2_POOL)];
        let f = failure_with_swap_mismatch(
            vec![swap_output_short(degenbot_simulation::SwapFamily::V2, 3000)],
            vec![3000],
        );
        assert_eq!(fot_suspected_token(&f, &hops), None);
    }

    /// No expectations cannot WITNESS a mismatch: the swap output has nothing
    /// to be short against, so this arm attributes nothing. The control beside
    /// it proves the reading is about the missing figures and not about a swap
    /// set that could never witness a mismatch.
    #[test]
    fn no_expectations_cannot_witness_a_token_mismatch() {
        let hops = vec![v2_hop_zfo(V2_POOL)];
        let captured = vec![swap_output_short(degenbot_simulation::SwapFamily::V2, 2950)];

        let witness = failure_with_swap_mismatch(captured.clone(), vec![3000]);
        assert_eq!(
            fot_suspected_token_from_swap_mismatch(&witness, &hops),
            Some((TOKEN_IN, v2_key(V2_POOL))),
            "control: the same swap set witnesses the mismatch when the figures are stated"
        );

        let mut absent = failure_with_swap_mismatch(captured, vec![3000]);
        absent.hop_outputs = None;
        assert_eq!(
            fot_suspected_token_from_swap_mismatch(&absent, &hops),
            None,
            "no expectations, no witness: the arm attributes nothing"
        );
    }

    #[test]
    fn v2_swap_mismatch_with_empty_captures_returns_none() {
        // captured_swaps empty → not SolverCalc → no attribution.
        let hops = vec![v2_hop_zfo(V2_POOL)];
        let f = failure_with_swap_mismatch(Vec::new(), Vec::new());
        assert_eq!(fot_suspected_token(&f, &hops), None);
    }

    #[test]
    fn v2_swap_mismatch_length_mismatch_returns_none() {
        // captured_swaps.len() (2) != hop_outputs.len() (1) → defensive guard.
        let hops = vec![v2_hop_zfo(V2_POOL)];
        let f = failure_with_swap_mismatch(
            vec![
                swap_output_short(degenbot_simulation::SwapFamily::V2, 2950),
                swap_output_short(degenbot_simulation::SwapFamily::V2, 2950),
            ],
            vec![3000],
        );
        assert_eq!(fot_suspected_token(&f, &hops), None);
    }

    // =====================================================================
    // combined wrapper — the two paths are mutually exclusive in practice
    // =====================================================================

    #[test]
    fn combined_wrapper_picks_reverting_frame_when_present() {
        // A V3 IIA revert: reverting_frame is Some, captured_swaps empty.
        // The wrapper should attribute via the reverting-frame path.
        let hops = vec![v3_hop(V3_POOL)];
        let f = failure_no_captures("IIA", V3_POOL);
        assert_eq!(
            fot_suspected_token(&f, &hops),
            Some((TOKEN_IN, v3_key(V3_POOL)))
        );
    }

    #[test]
    fn combined_wrapper_picks_swap_mismatch_when_no_reverting_frame() {
        let hops = vec![v2_hop_zfo(V2_POOL)];
        let f = failure_with_swap_mismatch(
            vec![swap_output_short(degenbot_simulation::SwapFamily::V2, 2950)],
            vec![3000],
        );
        assert_eq!(
            fot_suspected_token(&f, &hops),
            Some((TOKEN_IN, v2_key(V2_POOL)))
        );
    }

    // =====================================================================
    // FeeOnTransferRegistry — the storage + confirmation threshold
    // =====================================================================

    const SECOND_POOL: Address = address!("1111111111111111111111111111111111111111");
    const THIRD_POOL: Address = address!("2222222222222222222222222222222222222222");

    #[test]
    fn registry_single_failing_pool_does_not_flag_token() {
        // K=2 distinct pools required — a single failing pool (stale state)
        // does NOT flag the token as FoT.
        let mut reg = FeeOnTransferRegistry::new();
        reg.record_suspicion(TOKEN_IN, v2_key(V2_POOL), 100);
        assert!(!reg.is_fot(TOKEN_IN, 100));
    }

    #[test]
    fn registry_k_distinct_pools_flag_token() {
        // 2 distinct failing pools + 0 successes → flagged.
        let mut reg = FeeOnTransferRegistry::new();
        reg.record_suspicion(TOKEN_IN, v2_key(V2_POOL), 100);
        reg.record_suspicion(TOKEN_IN, v2_key(SECOND_POOL), 100);
        assert!(reg.is_fot(TOKEN_IN, 100));
    }

    #[test]
    fn registry_same_pool_twice_does_not_flag() {
        // 2 suspicions at the SAME pool → failing_pools.len() == 1 → not
        // flagged (the disambiguation: stale state fails at 1 pool).
        let mut reg = FeeOnTransferRegistry::new();
        reg.record_suspicion(TOKEN_IN, v2_key(V2_POOL), 100);
        reg.record_suspicion(TOKEN_IN, v2_key(V2_POOL), 101);
        assert!(!reg.is_fot(TOKEN_IN, 101));
    }

    // =====================================================================
    // V4 keying — the acceptance: a V4 token CAN be confirmed
    // =====================================================================

    #[test]
    fn registry_v4_distinct_pool_ids_flag_token() {
        // The spike's core acceptance — a synthetic V4 FoT token reaches
        // confirmation when it fails across TWO DISTINCT V4 poolIds (through
        // the SAME PoolManager). Keying each V4 pool under the shared
        // PoolManager address collapses `failing_pools` to {PoolManager}
        // so the K=2 threshold could never fire.
        let mut reg = FeeOnTransferRegistry::new();
        reg.record_suspicion(TOKEN_IN, v4_key(V4_POOL_ID_A), 100);
        reg.record_suspicion(TOKEN_IN, v4_key(V4_POOL_ID_B), 100);
        assert!(reg.is_fot(TOKEN_IN, 100));
    }

    #[test]
    fn registry_v4_single_pool_id_does_not_flag() {
        // Stale-state protection preserved for V4: a token failing at ONE V4
        // poolId only (a single stale V4 pool) stays UNflagged.
        let mut reg = FeeOnTransferRegistry::new();
        reg.record_suspicion(TOKEN_IN, v4_key(V4_POOL_ID_A), 100);
        reg.record_suspicion(TOKEN_IN, v4_key(V4_POOL_ID_A), 101);
        assert!(!reg.is_fot(TOKEN_IN, 101));
    }

    #[test]
    fn registry_v4_mixed_with_v2_reaches_confirmation() {
        // A V4 token failing at ONE V4 poolId + ONE V2 pool = 2 distinct
        // identities → confirmed (the cross-family disambiguation).
        let mut reg = FeeOnTransferRegistry::new();
        reg.record_suspicion(TOKEN_IN, v4_key(V4_POOL_ID_A), 100);
        reg.record_suspicion(TOKEN_IN, v2_key(V2_POOL), 100);
        assert!(reg.is_fot(TOKEN_IN, 100));
    }

    #[test]
    fn v4_currency_not_settled_two_distinct_pool_ids_confirm() {
        // End-to-end attribution → registry: two CurrencyNotSettled failures
        // on two DISTINCT V4 poolIds (both through V4_PM) confirm the token.
        let mut reg = FeeOnTransferRegistry::new();
        for pool_id in [V4_POOL_ID_A, V4_POOL_ID_B] {
            let hops = vec![v4_hop(V4_PM, pool_id)];
            let f = failure_no_captures("CurrencyNotSettled", V4_PM);
            if let Some((token, pool_key)) = fot_suspected_token(&f, &hops) {
                reg.record_suspicion(token, pool_key, 100);
            }
        }
        assert!(reg.is_fot(TOKEN_IN, 100));
    }

    #[test]
    fn v4_currency_not_settled_single_pool_id_stays_unconfirmed() {
        // Stale-state protection end-to-end: one V4 poolId (even across two
        // different suspicious blocks) never confirms the token.
        let mut reg = FeeOnTransferRegistry::new();
        for block in [100, 105] {
            let hops = vec![v4_hop(V4_PM, V4_POOL_ID_A)];
            let f = failure_no_captures("CurrencyNotSettled", V4_PM);
            if let Some((token, pool_key)) = fot_suspected_token(&f, &hops) {
                reg.record_suspicion(token, pool_key, block);
            }
        }
        assert!(!reg.is_fot(TOKEN_IN, 105));
    }

    #[test]
    fn registry_success_clears_flag_within_decay_window() {
        // 2 distinct failing pools, but a success was recorded → the
        // 0-success disambiguator keeps it unflagged (a token that ever
        // succeeds is not FoT).
        let mut reg = FeeOnTransferRegistry::new();
        reg.record_suspicion(TOKEN_IN, v2_key(V2_POOL), 100);
        reg.record_suspicion(TOKEN_IN, v2_key(SECOND_POOL), 100);
        assert!(reg.is_fot(TOKEN_IN, 100));
        reg.record_success(TOKEN_IN, 101);
        assert!(!reg.is_fot(TOKEN_IN, 101));
    }

    #[test]
    fn registry_decays_after_clean_window() {
        // A flagged token clears after FOT_DECAY_BLOCKS of clean history.
        let mut reg = FeeOnTransferRegistry::new();
        reg.record_suspicion(TOKEN_IN, v2_key(V2_POOL), 100);
        reg.record_suspicion(TOKEN_IN, v2_key(SECOND_POOL), 100);
        assert!(reg.is_fot(TOKEN_IN, 100));
        assert!(!reg.is_fot(TOKEN_IN, 100 + FOT_DECAY_BLOCKS));
    }

    #[test]
    fn registry_refresh_suspicion_extends_window() {
        // A fresh suspicion pushes the decay window forward.
        let mut reg = FeeOnTransferRegistry::new();
        reg.record_suspicion(TOKEN_IN, v2_key(V2_POOL), 100);
        reg.record_suspicion(TOKEN_IN, v2_key(SECOND_POOL), 100);
        // A second suspicion at block 150 → the decay window starts at 150.
        reg.record_suspicion(TOKEN_IN, v2_key(THIRD_POOL), 150);
        assert!(reg.is_fot(TOKEN_IN, 150));
        // Still flagged at 150 + 99 (within 100 blocks of 150).
        assert!(reg.is_fot(TOKEN_IN, 249));
        // Clears at 150 + 100.
        assert!(!reg.is_fot(TOKEN_IN, 250));
    }

    #[test]
    fn registry_fot_tokens_returns_only_confirmed() {
        let mut reg = FeeOnTransferRegistry::new();
        // TOKEN_IN: 2 distinct pools, 0 successes → confirmed FoT.
        reg.record_suspicion(TOKEN_IN, v2_key(V2_POOL), 100);
        reg.record_suspicion(TOKEN_IN, v2_key(SECOND_POOL), 100);
        // TOKEN_OUT: 1 pool → not confirmed.
        reg.record_suspicion(TOKEN_OUT, v2_key(V2_POOL), 100);
        let confirmed = reg.fot_tokens(100);
        assert_eq!(confirmed.len(), 1);
        assert_eq!(confirmed[0].0, TOKEN_IN);
        assert_eq!(confirmed[0].1.failing_pools.len(), 2);
        assert!(!confirmed[0].1.has_any_success);
    }

    #[test]
    fn registry_total_fot_dropped_tracks_skips() {
        let mut reg = FeeOnTransferRegistry::new();
        assert_eq!(reg.total_fot_dropped(), 0);
        reg.record_dropped();
        reg.record_dropped();
        assert_eq!(reg.total_fot_dropped(), 2);
    }

    #[test]
    fn registry_unknown_token_is_not_fot() {
        let reg = FeeOnTransferRegistry::new();
        assert!(!reg.is_fot(TOKEN_IN, 100));
        assert!(reg.fot_tokens(100).is_empty());
    }

    // =====================================================================
    // runtime suspicion is the only verdict path
    // =====================================================================

    fn reg_flagged_at_two_pools(reg: &mut FeeOnTransferRegistry, token: Address) {
        reg.record_suspicion(token, v2_key(V2_POOL), 100);
        reg.record_suspicion(token, v2_key(SECOND_POOL), 100);
    }

    #[test]
    fn no_evidence_token_is_not_fot() {
        // No suspicion has ever been recorded: absence of evidence is not a
        // FoT verdict.
        let reg = FeeOnTransferRegistry::new();
        assert!(!reg.is_fot(TOKEN_IN, 100));
        assert!(reg.fot_tokens(100).is_empty());
    }

    #[test]
    fn suspicion_is_sufficient_to_confirm() {
        // Two distinct failing pools with no success: the runtime threshold is
        // the ONLY path to a FoT verdict, and it is sufficient on its own.
        let mut reg = FeeOnTransferRegistry::new();
        reg_flagged_at_two_pools(&mut reg, TOKEN_IN);
        assert!(reg.is_fot(TOKEN_IN, 100));
        assert_eq!(reg.fot_tokens(100).len(), 1);
    }

    #[test]
    fn a_success_clears_the_suspicion() {
        // A token that transfers normally even once is proven non-FoT.
        let mut reg = FeeOnTransferRegistry::new();
        reg_flagged_at_two_pools(&mut reg, TOKEN_IN);
        assert!(reg.is_fot(TOKEN_IN, 100));
        reg.record_success(TOKEN_IN, 101);
        assert!(!reg.is_fot(TOKEN_IN, 101));
        assert!(reg.fot_tokens(101).is_empty());
    }

    // =====================================================================
    // hop_output_token (the broadened success-clearing leg)
    // =====================================================================

    #[test]
    fn hop_output_token_mirrors_input_across_families() {
        // zfo = true → input token0, output token1.
        assert_eq!(hop_output_token(&v2_hop_zfo(V2_POOL)), TOKEN_OUT);
        assert_eq!(hop_input_token(&v2_hop_zfo(V2_POOL)), TOKEN_IN);
        // zfo = false → input token1, output token0.
        assert_eq!(hop_output_token(&v2_hop_one_for_zero(V2_POOL)), TOKEN_OUT);
        assert_eq!(hop_input_token(&v2_hop_one_for_zero(V2_POOL)), TOKEN_IN);
        assert_eq!(hop_output_token(&v3_hop(V3_POOL)), TOKEN_OUT);
        assert_eq!(hop_output_token(&v4_hop(V4_PM, V4_POOL_ID_A)), TOKEN_OUT);
    }
}
