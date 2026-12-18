//! Per-family resolve projections — the deepened internals of
//! [`ArbitrageEngine::resolve_path`](crate::arb_engine::ArbitrageEngine).
//!
//! One file per pool family exposing a free
//! `project_<family>(&BotState, &MixedPoolRef) -> Result<(ResolvedHop, u64),
//! MissingHopReason>` (u64 = the hop's state nonce). The projection is a pure
//! function of the locked [`BotState`] snapshot (ADR-003); it is internal to
//! `degenbot-bot` and never reached by `PyO3`. ADR-015 placement is unchanged —
//! the projection stays in degenbot-bot; only its internals moved here.
//!
//! `resolve_hops` also captures each projected hop's path-level trust flags
//! ([`Caveats`]): a hop registered with Sparse tick coverage makes the whole
//! path approximate, and the flag rides [`ResolvedMixedPath`] into the solve
//! result so dispatch and telemetry see it. Nothing is refused for it — sparse
//! pools are admitted, their results merely carry the caveat (ADR-037's
//! hooked-pool precedent, minus the exclusion).
//!
//! `resolve_hops` collects EVERY failing hop — it does not stop at
//! the first `Err`. Prior successful hops still project; each failure is
//! returned as a `HopDeficit` so the path state machine can track every
//! responsible pool independently and clear it as it becomes suitable.
//! `valid` stays false whenever ANY hop failed. Reasons are logged at
//! `debug` so "why was this path rejected" is answerable on demand but
//! invisible in normal runs.
//!
//! concentrated liquidity guardrail: [`concentrated_liquidity`] holds two SELF-CONTAINED entries. There is deliberately
//! no shared V3/V4 constructor — fee convention and net-sign direction differ
//! (GLOSSARY.md "concentrated-liquidity-projection guardrail"); the
//! shared surface is only the file + the thin `ResolvedHop` wrap + nonce
//! return.

use degenbot_core::diag;
use degenbot_core::op_error;
pub mod balancer_stable;
pub mod balancer_weighted;
pub mod concentrated_liquidity;
pub mod curve;
pub mod solidly;
pub mod v2;

use hashbrown::HashMap;
use std::sync::Arc;

use degenbot_pools::solve::{HopType, MixedPoolRef, ResolvedHop, ResolvedMixedPath};
use degenbot_pools::{has_amount_modifying_hook, Caveats, V4PoolIdentity};

use super::BotState;
#[cfg(test)]
use degenbot_core::fee::fee_ratio;

/// A cached hop projection: either a successfully built [`ResolvedHop`] or
/// the terminal invalidation reason, tagged with the pool `state_nonce` it
/// was built against.
#[derive(Clone, Debug)]
pub enum CachedProjection {
    /// A built hop snapshot. Shared via `Arc` so N paths referencing the
    /// same (pool, direction) clone one allocation instead of re-walking.
    Hop(Arc<ResolvedHop>),
    /// The projection failed for this nonce (e.g. `SequenceUnavailable`).
    /// Cached too: the failed concentrated liquidity tick-walk is the expensive case, and live
    /// data shows roughly half of affected paths die here every cycle.
    Invalid(MissingHopReason),
}

impl CachedProjection {
    /// Re-materialize the projection into a path's hop list: an owned hop
    /// clone for `Ok`, the reason for an invalid entry. (Nonces are re-read
    /// from `core` by the caller — never trusted from a cached entry.)
    fn materialize(&self) -> Result<ResolvedHop, MissingHopReason> {
        // The clone is now cheap for concentrated liquidity hops - the tick-range
        // sequence rides in an Arc built once per (pool, direction, nonce),
        // so N paths sharing a memo hit clone an enum of Arc bumps.
        match self {
            Self::Hop(arc) => Ok((**arc).clone()),
            Self::Invalid(reason) => Err(*reason),
        }
    }
}

/// Per-(pool, direction) hop-projection memo shared across paths and solve
/// cycles. Keyed by `(HopType, pool_key, zero_for_one)`; every entry carries
/// the `state_nonce` it was built against, so a stale entry is detected by
/// comparing against `core.pool_state_nonce` before reuse — correctness does
/// not depend on invalidation hooks (every state mutation bumps the nonce,
/// including reorg rollback).
///
/// Growth is bounded by the number of distinct (pool, direction) pairs ever
/// touched by resolution — the registered pool universe, not per-path work.
///
/// EXPIRY GRANULARITY (crossing-table cache review): concentrated liquidity crossing tables ride
/// inside the cached `ResolvedHop` and therefore share this whole-pool nonce
/// invalidation. A crossing table is prefix-cumulative
/// (`crossing_gross_input[k]` sums the gross inputs of ranges `0..k-1`), so a
/// single liquidity event can stale a SUFFIX of the table — not one isolated
/// tick entry. Whole-pool invalidation is the correct-safe granularity and also
/// the one every Mint/Burn/ModifyLiquidity already implements by bumping
/// `state_nonce`. A tick-keyed expiry map is deliberately NOT used: it would
/// need a nontrivial tick→affected-suffix index for a cache rebuilt in
/// microseconds, adding risk without a measured win.
/// Sharded concurrency-ready form of the former flat
/// `HashMap<(HopType, pool_key, zero_for_one), (CachedProjection, u64)>`
/// : the per-path resolve loop runs across parallel chunks, so the
/// memo must be shared by reference - chunk-local caches would multiply the
/// expensive concentrated liquidity tick-walk per shared pool (the cache exists so one walk
/// serves N paths). Shard locks guard only map access; the projection walk
/// happens OUTSIDE the lock (misses are the CPU-heavy case), so cross-path
/// hit reuse survives without serializing the loop.
///
/// SINGLE-FLIGHT dedup: the walk runs outside the lock, so two chunks
/// missing the same (dirty) key concurrently would EACH walk it and EACH
/// store, inflating the projection count above the serial arm's (the
/// `resolve_chunk_parity` test's cache-reuse invariant). `in_flight` guards
/// that: a thread finding another walker mid-flight for the SAME key blocks
/// on the shard condvar and re-checks the map when the walker publishes,
/// so exactly ONE walk per key serves every concurrent requester (the
/// projection-count invariant the parity test pins). The walk itself is
/// still outside the lock, so only same-key requesters serialize — never
/// distinct pools sharing a shard.
///
/// Nonce validation is unchanged: entries carry the state nonce they were
/// built against and a stale entry is detected at read time, so no wrong
/// sharing is possible even with concurrent inserts racing. A waiter whose
/// nonce advanced past the freshly published entry re-acquires the flight
/// and re-projects (last-writer-wins), preserving the stale-detection
/// semantics of the unsynchronized form.
type HopCacheEntryMap = HashMap<(HopType, u64, bool), (CachedProjection, u64)>;

/// Per-shard state: the entry map + the set of keys whose projection walk
/// is currently in flight on another thread.
#[derive(Default)]
struct HopShardState {
    map: HopCacheEntryMap,
    in_flight: HashMap<(HopType, u64, bool), ()>,
    #[cfg(test)]
    waiters: usize,
}

struct HopShard {
    state: parking_lot::Mutex<HopShardState>,
    cv: parking_lot::Condvar,
    #[cfg(test)]
    waiter_cv: parking_lot::Condvar,
}

pub struct HopProjectionCache {
    shards: [HopShard; HOP_CACHE_SHARDS],
}

impl Default for HopProjectionCache {
    fn default() -> Self {
        Self::new()
    }
}

const HOP_CACHE_SHARDS: usize = 64;

impl HopProjectionCache {
    #[must_use]
    pub fn new() -> Self {
        Self {
            shards: std::array::from_fn(|_| HopShard {
                state: parking_lot::Mutex::new(HopShardState::default()),
                cv: parking_lot::Condvar::new(),
                #[cfg(test)]
                waiter_cv: parking_lot::Condvar::new(),
            }),
        }
    }

    /// Shard pick: splitmix64 over the pool key folded with the
    /// type/direction bits, so hot pools do not all land on one shard. The
    /// final `as usize` truncation is safe: the mod-64 fold bounds the value.
    #[expect(clippy::cast_possible_truncation)]
    fn shard_of(key: (HopType, u64, bool)) -> usize {
        let mut h = key.1 ^ ((key.0 as u64) << 1) ^ u64::from(key.2);
        h = (h ^ (h >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        h = (h ^ (h >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        ((h ^ (h >> 31)) % HOP_CACHE_SHARDS as u64) as usize
    }

    /// Memo hit-or-single-flight-miss for one hop projection (the body of
    /// `resolve_hops`' memo branch). Returns the projection (replayed from
    /// the memo, or computed via `compute`) plus whether THIS call ran the
    /// walk — only actual walkers count, so N concurrent misses of one key
    /// increment the projection counter exactly once, matching the serial
    /// arm byte-for-byte.
    ///
    /// DEADLOCK SAFETY: a flight owner never blocks (its `compute` is one
    /// pure pool projection that never touches the cache), so every
    /// condvar-waiter's release chain terminates. The `FlightGuard` clears
    /// the in-flight mark and wakes waiters even if `compute` panics.
    pub fn get_or_project(
        &self,
        key: (HopType, u64, bool),
        current_nonce: u64,
        compute: impl FnOnce() -> Result<(ResolvedHop, u64), MissingHopReason>,
    ) -> (Result<(ResolvedHop, u64), MissingHopReason>, bool) {
        struct FlightGuard<'a> {
            cache: &'a HopProjectionCache,
            key: (HopType, u64, bool),
            shard: usize,
        }
        impl Drop for FlightGuard<'_> {
            fn drop(&mut self) {
                let shard = &self.cache.shards[self.shard];
                let mut state = shard.state.lock();
                state.in_flight.remove(&self.key);
                shard.cv.notify_all();
            }
        }

        let shard_idx = Self::shard_of(key);
        loop {
            let mut state = self.shards[shard_idx].state.lock();
            // Double-checked hit: re-validate under the same lock acquisition
            // that decides the flight, so a waiter waking after the walker's
            // publish takes the hit path without a second lock round-trip.
            if let Some((cached, built_nonce)) = state.map.get(&key) {
                if *built_nonce == current_nonce {
                    let replay = cached.materialize();
                    return (replay.map(|hop| (hop, current_nonce)), false);
                }
            }
            if state.in_flight.insert(key, ()).is_none() {
                // We own the walk. Compute outside the lock; the guard
                // guarantees in-flight teardown + waiter wakeup even on panic.
                drop(state);
                let guard = FlightGuard {
                    cache: self,
                    key,
                    shard: shard_idx,
                };
                let projected = compute();
                let entry = match &projected {
                    Ok((hop, _)) => CachedProjection::Hop(Arc::new(hop.clone())),
                    Err(reason) => CachedProjection::Invalid(*reason),
                };
                self.shards[shard_idx]
                    .state
                    .lock()
                    .map
                    .insert(key, (entry, current_nonce));
                drop(guard);
                return (projected, true);
            }
            // Another thread is walking this exact key: wait for its publish
            // and re-check (the hit path above handles the walker's publish;
            // a nonce mismatch loops back to acquire the flight).
            #[cfg(test)]
            {
                state.waiters += 1;
                self.shards[shard_idx].waiter_cv.notify_all();
            }
            self.shards[shard_idx].cv.wait(&mut state);
            #[cfg(test)]
            {
                state.waiters = state.waiters.saturating_sub(1);
            }
        }
    }

    /// Block a test's flight owner until `count` waiters are parked on the
    /// key's condvar, so the concurrency test no longer widens its window with
    /// a wall-clock sleep.
    #[cfg(test)]
    fn wait_for_waiters(&self, key: (HopType, u64, bool), count: usize) {
        let shard = &self.shards[Self::shard_of(key)];
        let mut state = shard.state.lock();
        while state.waiters < count {
            shard.waiter_cv.wait(&mut state);
        }
    }

    /// Raw entry clone under the shard lock (cheap: `Arc` inside). Test-only:
    /// production reads go through `get_or_project` (flight + nonce validation
    /// in one critical section).
    #[cfg(test)]
    fn get_entry(&self, key: &(HopType, u64, bool)) -> Option<(CachedProjection, u64)> {
        self.shards[Self::shard_of(*key)]
            .state
            .lock()
            .map
            .get(key)
            .cloned()
    }
}

/// Why a `project_<family>` hop could not be projected — the shared reason
/// vocabulary across rows, rendered by `short_label` for JSONL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MissingHopReason {
    /// The pool's state entry was missing from `BotState`.
    MissingState,
    /// The pool's identity entry was missing — including the Solidly
    /// Aerodrome/V2 fall-through (neither identity present).
    MissingIdentity,
    /// A token-registry (decimals) entry for one side of the pair was missing.
    MissingTokenPair,
    /// Fewer than two elements available: a pool with <2 tokens (no pairwise
    /// hop can be formed) or a path with <2 hops.
    TooFewTokens,
    /// A variant byte (pow version, Curve y/d variant, ...) decoded to nothing.
    UnknownVariant,
    /// A pairwise index fell outside the token list.
    OutOfRange,
    /// `build_int_v*_sequence` returned `None` (no integer tick-range sequence
    /// for the direction, e.g. tick-range cache miss).
    SequenceUnavailable,
    /// The balancer-stable invariant calculation errored.
    InvariantError,
    /// ADR-040: the pool is quarantine-excluded from solve resolution
    /// (tainted surface). Clearable — `release_pool` re-admits it — so this
    /// is deliberately NOT in `is_structurally_unroutable`.
    Quarantined,
    /// The pool cannot host a swap in this direction at its current state
    /// (directional viability gate — ported from the archived Python
    /// `swap_is_viable`; O(1), checked BEFORE any tick-range walk).
    NotViable,
    /// F2: the pool's charge is carried by its hook and this direction has never
    /// been measured, so there is no fee to rank it at (never fee 0). Clearable
    /// — the black-box twin's measurement writes the record and bumps the pool's
    /// state nonce, which re-walks this hop.
    HookFeeUnmeasured,
    /// F2: the chain REFUSES this pool's direction outright (the quote frame
    /// reverted in the hook or the manager), so no fee could make it a hop.
    /// Clearable: a later measurement supersedes the refusal.
    HookFeeRefused,
    /// F2: the measured charge is a rebate (negative), which cannot be searched
    /// at the white-box walk's fee-0 floor; never priced as zero.
    HookFeeRebate,
}

/// One unprojectable hop inside a resolved path: the failing pool
/// plus the reason. `resolve_hops` returns the FULL set (not just the first
/// failure) so the path state machine can clear each responsible pool
/// independently.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HopDeficit {
    /// The hop's pool family + key (identifies the responsible pool).
    pub hop_type: HopType,
    /// The hop's pool key within its family.
    pub pool_key: u64,
    /// Why this hop could not be projected.
    pub reason: MissingHopReason,
}

/// Why [`resolve_hops`] refused the path itself before projection (an arity
/// error, not a hop deficit).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolveHopsError {
    /// A path with fewer than two hops is not a solvable composition.
    TooFewHops {
        /// The number of hops supplied.
        hops: usize,
    },
}

impl std::fmt::Display for ResolveHopsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooFewHops { hops } => {
                write!(f, "resolve_hops: path has {hops} hop(s), need at least 2")
            }
        }
    }
}

impl std::error::Error for ResolveHopsError {}
impl std::fmt::Display for MissingHopReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            Self::MissingState => "missing pool state",
            Self::MissingIdentity => "missing pool identity",
            Self::MissingTokenPair => "missing token entry",
            Self::TooFewTokens => "pool has fewer than 2 tokens, or path has fewer than 2 hops",
            Self::UnknownVariant => "unknown variant byte",
            Self::OutOfRange => "pairwise index out of range",
            Self::SequenceUnavailable => "integer tick-range sequence unavailable",
            Self::InvariantError => "stable invariant calculation failed",
            Self::NotViable => "pool not viable in the swap direction",
            Self::HookFeeUnmeasured => "hook-carried charge never measured in this direction",
            Self::HookFeeRefused => "chain refuses this pool direction",
            Self::HookFeeRebate => "hook rebate (negative charge) cannot be searched at fee 0",
            Self::Quarantined => "pool quarantined (tainted surface, ADR-040)",
        };
        f.write_str(s)
    }
}

impl MissingHopReason {
    /// structural/topology failures that can never self-heal from a
    /// pool going dirty — a misconfigured pool or path shape, not a state
    /// that can clear. A path with one must be REJECTED LOUDLY at
    /// construction (`register_path`), not stored as a state that could
    /// silently evade detection.
    #[must_use]
    pub const fn is_structurally_unroutable(self) -> bool {
        matches!(
            self,
            Self::TooFewTokens | Self::UnknownVariant | Self::OutOfRange
        )
    }

    /// The stable `snake_case` JSONL label (the offline-review contract for
    /// per-deficit reasons; the prose `Display` form stays for logs).
    #[must_use]
    pub const fn short_label(self) -> &'static str {
        match self {
            Self::MissingState => "missing_state",
            Self::MissingIdentity => "missing_identity",
            Self::MissingTokenPair => "missing_token_pair",
            Self::TooFewTokens => "too_few_tokens",
            Self::UnknownVariant => "unknown_variant",
            Self::OutOfRange => "out_of_range",
            Self::SequenceUnavailable => "sequence_unavailable",
            Self::InvariantError => "invariant_error",
            Self::NotViable => "not_viable",
            Self::HookFeeUnmeasured => "hook_fee_unmeasured",
            Self::HookFeeRefused => "hook_fee_refused",
            Self::HookFeeRebate => "hook_fee_rebate",
            Self::Quarantined => "quarantined",
        }
    }
}

/// Log a hop invalidation at `debug` (path context + hop index + reason).
fn log_invalidation(pool_ref: &MixedPoolRef, hop_index: usize, reason: MissingHopReason) {
    diag!(domain = state, ?pool_ref,
        hop = hop_index,
        %reason,
        "hop invalidates the path"
    );
}

/// The cross-family projection dispatcher. Callers log each returned deficit
/// at `debug` with the path context this signature deliberately does not
/// receive. Owns the accumulators (`max_update_block`, `state_nonces`) and
/// the `valid` flag, which is true only when the deficit list is empty. Every
/// failing hop is collected into the returned deficit vector and the walk
/// continues, so the path state machine can clear each responsible pool
/// independently.
///
/// Projections are MEMOIZED in `cache` keyed by `(pool_type, pool_key,
/// zero_for_one)` and validated against the pool's live `state_nonce`: a
/// hit re-clones the shared snapshot (no tick walk); a miss (first touch,
/// or any state mutation since — every mutation including reorg rollback
/// bumps the nonce) projects fresh and stores. The nonce comparison IS the
/// invalidation; there are no invalidation hooks to miss.
///
/// `projection_count` (optional probe) counts actual family projections —
/// the cache-miss metric separating "N paths re-walked one dirty pool"
/// from "one walk served N paths" (tests + solve-phase telemetry).
/// # Errors
///
/// [`ResolveHopsError::TooFewHops`] when `pool_refs.len() < 2`: an arity
/// refusal is not an empty deficit list, so callers can never mistake it for
/// a fully-projected path.
pub fn resolve_hops(
    core: &BotState,
    pool_refs: &[MixedPoolRef],
    resolved: &mut ResolvedMixedPath,
    cache: &HopProjectionCache,
    mut projection_count: Option<&mut u64>,
    // Fused memo switch: 'false' makes this behave as if
    // 'cache' were empty — never read a hit, never store an entry —
    // so the promoted S1 cache differs in build cost ONLY. The engine
    // resolves the default once at construction
    // from its instance config.
    memo: bool,
) -> Result<Vec<HopDeficit>, ResolveHopsError> {
    resolved.hops.clear();
    resolved.valid = false;
    resolved.state_nonces.clear();
    resolved.caveats = Caveats::default();

    // a path with <2 hops is rejected loudly at `register_path`,
    // so reaching here is a programming error. Return no deficits rather than
    // fabricating a responsible pool that could never clear.
    if pool_refs.len() < 2 {
        op_error!(
            domain = state,
            hops = pool_refs.len(),
            "resolve_hops: path has <2 hops"
        );
        return Err(ResolveHopsError::TooFewHops {
            hops: pool_refs.len(),
        });
    }

    resolved.hops.reserve(pool_refs.len());
    resolved.state_nonces.reserve(pool_refs.len());
    let mut deficits: Vec<HopDeficit> = Vec::new();

    for (hop_index, pool_ref) in pool_refs.iter().enumerate() {
        // ADR-040 quarantine gate: a quarantined pool is invisible to solve
        // resolution. Checked BEFORE the memo read so a cached valid hop can
        // never serve a tainted pool, and NOT written into the cache so no
        // `Invalid(Quarantined)` entry can shadow the release path.
        if core.is_pool_quarantined(pool_ref.pool_key) {
            log_invalidation(pool_ref, hop_index, MissingHopReason::Quarantined);
            deficits.push(HopDeficit {
                hop_type: pool_ref.hop_type,
                pool_key: pool_ref.pool_key,
                reason: MissingHopReason::Quarantined,
            });
            continue;
        }
        // Capture the max price-clock `update_block` across all hops.
        resolved.max_update_block = resolved
            .max_update_block
            .max(core.pool_update_block(pool_ref.pool_key));

        let cache_key = (pool_ref.hop_type, pool_ref.pool_key, pool_ref.zero_for_one);
        let current_nonce = core.pool_state_nonce(pool_ref.pool_key);

        let project_family = || match pool_ref.hop_type {
            HopType::V2 => v2::project_v2(core, pool_ref),
            // ONE concentrated liquidity dispatch row (ADR-073 D2): both concentrated liquidity designs route
            // through the family read module's capture_hop door; the row
            // does the registry lookup and the ResolvedHop wrap.
            HopType::V3 | HopType::V4 => concentrated_liquidity::project(core, pool_ref),
            HopType::SolidlyStable => solidly::project_solidly(core, pool_ref),
            HopType::BalancerWeighted => {
                balancer_weighted::project_balancer_weighted(core, pool_ref)
            }
            HopType::BalancerStable => balancer_stable::project_balancer_stable(core, pool_ref),
            HopType::CurveStableswap => curve::project_curve(core, pool_ref),
        };

        let projection = if memo {
            // Single-flight memo read/compute (T2 sharded map): a hit re-clones
            // the shared snapshot (no tick walk); a miss projects fresh and
            // stores exactly once, with concurrent same-key misses waiting on
            // the flight instead of re-walking (parity with the serial arm's
            // projection count).
            let (projected, walked) =
                cache.get_or_project(cache_key, current_nonce, project_family);
            if walked {
                if let Some(count) = projection_count.as_deref_mut() {
                    *count += 1;
                }
            }
            projected
        } else {
            // Gate OFF: skip the memo entirely — every hop re-projects,
            // byte-exact either way.
            if let Some(count) = projection_count.as_deref_mut() {
                *count += 1;
            }
            project_family()
        };

        match projection {
            Ok((hop, nonce)) => {
                resolved.hops.push(hop);
                resolved.state_nonces.push(nonce);
                // Trust flags ride the path: a hop whose registration coverage is
                // Sparse makes the WHOLE path approximate (union — one sparse hop
                // is enough). The probe is per hop at admission because coverage
                // is a registration-time fact of the POOL, not of the projected
                // sequence — so it needs no cache entry and cannot go stale
                // behind the projection memo.
                if let Some(coverage) = core.pool_tick_coverage(pool_ref.pool_key) {
                    resolved.caveats = resolved.caveats.union(Caveats::for_coverage(coverage));
                }
                // ADR-090: an amount-modifying V4 hook makes this hop's
                // standard-math walk an approximation (the hook's deltas are
                // arbitrary bytecode). The path carries the caveat until the
                // finalist re-quote prices every hooked leg black-box at the
                // anchor; a path whose hooked legs were all re-quoted exact
                // drops it. The flag is registered here (not at the family
                // row) so a re-projection from the memo cannot lose it: it is
                // an identity fact of the pool, read fresh every admission.
                if pool_ref.hop_type == HopType::V4
                    && core
                        .pool_slice::<V4PoolIdentity>(pool_ref.pool_key)
                        .is_some_and(|identity| has_amount_modifying_hook(identity.pool_key.hooks))
                {
                    resolved.caveats = resolved.caveats.union(Caveats::HOOKED_POOL);
                }
            }
            Err(reason) => {
                log_invalidation(pool_ref, hop_index, reason);
                // CONTINUE past this failure — collect every failing
                // pool so the path state machine can clear them independently.
                deficits.push(HopDeficit {
                    hop_type: pool_ref.hop_type,
                    pool_key: pool_ref.pool_key,
                    reason,
                });
            }
        }
    }

    if deficits.is_empty() {
        resolved.valid = true;
    }
    Ok(deficits)
}

#[cfg(test)]
mod tests {
    #![expect(clippy::expect_used, clippy::panic)]

    use hashbrown::HashMap;
    use std::sync::Arc;

    use super::*;
    use crate::{
        BotState, PoolTickCoverage, RegisterV2PoolParams, RegisterV3PoolParams,
        RegisterV4PoolParams, TickInfo, V4PoolKey,
    };
    use alloy::primitives::aliases::U112;
    use alloy::primitives::{Address, U128, U256};
    use degenbot_pools::solve::{HopType, MixedPoolRef, ResolvedHop, ResolvedMixedPath};
    use degenbot_pools::{ConcentratedLiquidityWordProfile, IntTickRangeCrossing};

    /// Test wrapper: every non-arity test path has >=2 hops, so unwrap the
    /// arity Result and keep the existing deficit-vector assertions unchanged.
    fn resolve_hops(
        core: &BotState,
        pool_refs: &[MixedPoolRef],
        resolved: &mut ResolvedMixedPath,
        cache: &HopProjectionCache,
        projection_count: Option<&mut u64>,
        memo: bool,
    ) -> Vec<HopDeficit> {
        super::resolve_hops(core, pool_refs, resolved, cache, projection_count, memo)
            .expect("test path has at least two hops")
    }

    fn ref_v3(pool_key: u64) -> MixedPoolRef {
        MixedPoolRef {
            hop_type: HopType::V3,
            pool_key,
            zero_for_one: true,
        }
    }

    fn ref_v4(pool_key: u64) -> MixedPoolRef {
        MixedPoolRef {
            hop_type: HopType::V4,
            pool_key,
            zero_for_one: true,
        }
    }

    fn register_v3(core: &mut BotState, addr: [u8; 20]) -> u64 {
        register_v3_with(core, addr, PoolTickCoverage::Tracked)
    }

    fn register_v3_with(core: &mut BotState, addr: [u8; 20], coverage: PoolTickCoverage) -> u64 {
        let mut t = HashMap::new();
        t.insert(
            120,
            TickInfo {
                liquidity_gross: U128::from(10_000),
                liquidity_net: 5_000i128,
                block: 0,
            },
        );
        t.insert(
            -120,
            TickInfo {
                liquidity_gross: U128::from(8_000),
                liquidity_net: -4_000i128,
                block: 0,
            },
        );
        core.register_v3_pool(&RegisterV3PoolParams {
            address: Address::from(addr),
            token0: Address::from([0x30u8; 20]),
            token1: Address::from([0x31u8; 20]),
            fee: 3000,
            tick_spacing: 60,
            factory: Address::ZERO,
            sqrt_price_x96: U256::from(79_228_162_514_264_337_593_543_950_336u128),
            liquidity: 10_000_000_000_000,
            tick: 0,
            tick_data: t,
            update_block: 42,
            tick_data_block: None,
            coverage,
            fetcher: None,
            ..Default::default()
        })
        .expect("v3 registration")
    }

    /// The allocation pointer of the cached hop's word-boundary profile `Arc` -
    /// stable while the cache entry is unchanged, new after re-projection.
    fn profile_ptr(
        cache: &HopProjectionCache,
        key: &(HopType, u64, bool),
    ) -> *const Vec<Option<Arc<ConcentratedLiquidityWordProfile>>> {
        match &cache.get_entry(key).expect("entry") {
            (CachedProjection::Hop(arc), _) => match arc.as_ref() {
                ResolvedHop::V3 { prepared, .. } => Arc::as_ptr(&prepared.profiles),
                _ => panic!("expected a cached V3 hop"),
            },
            (CachedProjection::Invalid(_), _) => panic!("expected a cached hop, got invalid"),
        }
    }

    /// The allocation pointer of the cached hop's crossing-table `Arc` -
    /// stable while the cache entry is unchanged, new after re-projection.
    fn crossing_ptr(
        cache: &HopProjectionCache,
        key: &(HopType, u64, bool),
    ) -> *const Vec<IntTickRangeCrossing> {
        match &cache.get_entry(key).expect("entry") {
            (CachedProjection::Hop(arc), _) => match arc.as_ref() {
                ResolvedHop::V3 { prepared, .. } => Arc::as_ptr(&prepared.crossings),
                _ => panic!("expected a cached V3 hop"),
            },
            (CachedProjection::Invalid(_), _) => panic!("expected a cached hop, got invalid"),
        }
    }

    /// A path is APPROXIMATE when ANY hop is sparse (the path-level union),
    /// and a fully-Tracked path carries no caveat. Nothing is refused: sparse
    /// pools are admitted, their solve results merely carry the signal
    /// (ADR-037's hooked-pool precedent, minus the exclusion).
    #[test]
    fn sparse_hop_marks_the_whole_path_approximate() {
        let mut core = BotState::new();
        let a = register_v3(&mut core, [0xe1u8; 20]);
        let b = register_v3(&mut core, [0xe2u8; 20]);
        let sparse = register_v3_with(&mut core, [0xe3u8; 20], PoolTickCoverage::Sparse);
        let cache = HopProjectionCache::new();

        let mut exact = ResolvedMixedPath::default();
        assert!(
            resolve_hops(
                &core,
                &[ref_v3(a), ref_v3(b)],
                &mut exact,
                &cache,
                None,
                true
            )
            .is_empty(),
            "two Tracked hops project"
        );
        assert!(
            exact.caveats.is_empty(),
            "a fully-Tracked path carries no caveat"
        );

        let mut approximate = ResolvedMixedPath::default();
        assert!(
            resolve_hops(
                &core,
                &[ref_v3(a), ref_v3(sparse)],
                &mut approximate,
                &cache,
                None,
                true
            )
            .is_empty(),
            "the sparse hop still projects — sparse pools are ADMITTED"
        );
        assert!(
            approximate.caveats.contains(Caveats::SPARSE_COVERAGE),
            "one Sparse hop makes the whole path approximate"
        );
    }

    /// A V4 hop's coverage participates in the same union: the flag follows the
    /// POOL's registration fact, not the settlement host (a `PoolManager`-hosted
    /// pool carries its own `coverage`, exactly as a V3 pool does).
    #[test]
    fn sparse_v4_hop_marks_the_path_approximate_too() {
        let mut core = BotState::new();
        let tracked_v4 = register_v4_at(&mut core, U256::from(1u64) << 96);
        let sparse_v4 = register_v4_with(
            &mut core,
            U256::from(1u64) << 96,
            PoolTickCoverage::Sparse,
            [0xc5u8; 32],
        );
        let cache = HopProjectionCache::new();

        let mut exact = ResolvedMixedPath::default();
        assert!(
            resolve_hops(
                &core,
                &[ref_v4(tracked_v4), ref_v4(tracked_v4)],
                &mut exact,
                &cache,
                None,
                true
            )
            .is_empty(),
            "tracked V4 hops project"
        );
        assert!(exact.caveats.is_empty());

        let mut approximate = ResolvedMixedPath::default();
        assert!(
            resolve_hops(
                &core,
                &[ref_v4(tracked_v4), ref_v4(sparse_v4)],
                &mut approximate,
                &cache,
                None,
                true
            )
            .is_empty(),
            "a sparse V4 hop projects"
        );
        assert!(
            approximate.caveats.contains(Caveats::SPARSE_COVERAGE),
            "a PoolManager-hosted sparse pool approximates the path"
        );
    }

    /// ADR-040: a quarantined pool is INVISIBLE to solve resolution.
    /// The gate sits BEFORE the projection memo read, so a cached valid hop can
    /// never serve a quarantined pool, and the quarantine + release transitions
    /// bump the pool's `state_nonce` so in-flight candidates (solver nonce
    /// snapshots) drop at the sim seam. Release restores projection even with
    /// the memo holding a stale entry.
    #[test]
    fn quarantine_pool_blocks_resolution_until_released() {
        let mut core = BotState::new();
        let p = register_v3(&mut core, [0xc3u8; 20]);
        let q = register_v3(&mut core, [0xd4u8; 20]);
        let refs = [ref_v3(p), ref_v3(q)];
        let cache = HopProjectionCache::new();

        let mut r = ResolvedMixedPath::default();
        assert!(
            resolve_hops(&core, &refs, &mut r, &cache, None, true).is_empty(),
            "baseline: both pools project"
        );
        assert!(r.valid);

        // Quarantine P: the hop deficit names P with the quarantine reason,
        // the path is invalid, and the transition dirtied P's nonce.
        let nonce_before = core.pool_state_nonce(p);
        assert_eq!(core.quarantined_pool_count(), 0);
        assert!(core.quarantine_pool(p), "first quarantine transitions");
        assert!(core.is_pool_quarantined(p));
        assert_eq!(core.quarantined_pool_count(), 1);
        assert_ne!(
            core.pool_state_nonce(p),
            nonce_before,
            "quarantine dirties the pool (cached hops + in-flight candidates invalidated)"
        );

        let mut r2 = ResolvedMixedPath::default();
        let deficits = resolve_hops(&core, &[ref_v3(p), ref_v3(q)], &mut r2, &cache, None, true);
        assert!(!r2.valid, "path with a quarantined hop is invalid");
        assert_eq!(
            deficits,
            vec![HopDeficit {
                hop_type: HopType::V3,
                pool_key: p,
                reason: MissingHopReason::Quarantined,
            }],
            "exactly the quarantined pool is responsible"
        );
        // Idempotence: re-quarantining is a no-op.
        assert!(!core.quarantine_pool(p), "second quarantine is a no-op");
        assert_eq!(core.quarantined_pool_count(), 1);

        // Release restores projection even with memo entries stale from before.
        assert!(core.release_pool(p));
        assert!(!core.is_pool_quarantined(p));
        assert_eq!(core.quarantined_pool_count(), 0);
        assert!(!core.release_pool(p), "second release is a no-op");
        let mut r3 = ResolvedMixedPath::default();
        assert!(
            resolve_hops(&core, &refs, &mut r3, &cache, None, true).is_empty(),
            "released pool projects again"
        );
        assert!(r3.valid);

        // Unknown pool ids are rejected loudly by the seam.
        assert!(!core.quarantine_pool(999_999), "unknown pool id");
    }

    /// Hop-projection memoization invariant: a liquidity event on one pool
    /// re-projects (rebuilds the profile for) ONLY that pool; every sibling
    /// pool's cached profile `Arc` is reused untouched. The nonce comparison is
    /// the invalidation, so nothing outside the modified pool is invalidated.
    #[test]
    fn memoization_reprojects_only_the_modified_pool() {
        let mut core = BotState::new();
        let p = register_v3(&mut core, [0xa1u8; 20]);
        let q = register_v3(&mut core, [0xb2u8; 20]);
        let refs = [ref_v3(p), ref_v3(q)];
        let cache = HopProjectionCache::new();

        // 1) First resolve: both pools project (their profile Arcs are built + cached).
        let mut r1 = ResolvedMixedPath::default();
        let mut pc = 0u64;
        assert!(
            resolve_hops(&core, &refs, &mut r1, &cache, Some(&mut pc), true).is_empty(),
            "both pools project"
        );
        assert_eq!(pc, 2, "first resolve projects both pools");
        let p0 = profile_ptr(&cache, &(HopType::V3, p, true));
        let q0 = profile_ptr(&cache, &(HopType::V3, q, true));
        let p_cross0 = crossing_ptr(&cache, &(HopType::V3, p, true));
        let q_cross0 = crossing_ptr(&cache, &(HopType::V3, q, true));

        // 2) Re-resolve with no state change: both are cache hits - no re-projection,
        // both profile Arcs are the same allocations (reused, not rebuilt).
        let mut r2 = ResolvedMixedPath::default();
        let mut pc2 = 0u64;
        assert_eq!(
            resolve_hops(&core, &refs, &mut r2, &cache, Some(&mut pc2), true),
            [] as [HopDeficit; 0]
        );
        assert_eq!(pc2, 0, "unchanged pools are cache hits (no re-projection)");
        assert_eq!(
            profile_ptr(&cache, &(HopType::V3, p, true)),
            p0,
            "P profile Arc reused"
        );
        assert_eq!(
            profile_ptr(&cache, &(HopType::V3, q, true)),
            q0,
            "Q profile Arc reused"
        );
        assert_eq!(
            crossing_ptr(&cache, &(HopType::V3, p, true)),
            p_cross0,
            "P crossing-table Arc reused"
        );
        assert_eq!(
            crossing_ptr(&cache, &(HopType::V3, q, true)),
            q_cross0,
            "Q crossing-table Arc reused"
        );

        // 3) A real Mint/Burn on P ([low, high] straddling the current tick) changes
        // P's tick_data + active liquidity, bumping ONLY P's state_nonce.
        let p_nonce_before = core.pool_state_nonce(p);
        let q_nonce_before = core.pool_state_nonce(q);
        core.apply_liquidity_update_by_pool_id(p, -120, 120, 1_000_000, 43)
            .expect("mint applied to P (pool_id path, no buffering)");
        assert_ne!(
            core.pool_state_nonce(p),
            p_nonce_before,
            "mint bumps P's state_nonce"
        );
        assert_eq!(
            core.pool_state_nonce(q),
            q_nonce_before,
            "sibling Q's nonce is untouched"
        );

        // 4) Re-resolve: only P is stale (nonce mismatch) so only P re-projects.
        // P's profile Arc is a fresh allocation; Q's is the SAME allocation.
        let mut r3 = ResolvedMixedPath::default();
        let mut pc3 = 0u64;
        assert_eq!(
            resolve_hops(&core, &refs, &mut r3, &cache, Some(&mut pc3), true),
            [] as [HopDeficit; 0]
        );
        assert_eq!(pc3, 1, "only the minted pool re-projects; Q is a cache hit");
        assert_ne!(
            profile_ptr(&cache, &(HopType::V3, p, true)),
            p0,
            "P's profile was rebuilt (new Arc allocation)"
        );
        assert_ne!(
            crossing_ptr(&cache, &(HopType::V3, p, true)),
            p_cross0,
            "P's crossing table was rebuilt (new Arc allocation)"
        );
        assert_eq!(
            profile_ptr(&cache, &(HopType::V3, q, true)),
            q0,
            "Q's cached profile Arc is untouched (nothing outside the modified range invalidates)"
        );
        assert_eq!(
            crossing_ptr(&cache, &(HopType::V3, q, true)),
            q_cross0,
            "Q's cached crossing-table Arc is untouched"
        );
    }

    // ---------------------------------------------------------------
    // Winner-promotion parity gates: the fused-epoch memo
    // must change build COST only — solver intake is byte-exact for
    // all-concentrated-liquidity (V3+V4) and mixed (V2+concentrated liquidity) paths with memo on or off.
    // ---------------------------------------------------------------

    /// Register a V3 pool whose sqrt price is 0.9 (2^96 scaled): token1 is
    /// cheap here, so a zfo=true swap into the 1.0-priced V4 hop profits.
    fn register_v3_at(core: &mut BotState, addr: [u8; 20], sqrt_price_x96: U256) -> u64 {
        let mut t = HashMap::new();
        t.insert(
            6_000,
            TickInfo {
                liquidity_gross: U128::from(20_000_u128),
                liquidity_net: 10_000_i128,
                block: 0,
            },
        );
        t.insert(
            -6_000,
            TickInfo {
                liquidity_gross: U128::from(16_000_u128),
                liquidity_net: -8_000_i128,
                block: 0,
            },
        );
        core.register_v3_pool(&RegisterV3PoolParams {
            address: Address::from(addr),
            token0: Address::from([0x30u8; 20]),
            token1: Address::from([0x31u8; 20]),
            fee: 3000,
            tick_spacing: 60,
            factory: Address::ZERO,
            sqrt_price_x96,
            liquidity: 10_000_000_000_000_000,
            tick: 0,
            tick_data: t,
            update_block: 42,
            tick_data_block: None,
            coverage: PoolTickCoverage::Tracked,
            fetcher: None,
            ..Default::default()
        })
        .expect("v3 registration")
    }

    /// Register a hookless V4 pool at 1.0 (2^96 scaled) with the same wide
    /// tick spread as the V3 fixture.
    fn register_v4_at(core: &mut BotState, sqrt_price_x96: U256) -> u64 {
        register_v4_with(
            core,
            sqrt_price_x96,
            PoolTickCoverage::Tracked,
            [0xc4u8; 32],
        )
    }

    fn register_v4_with(
        core: &mut BotState,
        sqrt_price_x96: U256,
        coverage: PoolTickCoverage,
        pool_id: [u8; 32],
    ) -> u64 {
        let mut t = HashMap::new();
        t.insert(
            6_000,
            TickInfo {
                liquidity_gross: U128::from(20_000_u128),
                liquidity_net: 10_000_i128,
                block: 0,
            },
        );
        t.insert(
            -6_000,
            TickInfo {
                liquidity_gross: U128::from(16_000_u128),
                liquidity_net: -8_000_i128,
                block: 0,
            },
        );
        core.register_v4_pool(&RegisterV4PoolParams {
            pool_manager: Address::from([0x44u8; 20]),
            pool_id,
            pool_key: V4PoolKey {
                currency0: Address::from([0x30u8; 20]),
                currency1: Address::from([0x31u8; 20]),
                fee: 500,
                tick_spacing: 10,
                hooks: Address::ZERO,
            },
            state_view: Address::ZERO,
            protocol_fee: 0,
            sqrt_price_x96,
            liquidity: 10_000_000_000_000_000,
            tick: 0,
            tick_data: t,
            update_block: 42,
            tick_data_block: None,
            coverage,
            fetcher: None,
            known_bitmap_words: Vec::new(),
        })
        .expect("v4 registration")
    }

    /// Register a V2 pool whose price is skewed vs the concentrated liquidity fixtures:
    /// 1200 token0 : 1000 token1 makes token1 expensive on V2, so
    /// V4(zfo=true, t0->t1) -> V2 sells the bought token1 at a premium.
    fn register_v2_skew(core: &mut BotState) -> u64 {
        core.register_v2_pool(&RegisterV2PoolParams {
            address: Address::from([0x11u8; 20]),
            token0: Address::from([0x30u8; 20]),
            token1: Address::from([0x31u8; 20]),
            reserve0: U112::from(1_200_u64),
            reserve1: U112::from(1_000_u64),
            fee_token0: fee_ratio(997, 1000),
            fee_token1: fee_ratio(997, 1000),
            factory: Address::from([0x33u8; 20]),
            deployer: Address::from([0x33u8; 20]),
            init_hash: alloy::primitives::B256::ZERO,
            update_block: 0,
            variant: degenbot_uniswap::dex_identity::DexVariant::UniswapV2,
            stable_swap: false,
        })
        .expect("v2 registration")
    }

    fn v3_ref(pool_key: u64, zero_for_one: bool) -> MixedPoolRef {
        MixedPoolRef {
            hop_type: HopType::V3,
            pool_key,
            zero_for_one,
        }
    }

    fn v4_ref(pool_key: u64, zero_for_one: bool) -> MixedPoolRef {
        MixedPoolRef {
            hop_type: HopType::V4,
            pool_key,
            zero_for_one,
        }
    }

    fn v2_ref(pool_key: u64) -> MixedPoolRef {
        MixedPoolRef {
            hop_type: HopType::V2,
            pool_key,
            zero_for_one: false,
        }
    }

    /// (`gross_input`, output) of every crossing entry — the load-bearing
    /// data of the candidate tables; byte-equal iff identically derived.
    fn crossing_pairs(r: &ResolvedMixedPath) -> Vec<(U256, U256)> {
        r.hops
            .iter()
            .filter_map(ResolvedHop::as_crossing_table)
            .flat_map(|t| t.iter())
            .map(|c| (c.crossing_gross_input, c.crossing_output))
            .collect()
    }

    /// The all-concentrated-liquidity intake: resolve -> prepared hops -> the forwarding all-concentrated-liquidity
    /// convenience (`solve_concentrated_liquidity_piecewise`, which builds views and calls the one
    /// solve body).
    fn all_concentrated_liquidity_solve(
        r: &ResolvedMixedPath,
    ) -> Option<degenbot_pools::solve::WalkSolution> {
        // The projection's derivation value rides each concentrated liquidity hop and IS the
        // intake's shape: clone the hop (three `Arc` bumps) as the caller side
        // of callers that own prepared hops.
        let prepared: Vec<_> = r
            .hops
            .iter()
            .filter_map(ResolvedHop::as_prepared_concentrated_liquidity_hop)
            .cloned()
            .collect();
        degenbot_pools::solve_concentrated_liquidity_piecewise(
            &prepared,
            None,
            None,
            &degenbot_pools::SolveRuntimeConfig::default(),
            None,
        )
        .result
    }

    /// The mixed intake: resolve -> one borrowed hop view -> `solve_piecewise`.
    fn mixed_solve(r: &ResolvedMixedPath) -> Option<degenbot_pools::solve::WalkSolution> {
        // One borrowed view per position: V2 borrows the resolved state; concentrated liquidity
        // borrows the projection's prepared value (sequence + `Arc` tables).
        let mut hops: Vec<degenbot_pools::MixedHopView<'_>> = Vec::with_capacity(r.hops.len());
        for h in &r.hops {
            match h {
                ResolvedHop::V2 { state } => {
                    hops.push(degenbot_pools::MixedHopView::V2(state));
                }
                ResolvedHop::V3 { prepared } | ResolvedHop::V4 { prepared } => {
                    hops.push(degenbot_pools::MixedHopView::ConcentratedLiquidity(
                        prepared,
                    ));
                }
                _ => return None,
            }
        }
        degenbot_pools::solve_piecewise(
            &hops,
            None,
            None,
            &degenbot_pools::SolveRuntimeConfig::default(),
            None,
        )
        .result
    }

    /// Memo ON vs OFF parity on an all-concentrated-liquidity (V3 -> V4) two-hop path: solving
    /// through cache hits or freshly built tables differs in build cost only —
    /// the crossing tables and the solved result are byte-identical.
    #[test]
    fn memo_off_all_concentrated_liquidity_solve_is_byte_exact_v3_v4() {
        let mut core = BotState::new();
        // V3 at 0.9 vs V4 at 1.0: buy token1 cheap (0.9) and sell at 1.0.
        let a = register_v3_at(
            &mut core,
            [0xa1u8; 20],
            U256::from(71_305_346_262_837_903_834_189_555_302u128),
        );
        let b = register_v4_at(&mut core, U256::from(1u128) << 96);
        let refs = [v3_ref(a, true), v4_ref(b, false)];

        // Memo ON: prime, then re-resolve from the memo.
        let cache = HopProjectionCache::new();
        let mut r1 = ResolvedMixedPath::default();
        let mut pc = 0u64;
        assert_eq!(
            resolve_hops(&core, &refs, &mut r1, &cache, Some(&mut pc), true),
            [] as [HopDeficit; 0]
        );
        assert_eq!(pc, 2, "first resolve projects both hops");
        let mut r2 = ResolvedMixedPath::default();
        let mut pc2 = 0u64;
        assert_eq!(
            resolve_hops(&core, &refs, &mut r2, &cache, Some(&mut pc2), true),
            [] as [HopDeficit; 0]
        );
        assert_eq!(pc2, 0, "second resolve is served from the memo");

        // Memo OFF: projections run again; entries must be byte-equal.
        let cache_off = HopProjectionCache::new();
        let mut r3 = ResolvedMixedPath::default();
        let mut pc3 = 0u64;
        assert_eq!(
            resolve_hops(&core, &refs, &mut r3, &cache_off, Some(&mut pc3), false),
            [] as [HopDeficit; 0]
        );
        assert_eq!(pc3, 2, "memo-off projects both hops");
        assert_eq!(
            crossing_pairs(&r2),
            crossing_pairs(&r3),
            "memo ON vs OFF derive identical crossing tables"
        );

        let on = all_concentrated_liquidity_solve(&r2);
        let off = all_concentrated_liquidity_solve(&r3);
        assert!(
            on.is_some(),
            "fixture must be profitable for all-concentrated-liquidity solve"
        );
        assert_eq!(
            on, off,
            "memo ON/OFF solves are byte-equal on the all-concentrated-liquidity intake"
        );
    }

    /// Path arity is layered: a single-hop input projects nothing at
    /// resolution, so no shorter-than-two path ever reaches a solve surface
    /// through this intake — and the intake's unified contract refuses one
    /// regardless.
    #[test]
    fn all_concentrated_liquidity_solve_refuses_a_single_hop_path() {
        let mut core = BotState::new();
        let a = register_v3_at(
            &mut core,
            [0xa1u8; 20],
            U256::from(71_305_346_262_837_903_834_189_555_302u128),
        );
        let refs = [v3_ref(a, true)];
        let cache = HopProjectionCache::new();
        let mut r = ResolvedMixedPath::default();
        let mut pc = 0u64;
        assert_eq!(
            super::resolve_hops(&core, &refs, &mut r, &cache, Some(&mut pc), true),
            Err(ResolveHopsError::TooFewHops { hops: 1 }),
            "a single hop is refused as arity error, not an empty deficit list"
        );
        assert_eq!(pc, 0, "a single hop is not a projectable path");
        assert!(!r.valid, "arity refusal leaves the resolved path invalid");
        assert!(
            all_concentrated_liquidity_solve(&r).is_none(),
            "single-hop inputs never solve"
        );
    }

    /// Memo ON vs OFF parity on a mixed V2 + V4 path (V4 zfo=true buys
    /// token1 at 1.0; V2 sells it at its 1.2 token0 premium).
    #[test]
    fn memo_off_mixed_v2_concentrated_liquidity_solve_is_byte_exact() {
        let mut core = BotState::new();
        let b = register_v4_at(&mut core, U256::from(1u128) << 96);
        let w = register_v2_skew(&mut core);
        let refs = [v4_ref(b, true), v2_ref(w)];

        let cache = HopProjectionCache::new();
        let mut r1 = ResolvedMixedPath::default();
        let mut pc = 0u64;
        assert_eq!(
            resolve_hops(&core, &refs, &mut r1, &cache, Some(&mut pc), true),
            [] as [HopDeficit; 0]
        );
        assert_eq!(pc, 2, "first resolve projects both hops");
        let mut r2 = ResolvedMixedPath::default();
        let mut pc2 = 0u64;
        assert_eq!(
            resolve_hops(&core, &refs, &mut r2, &cache, Some(&mut pc2), true),
            [] as [HopDeficit; 0]
        );
        assert_eq!(pc2, 0, "second resolve is served from the memo");

        let cache_off = HopProjectionCache::new();
        let mut r3 = ResolvedMixedPath::default();
        let mut pc3 = 0u64;
        assert_eq!(
            resolve_hops(&core, &refs, &mut r3, &cache_off, Some(&mut pc3), false),
            [] as [HopDeficit; 0]
        );
        assert_eq!(pc3, 2, "memo-off projects both hops");
        assert_eq!(crossing_pairs(&r2), crossing_pairs(&r3));

        let on = mixed_solve(&r2);
        let off = mixed_solve(&r3);
        assert!(on.is_some(), "fixture must be profitable for mixed solve");
        assert_eq!(
            on, off,
            "memo ON/OFF solves are byte-equal on the mixed intake"
        );
    }

    /// Chunked-parallel regression (`resolve_chunk_parity` CI flake): N threads
    /// concurrently missing the SAME key must single-flight — exactly one
    /// projection walk, every requester receiving the identical published
    /// entry. The engine-level A/B pins this via `hop_projection_count`; this
    /// unit test pins the cache primitive directly, deterministically.
    #[test]
    fn concurrent_same_key_misses_single_flight() {
        const THREADS: usize = 8;
        let cache = HopProjectionCache::new();
        let walks = std::sync::atomic::AtomicUsize::new(0);
        let walked_flags = std::sync::atomic::AtomicUsize::new(0);
        let start = Arc::new(std::sync::Barrier::new(THREADS));

        std::thread::scope(|scope| {
            let cache_ref = &cache;
            let walks_ref = &walks;
            let flags_ref = &walked_flags;
            for _ in 0..THREADS {
                let start = start.clone();
                scope.spawn(move || {
                    start.wait();
                    let (_, walked) =
                        cache_ref.get_or_project((HopType::V3, 0x0bad_c0de, true), 42, || {
                            walks_ref.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            // Deterministic overlap: hold the one flight owner
                            // until every other requester is parked on the
                            // key's condvar, instead of sleeping a fixed window.
                            cache_ref
                                .wait_for_waiters((HopType::V3, 0x0bad_c0de, true), THREADS - 1);
                            Ok((
                                ResolvedHop::V2 {
                                    state: degenbot_math::v2::IntHopState::new(
                                        U256::from(1_000u64),
                                        U256::from(1_000u64),
                                        997,
                                        1_000,
                                    ),
                                },
                                42u64,
                            ))
                        });
                    if walked {
                        flags_ref.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    }
                });
            }
        });

        assert_eq!(
            walks.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "exactly one walk may run for concurrently-missed key"
        );
        assert_eq!(
            walked_flags.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "only the flight owner reports walked=true; waiters replay"
        );

        // A post-publish call at the same nonce must be a pure cache hit —
        // the compute closure is never invoked (unreachable panics if it is).
        let (_, repeated) = cache.get_or_project((HopType::V3, 0x0bad_c0de, true), 42, || {
            panic!("entry exists at nonce 42; must not re-project")
        });
        assert!(!repeated, "repeat resolve at same nonce is a memo hit");

        // Stale-detection path (waiter re-projection): an advanced nonce
        // invalidates the published entry and re-projects (last-writer-wins),
        // then that nonce becomes a hit — the loop must terminate, not
        // livelock between the two nonces.
        walks.store(0, std::sync::atomic::Ordering::SeqCst);
        let (projection43, walked43) =
            cache.get_or_project((HopType::V3, 0x0bad_c0de, true), 43, || {
                Ok((
                    ResolvedHop::V2 {
                        state: degenbot_math::v2::IntHopState::new(
                            U256::from(2_000u64),
                            U256::from(2_000u64),
                            997,
                            1_000,
                        ),
                    },
                    43u64,
                ))
            });
        assert!(walked43, "advanced nonce must re-project");
        assert_eq!(projection43.expect("nonce-43 projection").1, 43);
        let (_, repeated43) = cache.get_or_project((HopType::V3, 0x0bad_c0de, true), 43, || {
            panic!("nonce-43 entry now cached; must not re-project")
        });
        assert!(!repeated43, "nonce-43 entry serves subsequent resolves");
    }
}
