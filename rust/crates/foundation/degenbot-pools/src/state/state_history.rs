//! Reorg journal — delta-based rollback for pool state.
//!
//! Each pool carries a bounded deque of per-block deltas storing the **prior**
//! values of modified state fields. On forward progress, the current mutable
//! state is updated and the "before" values are stashed in the journal.
//! On reorg, journal entries are popped and their prior values restored into
//! the current state.
//!
//! Swap calculations and the hot path **never touch the journal** — they
//! always read the current mutable fields. Zero penalty.
//!
//! V2 is the degenerate case where the delta = full state (two reserves).
//! V3 stores only modified tick priors (typically 0–4 entries per block)
//! plus scalar fields, vastly outperforming full-tick-map cloning.

use std::collections::VecDeque;

use alloy::primitives::{aliases::U112, U256};

// ---------------------------------------------------------------------------
// BlockDelta trait
// ---------------------------------------------------------------------------

/// A per-block delta entry that can be stored in a `ReorgJournal`.
///
/// Implementors carry the "before" values needed to reverse-apply
/// a block's state change during reorg rollback.
pub trait BlockDelta {
    /// The block number this delta was recorded at.
    fn block(&self) -> u64;

    /// Coalesce this delta with the immediately-previous same-block delta
    /// (`previous` was pushed first → it is the EARLIER event in the block).
    ///
    /// Called from `push_delta` when a new delta shares the newest delta's
    /// block, *before* the previous delta is popped. The default impl is a
    /// no-op: the new delta wholesale-replaces the previous. That is correct
    /// for **full-state** delta stores (V2), whose restore reads the
    /// *surviving* delta's `*_after` (the delta below the target), so
    /// collapsing to one entry per block loses nothing.
    ///
    /// **Partial**-delta stores (V3/V4) must override: each delta carries
    /// only its own "before" priors, so a wholesale replace discards the
    /// earliest same-block delta's priors — on `restore_before_block(B)` the
    /// single popped block-B delta then returns post-first-Swap scalars
    /// instead of the true pre-block state. The override merges the
    /// previous delta's earliest pre-block priors into `self` so they
    /// survive the single-delta-per-block invariant.
    fn coalesce_with_previous(&mut self, _previous: &Self) {}
}

/// Full-state delta — the landed-at restore transcript (ADR-014 D3b).
///
/// A **full-state** delta carries its own post-update `*_after` values, so
/// `restore_before_block` reads the *surviving* delta's `*_after` (the delta
/// below the target) and returns it as the landed-at state. This is the
/// V2 + balance-vector (Curve / Balancer weighted / stable) restore algorithm
/// — they share one byte-identical implementation via the generic
/// `impl<D: FullStateDelta> ReorgJournal<D>::restore_before_block`.
///
/// `type RestoreState` is the per-delta post-update projection
/// (`*_after` values + the block number) the generic restore returns on a
/// no-op or landed pop; `landed()` produces it from a delta.
///
/// `V3BlockDelta` deliberately does NOT implement this trait: its restore is
/// a genuinely different algorithm — it pops and *accumulates* `scalar_priors`
/// and tick priors across the rolled-back range, returning a `V3RestoreResult`
/// (the `Err` arm is the empty-journal refusal; there is no single landed
/// delta), so it correctly resists the generic collapse and keeps its own
/// `impl ReorgJournal<V3BlockDelta>`.
pub trait FullStateDelta: BlockDelta {
    /// The post-update state projection this delta carries (its `*_after`
    /// values + the block number), returned by the generic `restore_before_block`.
    type RestoreState;
    /// The landed-at state — the `*_after` values of this delta bundled with
    /// its block number. Called from the generic restore on the no-op path
    /// (current newest when newest < target) and the landed-pop path (the
    /// surviving delta below the target).
    fn landed(&self) -> Self::RestoreState;
}

// ---------------------------------------------------------------------------
// Journal errors (landed-at semantics)
// ---------------------------------------------------------------------------

/// Error from a reorg journal restore/discard operation.
///
/// Represents the two "past the registration" conditions that a landed-at
/// journal surfaces as recoverable errors (mapped to Python `ValueError` by
/// the `PyO3` layer, and to `NoPoolStateAvailable` by the pool companion):
///
/// - `NoStatePriorToBlock`: a restore asked for state the journal cannot
///   rewind to. Which targets those are is family-dependent: a
///   **genesis-anchored** journal (V2, Curve, Balancer, Aerodrome) refuses a
///   target at or before its earliest surviving delta, while an **anchorless**
///   V3/V4 journal refuses only an EMPTY one — a first delta at the target
///   pops back to registration state.
/// - `NoStateAtOrAfterBlock`: a discard asked to remove every known state, i.e.
///   the target is past the newest delta.
///
/// These are values, not `assert!` panics, so callers can map
/// them to Python exceptions without catching a panic.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JournalError {
    /// No pool state is known prior to the target block: a genesis-anchored
    /// journal reports it for a target at or before its earliest surviving
    /// delta, an anchorless V3/V4 journal only for an empty one. Maps to
    /// Python `NoPoolStateAvailable` (a `ValueError` subclass).
    NoStatePriorToBlock { block: u64 },
    /// `discard_before_block` would remove every known state — the target is
    /// past the newest delta. Maps to Python `NoPoolStateAvailable`.
    NoStateAtOrAfterBlock { block: u64 },
}

// ---------------------------------------------------------------------------
// V2 delta types
// ---------------------------------------------------------------------------

/// Per-block delta for a V2 pool.
///
/// Carries the full transition at this block: the reserves **before** the
/// update (the pre-transition snapshot, equal to the previous delta's `after`)
/// and the reserves **after** the update (the *landed-at* state for this
/// block — the value [`ReorgJournal::restore_before_block`] returns when it
/// lands here).
///
/// The journal's first delta is the **genesis** delta, pushed at registration:
/// its `before` == `after` == the registration reserves, at
/// `block = update_block`. The genesis anchor is what makes "restore to the
/// registration state" expressible — a `before`-only journal cannot represent
/// the current state or the landed-at registration point.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct V2BlockDelta {
    /// Block number of this delta.
    pub block: u64,
    /// Reserve of token0 *before* this block's update (on-chain `uint112`).
    /// Redundant with the preceding delta's `reserve0_after`, retained for a
    /// self-describing transition record.
    pub reserve0_before: alloy::primitives::aliases::U112,
    /// Reserve of token1 *before* this block's update (on-chain `uint112`).
    /// Redundant with the preceding delta's `reserve1_after`, retained for a
    /// self-describing transition record.
    pub reserve1_before: alloy::primitives::aliases::U112,
    /// Reserve of token0 *after* this block's update — the landed-at state for
    /// this block, returned by `restore_before_block` when it lands here
    /// (on-chain `uint112`).
    pub reserve0_after: alloy::primitives::aliases::U112,
    /// Reserve of token1 *after* this block's update — the landed-at state for
    /// this block, returned by `restore_before_block` when it lands here
    /// (on-chain `uint112`).
    pub reserve1_after: alloy::primitives::aliases::U112,
}

impl BlockDelta for V2BlockDelta {
    fn block(&self) -> u64 {
        self.block
    }
}

// ---------------------------------------------------------------------------
// Balances delta (ADR-014 D3a — unified balance-vector delta)
// ---------------------------------------------------------------------------

/// Per-block full-state delta for the balance-vector family (Curve, Balancer
/// weighted, Balancer stable). ADR-014 D3a: the three former family-specific
/// deltas were byte-identical `{ block, balances_before, balances_after }`
/// full-state deltas with the default no-op coalesce; one `BalancesBlockDelta`
/// now backs all three.
///
/// `balances_after` is the landed-at state `restore_before_block` returns when
/// it lands on this delta; `balances_before` is retained for a self-describing
/// transition record (redundant with the preceding delta's `after`, matches
/// `V2BlockDelta`'s `*_before` fields).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BalancesBlockDelta {
    /// Block number of this delta.
    pub block: u64,
    /// Balances *before* this block's update.
    pub balances_before: Vec<alloy::primitives::U256>,
    /// Balances *after* this block's update — the landed-at state for this
    /// block, returned by `restore_before_block` when it lands here.
    pub balances_after: Vec<alloy::primitives::U256>,
}

impl BlockDelta for BalancesBlockDelta {
    fn block(&self) -> u64 {
        self.block
    }

    // Full-state delta (balances_before/after, mirroring V2); the default
    // no-op coalesce is correct — `restore_before_block` reads the surviving
    // delta's `balances_after`, so collapsing to one entry per block loses
    // nothing (same reasoning as `V2BlockDelta`).
}

// ---------------------------------------------------------------------------
// V3 delta types
// ---------------------------------------------------------------------------

/// "Before" values for the slot0 head scalars (`sqrt_price_x96`, `liquidity`, `tick`)
/// captured at the moment a block's update was applied. Used for reorg rollback
/// to restore the pre-update scalar state.
///
/// `Option<ScalarPriors>` in [`V3BlockDelta`] is `None` for tick-only events
/// (Mint/Burn V3, `ModifyLiquidity` V4) — those don't change the slot0 head
/// scalars, so the journal carries no scalar priors for them and
/// `restore_before_block` skips the scalar write-back (the current scalars are
/// already correct). See `docs/adr/ADR-004-cl-tickmap-typed-boundary.md`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScalarPriors {
    /// Sqrt price X96 *before* this block's update.
    pub sqrt_price_x96_before: alloy::primitives::U256,
    /// Active liquidity *before* this block's update.
    pub liquidity_before: u128,
    /// Current tick *before* this block's update.
    pub tick_before: i32,
}

/// Per-block delta for a V3 pool.
///
/// Stores scalar priors ([`Option<ScalarPriors>`]) **before** this block's
/// update — `None` for tick-only events (Mint/Burn V3, `ModifyLiquidity` V4) —
/// plus per-tick priors for any ticks that were modified.
///
/// V3 tick modifications are typically 0–4 per block (at the crossing
/// boundary ticks during swaps). Only modified ticks are stored — the
/// rest of the tick map is untouched during rollback.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct V3BlockDelta {
    /// Block number of this delta.
    pub block: u64,
    /// Slot0 scalar priors (`sqrt_price_x96`, `liquidity`, `tick`) **before**
    /// this block's update; `None` for tick-only events (the slot0 head wasn't
    /// touched). See `docs/adr/ADR-004-cl-tickmap-typed-boundary.md`.
    pub scalar_priors: Option<ScalarPriors>,
    /// The `update_block` (**price** clock) value *before* this delta's event,
    /// so a reorg restore rewinds the price clock to its exact pre-target
    /// value. `Some` when this delta advanced the price clock (a Swap, or an
    /// in-range post-seed liquidity event); `None` when it did not (a tick-,
    /// only event that left the slot0 head untouched). Oldest-wins on
    /// same-block coalesce (two-stamp pool state).
    pub update_block_before: Option<u64>,
    /// The `tick_data_block` (**liquidity** clock) value *before* this delta's
    /// event. Same semantics as [`Self::update_block_before`] for the tick-map
    /// clock (two-stamp pool state).
    pub tick_data_block_before: Option<u64>,
    /// Per-tick priors for ticks modified during this block.
    /// Each entry is `(tick_index, TickBefore)` storing the tick's **full**
    /// prior row (`liquidity_gross`, `liquidity_net`, `block`) *before* the
    /// modification.
    pub tick_priors: Vec<(i32, TickBefore)>,
}

impl BlockDelta for V3BlockDelta {
    fn block(&self) -> u64 {
        self.block
    }

    /// Merge the previous same-block delta's priors into `self`.
    ///
    /// `previous` is the EARLIER event (pushed first); `self` is the newer.
    /// Both are partial deltas carrying only their own "before" priors. The
    /// coalesced delta must carry the **earliest** pre-block priors so that
    /// `restore_before_block(B)` (which pops the single block-B delta)
    /// returns the true pre-block state, not post-first-Swap.
    ///
    /// - `scalar_priors`: the earliest `Some` wins. `previous` is earlier,
    ///   so if it recorded a scalar change (`Some`), its priors ARE the
    ///   pre-block scalar state and override `self`'s. If `previous` was
    ///   tick-only (`None`), `self`'s priors (the earliest scalar change so
    ///   far) stand. If both are `None` (all tick-only), stays `None`.
    /// - `tick_priors`: accumulate, **oldest-wins** de-dupe. `previous`'s
    ///   prior for a tick is the pre-block tick state (the value before the
    ///   earliest same-block mutation); `self`'s is a mid-block value. So
    ///   for a tick modified by both, `previous` wins — overwrite `self`'s
    ///   entry with `previous`'s. Ticks only in one delta are kept as-is.
    fn coalesce_with_previous(&mut self, previous: &Self) {
        // scalar_priors: earliest Some wins (previous if it has Some).
        if previous.scalar_priors.is_some() {
            self.scalar_priors = previous.scalar_priors;
        }

        // Clock priors: earliest Some wins (previous is older → its before-
        // value is the pre-block clock state; two-stamp rule).
        if previous.update_block_before.is_some() {
            self.update_block_before = previous.update_block_before;
        }
        if previous.tick_data_block_before.is_some() {
            self.tick_data_block_before = previous.tick_data_block_before;
        }

        // tick_priors: oldest-wins dedupe. Index self by tick, then overwrite
        // with previous's priors (previous is older → its prior is pre-block).
        let mut merged: std::collections::HashMap<i32, TickBefore> =
            std::collections::HashMap::with_capacity(
                self.tick_priors.len() + previous.tick_priors.len(),
            );
        for (tick, info) in &self.tick_priors {
            merged.insert(*tick, info.clone());
        }
        for (tick, info) in &previous.tick_priors {
            // previous (older) overwrites self for duplicate ticks.
            merged.insert(*tick, info.clone());
        }
        self.tick_priors = merged.into_iter().collect();
    }
}

/// The full prior row of a single tick that was modified during a block.
///
/// On reorg, these values are reverse-applied to the current `tick_data` map so
/// the restored map is bit-identical to a fresh replay of every event before
/// the reorg target — values AND the `block` stamp. A `None`
/// `liquidity_gross_before` means the tick did not exist before this block (it
/// was newly initialized) and should be removed on rollback; `block_before` is
/// then meaningless.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TickBefore {
    /// Liquidity gross at this tick *before* the modification.
    /// `None` means the tick was not initialized — on rollback, delete it.
    pub liquidity_gross_before: Option<alloy::primitives::U128>,
    /// Liquidity net at this tick *before* the modification.
    /// Stored at the on-chain int128 width; the DB TEXT
    /// codec round-trips signed-decimal byte-identically at this width.
    pub liquidity_net_before: i128,
    /// The prior row's `block` stamp — the block at which this tick was last
    /// mutated/confirmed *before* the modification being recorded. Rolling it
    /// back (instead of re-stamping the restored row with the pool's
    /// liquidity clock) is what makes a rollback exact: a tick last mutated
    /// at 97 says 97 again, even when a sibling tick moved the liquidity
    /// clock to 99 in between. Only read when `liquidity_gross_before` is
    /// `Some`; `0` otherwise (`0` is a legal stamp, never a sentinel).
    pub block_before: u64,
}

/// Result of restoring a V3 journal to before a target block.
///
/// Carries the (optional) scalar "before" values and per-tick priors that the
/// caller must apply to the current mutable state. `scalar_priors` is `None`
/// when the rolled-back range contained only tick-only events — the caller
/// should skip the scalar write-back in that case (the current scalars are
/// already correct).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct V3RestoreResult {
    /// Slot0 scalar priors (`sqrt_price_x96`, `liquidity`, `tick`) **before**
    /// the target block; `None` when the rolled-back range was tick-only
    /// (caller skips the scalar write-back). When `Some`, taken from the
    /// *newest* popped delta that had `Some` scalars — that delta's "before"
    /// values are the scalar state just before the target block. See ADR-004.
    pub scalar_priors: Option<ScalarPriors>,
    /// The `update_block` (**price** clock) value before the target block;
    /// `None` when no popped delta advanced the price clock (the current
    /// `update_block` is already correct — the rolled-back range was tick-only
    /// for the price). Oldest-wins across popped deltas (two-stamp rule).
    pub update_block_before: Option<u64>,
    /// The `tick_data_block` (**liquidity** clock) value before the target
    /// block; same semantics as [`Self::update_block_before`].
    pub tick_data_block_before: Option<u64>,
    /// Per-tick priors accumulated across all popped deltas (oldest wins on
    /// duplicate tick indices — the earliest modification's pre-state is the
    /// pre-target state for that tick).
    pub tick_priors: Vec<(i32, TickBefore)>,
    /// Block number of the oldest popped delta (the restore point).
    pub block: u64,
}

// ---------------------------------------------------------------------------
// ReorgPoolState trait — pool-owned reorg rollback (ADR-014 D3 refinement)
// ---------------------------------------------------------------------------

/// A pool state struct that owns its own reorg rollback.
///
/// The state struct absorbs the "write the landed-at state into my own
/// mutable fields" step that ADR-014 left duplicated across per-family
/// `BotState::*_restore_before_block` dispatchers. Each method returns a
/// **family-agnostic** `Result<(), JournalError>` — there is no per-family
/// restore-return type (`(U112, U112, u64)` / `(Vec<U256>, u64)` /
/// `V3RestoreResult`). Returning `()` is the lever: it dissolves the no-op
/// trap that defeated ADR-014's cross-family `PoolFamilyReg`, because every
/// family satisfies the identical signature.
///
/// The family-specific field-write (which reserve pair, which balances vector,
/// which slot0 scalars) lives *inside* each struct's impl — same category as
/// ADR-014 D1's `apply_swap`/`apply_liquidity_update` on the state structs.
/// A caller needing the restored values (the `PyO3` wrapper, which must marshal
/// a tuple to Python) reads the struct's current fields after restore rather
/// than receiving a typed return.
///
/// Every family implements the trait (V2/Aerodrome reserve pairs, V3/V4
/// concentrated liquidity, Curve + Balancer weighted/stable balance vectors);
/// V3 keeps `V3RestoreResult` *internally* — it never escapes the impl.
pub trait ReorgPoolState {
    /// Restore own mutable fields to the landed-at state strictly before
    /// `block`. Pops deltas at/after `block`; the surviving newest delta's
    /// `*_after` is the new current state.
    ///
    /// # Errors
    ///
    /// `NoStatePriorToBlock` if the journal holds no state prior to the
    /// target. Genesis-anchored families (V2, Curve, Balancer, Aerodrome)
    /// refuse a target at or before the earliest surviving delta — the
    /// pre-registration state does not exist. Anchorless V3/V4 refuse only an
    /// empty journal: a first delta at the target restores to registration
    /// state, so that target is served rather than refused.
    fn restore_before_block(&mut self, block: u64) -> Result<(), JournalError>;

    /// Discard deltas strictly earlier than `block` from the journal front.
    /// Does NOT mutate the live state fields (only trims old history).
    ///
    /// # Errors
    ///
    /// `NoStateAtOrAfterBlock` if the target is past the newest delta (would
    /// drop every known state).
    fn discard_before_block(&mut self, block: u64) -> Result<(), JournalError>;

    /// Number of deltas currently held in the reorg journal.
    #[must_use]
    fn journal_len(&self) -> usize;

    /// Block number of the newest delta in the journal, or `None` if empty.
    /// Used by bulk restore to skip pools whose newest delta landed strictly
    /// before the reorg target (idempotent no-op). See ADR-016.
    #[must_use]
    fn newest_block(&self) -> Option<u64>;

    /// Whether the journal carries a registration-time genesis anchor
    /// (V2, Curve, Balancer, Aerodrome). Anchorless concentrated-liquidity
    /// journals (V3/V4) answer `false`.
    #[must_use]
    fn has_genesis_anchor(&self) -> bool {
        false
    }

    /// Block number of the earliest delta, when the journal is non-empty.
    /// Meaningful for genesis-anchored families; anchorless families may
    /// leave this `None`.
    #[must_use]
    fn earliest_block(&self) -> Option<u64> {
        None
    }

    /// Does this journal hold state at or before `block`? The one family-aware
    /// predicate: a genesis-anchored journal refuses a target at/before its
    /// earliest (genesis) delta, while an anchorless journal refuses only an
    /// empty journal.
    #[must_use]
    fn has_state_prior_to(&self, block: u64) -> bool {
        if self.has_genesis_anchor() {
            self.earliest_block()
                .is_some_and(|earliest| earliest < block)
        } else {
            self.journal_len() > 0
        }
    }
}

// ---------------------------------------------------------------------------
// BalanceVectorPoolState trait — forward-apply twin of ReorgPoolState (ADR-017)
// ---------------------------------------------------------------------------

/// A balance-vector pool that owns its own forward-apply (event-replay)
/// field-write — the apply twin of [`ReorgPoolState`] (which owns the
/// restore/rollback half). Covers the three balance-vector structs
/// (`CurvePoolState`, `BalancerWeightedPoolState`, `BalancerStablePoolState`),
/// whose `apply_*_balance_update` bodies were byte-identical modulo the arity
/// `assert!` message and previously lived inline in `BotState` (ADR-017 D1).
///
/// The trait returns `()` — the `Option<u64>` a `BotState` dispatcher returns
/// (wrong-family ⇒ `None`) is a variant-dispatch concern, mirroring how
/// ADR-016 D2 keeps `restore_pool_before_block` returning `Option<Result<(),_>>`
/// on `BotState` while the trait returns `Result<(),_>`. The arity `assert!`
/// (with its family-specific diagnostic message) lives inside each struct's
/// impl, per the AGENTS.md "keep strings whole" guideline. The three impls
/// are byte-identical modulo the struct name + assert message.
pub trait BalanceVectorPoolState: ReorgPoolState {
    /// Apply a balances-vector update (a Curve `Exchange` event or a Balancer
    /// Vault `PoolBalanceChanged` event): capture the prior balances into the
    /// reorg journal as a full-state [`BalancesBlockDelta`], then overwrite the
    /// live `balances` and advance `update_block`.
    ///
    /// # Panics
    ///
    /// Panics if `balances.len() != self.balances.len()` (an arity mismatch —
    /// a builder/event-decode wiring error; the message is family-specific).
    fn apply_balance_update(&mut self, balances: Vec<U256>, block_number: u64);
}

// ---------------------------------------------------------------------------
// ReservePairPoolState trait — forward-apply twin of ReorgPoolState (ADR-017)
// ---------------------------------------------------------------------------

/// A reserve-pair pool that owns its own forward-apply (event-replay)
/// field-write — the apply twin of [`ReorgPoolState`] (which owns the
/// restore/rollback half). Covers the two reserve-pair structs
/// (`V2PoolState`, `AerodromeV2PoolState`), whose `apply_sync` bodies were
/// byte-identical inherent methods (both push a full-state [`V2BlockDelta`],
/// overwrite the two reserves, advance `update_block`) and whose `BotState`
/// dispatchers (`apply_v2_sync_by_pool_id` / `apply_aerodrome_sync_by_pool_id`)
/// were two byte-identical wrappers. ADR-014 D3 rejected a reserve-pair
/// state-struct trait as "too short to justify a trait + dyn" — ADR-016
/// overturned that for the restore twin and ADR-017 D4 overturns it here for
/// the apply twin for the same reason: the `()`-return dissolves the no-op
/// trap, the bodies are the pool's own field-mutation logic, and the
/// `BotState` dispatcher collapse (2->1) is the forward-apply mirror of
/// ADR-016 D2.
pub trait ReservePairPoolState: ReorgPoolState {
    /// Apply a `Sync(uint112, uint112)` event: capture the prior reserves into
    /// the reorg journal as a full-state [`V2BlockDelta`] (`before` = pre-sync,
    /// `after` = new, at `block_number`), then overwrite `reserve0`/`reserve1`
    /// and advance `update_block`.
    fn apply_sync(&mut self, reserve0: U112, reserve1: U112, block_number: u64);
}

// ---------------------------------------------------------------------------
// Reorg journal
// ---------------------------------------------------------------------------

/// A bounded deque of per-block deltas for reorg rollback.
///
/// Stores deltas from oldest to newest. Forward progress pushes deltas;
/// reorg pops them and restores "before" values into current state.
///
/// **The caller is responsible for locking** — all mutation methods
/// are unlocked, matching the Python `StateCache` design.
#[derive(Clone, Debug)]
pub struct ReorgJournal<D> {
    /// The deque of deltas (oldest → newest).
    deltas: VecDeque<D>,
    /// Maximum number of deltas to retain.
    max_depth: usize,
}

impl<D: BlockDelta> ReorgJournal<D> {
    /// Create a new, empty `ReorgJournal`.
    ///
    /// # Panics
    ///
    /// Panics if `max_depth` is 0.
    #[must_use]
    pub fn new(max_depth: usize) -> Self {
        assert!(max_depth > 0, "max_depth must be at least 1");
        Self {
            deltas: VecDeque::with_capacity(max_depth),
            max_depth,
        }
    }

    /// Number of deltas in the journal.
    #[must_use]
    pub fn len(&self) -> usize {
        self.deltas.len()
    }

    /// Whether the journal is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.deltas.is_empty()
    }

    /// The block number of the newest delta, or `None` if the journal is empty.
    ///
    /// Used by reorg rollback to gate per-pool restores: a pool whose newest
    /// delta is before the reorg target was untouched by the fork and is left
    /// as-is (idempotent restore).
    #[must_use]
    pub fn newest_block(&self) -> Option<u64> {
        self.deltas.back().map(BlockDelta::block)
    }

    /// The block number of the earliest (genesis) surviving delta, or `None`
    /// if the journal is empty.
    #[must_use]
    pub fn earliest_block(&self) -> Option<u64> {
        self.deltas.front().map(BlockDelta::block)
    }

    /// Append a new delta to the journal.
    ///
    /// If the delta's block matches the newest delta's block,
    /// replaces the newest delta (same-block update).
    ///
    /// Returns `true` if the delta was appended (new or same-block replacement).
    /// Returns `false` if the delta is older than the newest delta.
    pub fn push_delta(&mut self, mut delta: D) -> bool {
        if let Some(newest) = self.deltas.back() {
            if delta.block() < newest.block() {
                return false;
            }
            if delta.block() == newest.block() {
                // before discarding the previous same-block delta,
                // let the delta merge the previous's earliest pre-block
                // priors into itself. V2 (full-state deltas) returns the
                // previous's `*_after` on restore, so the default no-op
                // (wholesale replace) is correct; V3/V4 (partial deltas)
                // override to preserve the earliest scalar/tick priors.
                delta.coalesce_with_previous(newest);
                self.deltas.pop_back();
            }
        }

        if self.deltas.len() >= self.max_depth {
            self.deltas.pop_front();
        }
        self.deltas.push_back(delta);
        true
    }

    /// Discard deltas earlier than the given block.
    ///
    /// These deltas are no longer rollback-reachable (the chain has finalized
    /// past them). Frees memory. The genesis (registration) delta is NOT
    /// special — it is discarded like any other when the target is past it,
    /// as long as at least one delta remains.
    ///
    /// Landed-at semantics:
    /// - Earliest delta at/after the target → no-op (nothing to discard;
    ///   supports a continuously-running bot calling `discard(latest - N)` on
    ///   freshly-registered pools).
    /// - Newest delta before the target → `Err(NoStateAtOrAfterBlock)` (would
    ///   remove every known state).
    /// - Otherwise → remove deltas with `block < target`.
    ///
    /// # Errors
    ///
    /// Returns `Err(JournalError::NoStateAtOrAfterBlock)` if the target is
    /// past the newest delta (would remove every known state).
    pub fn discard_before_block(&mut self, block: u64) -> Result<(), JournalError> {
        if self.deltas.is_empty() {
            return Ok(());
        }

        let earliest_block = self.deltas[0].block();
        if earliest_block >= block {
            return Ok(());
        }

        let len = self.deltas.len();
        let newest_block = self.deltas[len - 1].block();
        if newest_block < block {
            return Err(JournalError::NoStateAtOrAfterBlock { block });
        }

        while self.deltas[0].block() < block {
            self.deltas.pop_front();
        }
        Ok(())
    }
}

impl FullStateDelta for V2BlockDelta {
    type RestoreState = (
        alloy::primitives::aliases::U112,
        alloy::primitives::aliases::U112,
        u64,
    );
    fn landed(&self) -> Self::RestoreState {
        (self.reserve0_after, self.reserve1_after, self.block)
    }
}

impl ReorgJournal<V3BlockDelta> {
    /// Restore state prior to a target block by popping deltas at/after
    /// the target block and returning the "before" values and tick priors.
    ///
    /// The caller is responsible for:
    /// 1. Writing the returned scalar "before" values into current state
    ///    (skipped when `scalar_priors` is `None`)
    /// 2. Reverse-applying the tick priors to the current tick data map
    ///    (skipped when `tick_priors` is empty)
    ///
    /// **No-op branch** (newest delta's block strictly before the target):
    /// returns `scalar_priors: None` + empty `tick_priors` + the newest
    /// block — the caller applies nothing and the current landed-at state
    /// survives. The full-state delta families (V2, Curve, Balancer) express
    /// the same fact by returning the newest delta's `landed()` projection.
    /// Returning the newest delta's own `scalar_priors`/`tick_priors` here
    /// would describe the state before that delta and make the caller silently
    /// roll back a delta that landed before the reorg target.
    ///
    /// Returns `V3RestoreResult` carrying the scalar before-values,
    /// per-tick priors, and the block number.
    ///
    /// # Errors
    ///
    /// `NoStatePriorToBlock` if the journal is empty — no state is known prior
    /// to the target. A pool whose first Swap/Mint/Burn is at the target block
    /// is NOT empty: it restores to registration state.
    pub fn restore_before_block(&mut self, block: u64) -> Result<V3RestoreResult, JournalError> {
        if self.deltas.is_empty() {
            return Err(JournalError::NoStatePriorToBlock { block });
        }

        let len = self.deltas.len();
        let newest_block = self.deltas[len - 1].block();
        // No-op: the newest delta landed strictly before the target → the
        // current state IS the landed-at state, nothing to roll back. Return
        // `scalar_priors: None` + empty `tick_priors` so the caller
        // (`v3_restore_before_block`) skips both the scalar write-back and the
        // tick reverse-apply, leaving the current mutable state untouched.
        //
        // A V3/v4 delta carries no "after" snapshot, so "nothing to apply" IS
        // how this path expresses the current state; the newest delta's own
        // priors describe the state BEFORE that delta and would roll a landed
        // delta back.
        if newest_block < block {
            return Ok(V3RestoreResult {
                scalar_priors: None,
                update_block_before: None,
                tick_data_block_before: None,
                tick_priors: Vec::new(),
                block: newest_block,
            });
        }

        // Pop all deltas at or after the target block, accumulating tick
        // priors from EACH popped delta (in pop order: newest → oldest). V3
        // deltas are PARTIAL — each carries priors only for the ticks it
        // modified — so reverse-applying just the last popped's priors (the V2
        // pattern, where each delta carries full state) would silently drop
        // intervening deltas' tick mutations. Accumulate across all popped
        // deltas and return the oldest popped delta's scalar priors (the state
        // just before the target block).
        //
        // De-duplicate by tick index as we accumulate: if two popped deltas
        // both modified the same tick, the oldest popped delta's prior wins
        // (it is the "before" value of the earliest mutation in the rolled-
        // back range). We pop newest→oldest, so a later-iterated (older) entry
        // overrides an earlier-iterated (newer) one.
        let mut accumulated_priors: std::collections::HashMap<i32, TickBefore> =
            std::collections::HashMap::new();
        let mut scalar_priors: Option<ScalarPriors> = None;
        // Clock priors: oldest-with-`Some` wins (same pop-newest→oldest rule
        // as `scalar_priors`) — the last popped delta that advanced the clock
        // records the pre-target clock value (two-stamp rule).
        let mut update_block_before: Option<u64> = None;
        let mut tick_data_block_before: Option<u64> = None;
        let mut oldest_popped_block: Option<u64> = None;
        while self
            .deltas
            .back()
            .is_some_and(|delta| delta.block() >= block)
        {
            let Some(popped) = self.deltas.pop_back() else {
                break;
            };
            for (tick_idx, tick_before) in &popped.tick_priors {
                accumulated_priors.insert(*tick_idx, tick_before.clone());
            }
            if let Some(b) = popped.update_block_before {
                update_block_before = Some(b);
            }
            if let Some(b) = popped.tick_data_block_before {
                tick_data_block_before = Some(b);
            }
            // scalar_priors: oldest-with-`Some` wins. We pop newest → oldest,
            // so the LAST popped-with-`Some` is the OLDEST scalar-changing
            // delta in the rolled-back range. Scalars are sequential: each
            // delta records its own pre-state, so the pre-state of the oldest
            // scalar-changing event in the rolled-back range = the scalar
            // state just after everything below the target (all tick-only /
            // pre-target deltas, which are NOT popped) = the scalar state just
            // before the target block. This holds for ANY number of scalar
            // deltas in the range (a Swap chain, or a Swap + an in-range
            // Mint/Burn — in-range liquidity events now adjust the scalar).
            // "Newest-with-`Some`" would return the OLDER scalar delta's
            // AFTER-state when two or more distinct-block scalar deltas are
            // rolled back together, silently leaving scalars mid-chain instead
            // of at the pre-target value.
            //
            // Same-block scalar deltas never appear here: `push_delta`
            // coalesces them into one delta keeping the EARLIEST scalar priors
            // (see `push_delta_coalesce_*` tests), so this loop sees at most
            // one scalar delta per block. If no popped delta has `Some`
            // (all-tick-only rollback), `scalar_priors` stays `None` — caller
            // skips scalar write-back (current scalars already correct). See
            // ADR-004.
            if let Some(p) = popped.scalar_priors {
                scalar_priors = Some(p);
            }
            oldest_popped_block = Some(popped.block);
        }

        // newest >= block (we skipped the early return), so at least one delta
        // was popped.
        let Some(oldest_block) = oldest_popped_block else {
            unreachable!("newest >= block guarantees at least one pop");
        };

        // accumulated_priors holds the tick-level "before" state across all
        // rolled-back deltas; the last insert per tick wins. It is a HashMap,
        // so `tick_priors` below is emitted in arbitrary iteration order; the
        // caller applies each entry independently (`liquidity_gross_before:
        // None` → remove tick), so no order is guaranteed or relied on.
        let tick_priors = accumulated_priors.into_iter().collect::<Vec<_>>();

        Ok(V3RestoreResult {
            scalar_priors,
            update_block_before,
            tick_data_block_before,
            tick_priors,
            block: oldest_block,
        })
    }
}

impl FullStateDelta for BalancesBlockDelta {
    type RestoreState = (Vec<alloy::primitives::U256>, u64);
    fn landed(&self) -> Self::RestoreState {
        (self.balances_after.clone(), self.block)
    }
}

/// `impl<D: FullStateDelta> ReorgJournal<D> { ... }` — full-state landed-at
/// restore (V2 + balance-vector families). The doc on the restore fn below.
impl<D: FullStateDelta> ReorgJournal<D> {
    /// Generic landed-at restore for full-state delta stores (ADR-014 D3b).
    ///
    /// Landed-at semantics: returns the landed-at `*_after`
    /// projection (via [`FullStateDelta::landed`]) of the largest-block delta
    /// strictly less than `block`, and pops every delta at/after `block` so
    /// the journal's new newest IS that landed-at state.
    ///
    /// Cases:
    /// - Newest delta is before the target → no-op: returns the newest delta's
    ///   landed-at state (the current state).
    /// - Target at/before the earliest (genesis) delta → `Err(NoStatePriorToBlock)`
    ///   — rolling back past registration is a hard error, not a silent no-op.
    /// - Otherwise → pop deltas at/after the target, return the new newest's
    ///   landed-at state (guaranteed present since the earliest is below the target).
    ///
    /// Replaces the former per-family `restore_before_block` impls for V2 and
    /// the balance-vector families (Curve / Balancer weighted / stable), which
    /// were byte-identical apart from their return type. `V3BlockDelta` keeps
    /// its own impl — its restore is a different algorithm (pops + accumulates
    /// priors).
    ///
    /// # Errors
    ///
    /// - `NoStatePriorToBlock` if the journal is empty, or the target is at
    ///   or before the registration (genesis) delta — no state exists before it.
    ///
    /// # Panics
    ///
    /// Panics only if the journal's internal invariants are violated (the
    /// `expect` after the pop loop is unreachable when the earliest-delta check
    /// above passes).
    pub fn restore_before_block(&mut self, block: u64) -> Result<D::RestoreState, JournalError> {
        if self.deltas.is_empty() {
            return Err(JournalError::NoStatePriorToBlock { block });
        }

        let len = self.deltas.len();
        let newest = &self.deltas[len - 1];
        let newest_block = newest.block();

        // No-op: newest is before the target → current state IS the landed-at
        // state. Return the newest's landed-at projection (the current state).
        if newest_block < block {
            return Ok(newest.landed());
        }

        // newest >= block: there's something to pop. If the earliest is at or
        // after the target, no delta lands before it → rolling back past
        // registration. Raise rather than silently returning registration.
        let earliest_block = self.deltas[0].block();
        if earliest_block >= block {
            return Err(JournalError::NoStatePriorToBlock { block });
        }

        // Pop every delta at/after the target. Since earliest < block, the
        // earliest survives and the deque stays non-empty.
        while !self.deltas.is_empty() && self.deltas[self.deltas.len() - 1].block() >= block {
            self.deltas.pop_back();
        }

        #[expect(clippy::expect_used)] // `earliest < block` guarantees a surviving delta
        let landed = self
            .deltas
            .back()
            .expect("earliest < block guarantees a surviving delta");
        Ok(landed.landed())
    }
}

#[expect(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::aliases::U112;
    use alloy::primitives::U256;

    fn genesis(block: u64, r0: u64, r1: u64) -> V2BlockDelta {
        // Registration delta: before == after == registration reserves.
        V2BlockDelta {
            block,
            reserve0_before: U112::from(r0),
            reserve1_before: U112::from(r1),
            reserve0_after: U112::from(r0),
            reserve1_after: U112::from(r1),
        }
    }

    fn transition(
        block: u64,
        r0_before: u64,
        r1_before: u64,
        r0_after: u64,
        r1_after: u64,
    ) -> V2BlockDelta {
        V2BlockDelta {
            block,
            reserve0_before: U112::from(r0_before),
            reserve1_before: U112::from(r1_before),
            reserve0_after: U112::from(r0_after),
            reserve1_after: U112::from(r1_after),
        }
    }

    // --- push_delta (unchanged semantics, anchors the *_after shape) ---

    #[test]
    fn push_delta_appends() {
        let mut j = ReorgJournal::<V2BlockDelta>::new(8);
        assert!(j.push_delta(genesis(1, 100, 200)));
        assert_eq!(j.len(), 1);
    }

    #[test]
    fn push_delta_same_block_replaces() {
        let mut j = ReorgJournal::<V2BlockDelta>::new(8);
        j.push_delta(genesis(1, 100, 200));
        // Same-block push replaces the newest delta wholesale.
        assert!(j.push_delta(transition(1, 100, 200, 150, 250)));
        assert_eq!(j.len(), 1);
        // The replacement carries the new after-values.
        assert_eq!(j.deltas[0].reserve0_after, U112::from(150));
        assert_eq!(j.deltas[0].reserve1_after, U112::from(250));
    }

    #[test]
    fn push_delta_older_block_rejected() {
        let mut j = ReorgJournal::<V2BlockDelta>::new(8);
        j.push_delta(genesis(5, 100, 200));
        assert!(!j.push_delta(transition(3, 100, 200, 50, 100)));
        assert_eq!(j.len(), 1);
    }

    #[test]
    fn max_depth_evicts_oldest() {
        let mut j = ReorgJournal::<V2BlockDelta>::new(3);
        j.push_delta(genesis(1, 10, 20));
        j.push_delta(transition(2, 10, 20, 20, 30));
        j.push_delta(transition(3, 20, 30, 30, 40));
        // At capacity — next push evicts the genesis (block 1).
        j.push_delta(transition(4, 30, 40, 40, 50));
        assert_eq!(j.len(), 3);
        assert_eq!(j.deltas[0].block, 2);
    }

    // --- discard_before_block (landed-at semantics) ---

    #[test]
    fn discard_removes_deltas_before_target_keeping_rest() {
        let mut j = ReorgJournal::<V2BlockDelta>::new(8);
        j.push_delta(genesis(1, 10, 20));
        j.push_delta(transition(2, 10, 20, 20, 30));
        j.push_delta(transition(3, 20, 30, 30, 40));
        j.push_delta(transition(5, 30, 40, 50, 60));

        // Discard everything before block 3 (genesis + block-2).
        j.discard_before_block(3).expect("target is within range");
        assert_eq!(j.len(), 2);
        assert_eq!(j.deltas[0].block, 3);
        assert_eq!(j.deltas[1].block, 5);
    }

    #[test]
    fn discard_noops_when_earliest_at_or_after_target() {
        // A continuously-running bot calls discard(latest - N) every block;
        // freshly-registered pools hit target <= genesis routinely. This MUST
        // be a no-op, not an error, so continuous discard never crashes.
        let mut j = ReorgJournal::<V2BlockDelta>::new(8);
        j.push_delta(genesis(3, 30, 40));
        j.push_delta(transition(5, 30, 40, 50, 60));

        // Earliest (block 3) is at the target — nothing to discard.
        j.discard_before_block(3)
            .expect("no-op when earliest >= target");
        assert_eq!(j.len(), 2);

        // Earliest (block 3) is after the target — still a no-op.
        j.discard_before_block(2)
            .expect("no-op when earliest > target");
        assert_eq!(j.len(), 2);
    }

    #[test]
    fn discard_errors_when_target_past_newest() {
        // Would remove every known state: an error the PyO3 layer maps to
        // ValueError.
        let mut j = ReorgJournal::<V2BlockDelta>::new(8);
        j.push_delta(genesis(1, 10, 20));
        j.push_delta(transition(3, 10, 20, 30, 40));

        let err = j.discard_before_block(10).unwrap_err();
        match err {
            JournalError::NoStateAtOrAfterBlock { block } => assert_eq!(block, 10),
            JournalError::NoStatePriorToBlock { .. } => panic!("expected NoStateAtOrAfterBlock"),
        }
        assert_eq!(j.len(), 2, "no mutation on error");
    }

    #[test]
    fn discard_noops_on_empty_journal() {
        let mut j = ReorgJournal::<V2BlockDelta>::new(8);
        j.discard_before_block(5).expect("empty journal noops");
        assert!(j.is_empty());
    }

    // --- restore_before_block (landed-at semantics) ---

    #[test]
    fn restore_lands_at_largest_block_below_target() {
        // The headline landed-at test. State evolution (after-values):
        //   Genesis(1):       (10, 20)
        //   Update(3, after): (300, 400)
        //   Update(5, after): (500, 600)
        //   Update(7, after): (700, 800)
        // restore(5) lands at the largest block < 5, i.e. block 3, returning
        // block-3's AFTER values (300, 400) — the state landed at block 3.
        let mut j = ReorgJournal::<V2BlockDelta>::new(8);
        j.push_delta(genesis(1, 10, 20));
        j.push_delta(transition(3, 10, 20, 300, 400));
        j.push_delta(transition(5, 300, 400, 500, 600));
        j.push_delta(transition(7, 500, 600, 700, 800));

        let (r0, r1, blk) = j.restore_before_block(5).expect("target within range");
        assert_eq!(r0, U112::from(300));
        assert_eq!(r1, U112::from(400));
        assert_eq!(blk, 3, "landed-at block is the largest block < target");
        // Deltas at/after the target (5, 7) are popped; genesis + 3 remain.
        assert_eq!(j.len(), 2);
    }

    #[test]
    fn restore_intermediate_lands_between_deltas() {
        // Deltas at blocks 1, 3, 7. restore(7) lands at block 3
        // (largest < 7), returning block-3's after values.
        let mut j = ReorgJournal::<V2BlockDelta>::new(8);
        j.push_delta(genesis(1, 10, 20));
        j.push_delta(transition(3, 10, 20, 300, 400));
        j.push_delta(transition(7, 300, 400, 700, 800));

        let (r0, r1, blk) = j.restore_before_block(7).expect("target within range");
        assert_eq!(r0, U112::from(300));
        assert_eq!(r1, U112::from(400));
        assert_eq!(blk, 3);
        assert_eq!(j.len(), 2);
    }

    #[test]
    fn restore_to_first_update_lands_at_genesis() {
        // Rolling back the first update lands at the registration state
        // (genesis), proving the genesis delta makes registration landable.
        let mut j = ReorgJournal::<V2BlockDelta>::new(8);
        j.push_delta(genesis(10, 1000, 2000));
        j.push_delta(transition(20, 1000, 2000, 3000, 500));

        // restore(20) lands at the largest block < 20, i.e. genesis (10),
        // returning the registration reserves (1000, 2000) at block 10.
        let (r0, r1, blk) = j.restore_before_block(20).expect("target within range");
        assert_eq!(r0, U112::from(1000));
        assert_eq!(r1, U112::from(2000));
        assert_eq!(blk, 10, "lands at the genesis (registration) block");
        // Genesis survives (it's below the target); the block-20 update popped.
        assert_eq!(j.len(), 1);
        assert_eq!(j.deltas[0].block, 10);
    }

    #[test]
    fn restore_noop_returns_current_when_newest_below_target() {
        // newest < target: no rollback, return the current (landed-at newest)
        // state via AFTER. Returning BEFORE would be a silent wrong-answer
        // footgun.
        let mut j = ReorgJournal::<V2BlockDelta>::new(8);
        j.push_delta(genesis(1, 10, 20));
        j.push_delta(transition(3, 10, 20, 100, 200));

        // Newest (3) is before target (10): no-op, return block-3 after (100,200).
        let (r0, r1, blk) = j.restore_before_block(10).expect("no-op path");
        assert_eq!(r0, U112::from(100));
        assert_eq!(r1, U112::from(200));
        assert_eq!(blk, 3);
        assert_eq!(j.len(), 2, "no-op: nothing popped");
    }

    #[test]
    fn restore_errors_when_target_at_or_before_genesis() {
        // Decision 3: rolling back past registration is a hard error, not a
        // silent no-op. Target == genesis.block → no state before it exists.
        let mut j = ReorgJournal::<V2BlockDelta>::new(8);
        j.push_delta(genesis(5, 50, 60));
        j.push_delta(transition(7, 50, 60, 70, 80));

        // Target == genesis block (5): nothing lands before it.
        let err = j.restore_before_block(5).unwrap_err();
        match err {
            JournalError::NoStatePriorToBlock { block } => assert_eq!(block, 5),
            JournalError::NoStateAtOrAfterBlock { .. } => panic!("expected NoStatePriorToBlock"),
        }
        assert_eq!(j.len(), 2, "no mutation on error");

        // Target before genesis (3): same — no state before it.
        let err = j.restore_before_block(3).unwrap_err();
        assert!(matches!(
            err,
            JournalError::NoStatePriorToBlock { block: 3 }
        ));
    }

    #[test]
    fn restore_errors_on_empty_journal() {
        let mut j = ReorgJournal::<V2BlockDelta>::new(8);
        let err = j.restore_before_block(5).unwrap_err();
        assert!(matches!(
            err,
            JournalError::NoStatePriorToBlock { block: 5 }
        ));
    }

    // --- BalancesBlockDelta (ADR-014 D3a — unified balance-vector delta) ---
    // The three former family-specific full-state deltas (Curve / Balancer
    // weighted / Balancer stable) were byte-identical; one BalancesBlockDelta
    // now backs all three, with one restore_before_block returning
    // (Vec<U256>, u64).

    fn bal_genesis(block: u64, balances: &[u64]) -> BalancesBlockDelta {
        let b: Vec<U256> = balances.iter().map(|&v| U256::from(v)).collect();
        BalancesBlockDelta {
            block,
            balances_before: b.clone(),
            balances_after: b,
        }
    }

    fn bal_transition(block: u64, before: &[u64], after: &[u64]) -> BalancesBlockDelta {
        BalancesBlockDelta {
            block,
            balances_before: before.iter().map(|&v| U256::from(v)).collect(),
            balances_after: after.iter().map(|&v| U256::from(v)).collect(),
        }
    }

    #[test]
    fn balances_restore_lands_at_previous_delta_after_values() {
        // What: restore_before_block(B) returns the balances_after of the
        // largest-block delta strictly less than B, popping everything at/after B.
        let mut j = ReorgJournal::<BalancesBlockDelta>::new(8);
        j.push_delta(bal_genesis(1, &[10, 20]));
        j.push_delta(bal_transition(2, &[10, 20], &[30, 40]));
        j.push_delta(bal_transition(5, &[30, 40], &[50, 60]));

        // Restore to before block 5 → lands at block 2's after-values.
        let (balances, blk) = j.restore_before_block(5).expect("target within range");
        assert_eq!(balances, vec![U256::from(30), U256::from(40)]);
        assert_eq!(blk, 2);
        assert_eq!(j.len(), 2);
    }

    #[test]
    fn balances_restore_noop_when_newest_before_target() {
        let mut j = ReorgJournal::<BalancesBlockDelta>::new(8);
        j.push_delta(bal_genesis(1, &[10, 20]));
        j.push_delta(bal_transition(7, &[10, 20], &[30, 40]));
        // newest (block 7) is before target 10 → no-op, return current.
        let (balances, blk) = j.restore_before_block(10).expect("no-op path");
        assert_eq!(balances, vec![U256::from(30), U256::from(40)]);
        assert_eq!(blk, 7);
        assert_eq!(j.len(), 2);
    }

    #[test]
    fn landed_projects_after_values_and_block() {
        // What: FullStateDelta::landed() returns the delta's *_after values
        // bundled with its block — the projection the generic restore returns
        // on the no-op and landed-pop paths (D3b).
        let v2 = V2BlockDelta {
            block: 7,
            reserve0_before: U112::from(1),
            reserve1_before: U112::from(2),
            reserve0_after: U112::from(3),
            reserve1_after: U112::from(4),
        };
        assert_eq!(v2.landed(), (U112::from(3), U112::from(4), 7));

        let bal = BalancesBlockDelta {
            block: 9,
            balances_before: vec![U256::from(1), U256::from(2)],
            balances_after: vec![U256::from(5), U256::from(6)],
        };
        assert_eq!(bal.landed(), (vec![U256::from(5), U256::from(6)], 9));
    }

    #[test]
    fn balances_restore_errors_when_rolling_past_registration() {
        let mut j = ReorgJournal::<BalancesBlockDelta>::new(8);
        j.push_delta(bal_genesis(5, &[10, 20]));
        // earliest (block 5) >= target 5 → no delta lands before it.
        let err = j.restore_before_block(5).unwrap_err();
        assert!(matches!(
            err,
            JournalError::NoStatePriorToBlock { block: 5 }
        ));
    }
}
// ---------------------------------------------------------------------------
// V3 delta scalar_priors tests (ADR-004)
// ---------------------------------------------------------------------------

#[expect(clippy::unwrap_used, clippy::expect_used)]
#[cfg(test)]
mod v3_delta_priors_tests {
    use super::*;
    use alloy::primitives::{U128, U256};

    /// Helper: construct a `V3BlockDelta` with explicit `scalar_priors` + empty
    /// `tick_priors`. Anchors the new `Option<ScalarPriors>` shape (ADR-004).
    fn v3_delta(block: u64, scalar_priors: Option<ScalarPriors>) -> V3BlockDelta {
        V3BlockDelta {
            block,
            scalar_priors,
            update_block_before: None,
            tick_data_block_before: None,
            tick_priors: vec![],
        }
    }

    /// Helper: a `TickBefore` for a tick that did not exist before this block
    /// (newly initialized by the Mint/`ModifyLiquidity` being rolled back).
    fn newly_initialized_tick() -> TickBefore {
        TickBefore {
            liquidity_gross_before: None,
            liquidity_net_before: 0,
            block_before: 0,
        }
    }

    /// The boundary the coordinator's too-deep refusal maps onto: an empty
    /// journal reports `NoStatePriorToBlock` — the same typed error the
    /// full-state families return for the same condition — instead of
    /// panicking.
    #[test]
    fn restore_errors_on_empty_journal() {
        let mut j = ReorgJournal::<V3BlockDelta>::new(8);
        let err = j.restore_before_block(5).unwrap_err();
        assert!(matches!(
            err,
            JournalError::NoStatePriorToBlock { block: 5 }
        ));
        assert!(j.is_empty(), "no mutation on error");
    }

    #[test]
    fn tick_only_delta_has_none_scalar_priors() {
        // What: V3BlockDelta permits `scalar_priors: None` (the ADR-004 tick-only
        // event shape for Mint/Burn/`ModifyLiquidity` events).
        // Why: anchors the new `Option<ScalarPriors>` shape; makes the
        // structural change grep-able from this test.
        let d = v3_delta(7, None);
        assert!(
            d.scalar_priors.is_none(),
            "tick-only delta must have None scalar_priors"
        );
    }

    #[test]
    fn restore_returns_none_scalar_priors_when_all_rolled_back_events_are_tick_only() {
        // What: a journal with ONLY tick-only deltas (all `scalar_priors: None`),
        // restored to before the newest, returns
        // `V3RestoreResult.scalar_priors: None`.
        // Why: the caller (`v3_restore_before_block`) uses that `None` to skip
        // the scalar write-back (current scalars already correct for tick-only
        // rollbacks). Without this property, restore would write stale scalars.
        let mut j = ReorgJournal::<V3BlockDelta>::new(8);
        j.push_delta(v3_delta(1, None));
        j.push_delta(v3_delta(5, None));

        let result = j
            .restore_before_block(5)
            .expect("non-empty journal restores");
        assert!(
            result.scalar_priors.is_none(),
            "all-tick-only rollback must return None scalar_priors (caller skips scalar write-back)"
        );
        assert_eq!(
            result.block, 5,
            "the popped delta's block (block 5) is the restore point — only block 5 had block >= target (5)"
        );
    }

    #[test]
    fn restore_returns_single_popped_scalar_delta_before_state() {
        // What: journal blocks 1 (Some, S0), 5 (None, tick-only), 10 (Some, S1).
        // Restoring before block 7 pops ONLY block 10 (block 5 and block 1 are
        // below the target and NOT popped) and must return
        // `scalar_priors: Some(S1)` — the pre-block-10 scalars, which equal
        // the post-block-5 scalars (block 5 was tick-only) = the scalar state
        // just before block 7.
        //
        // Why: pins the oldest-with-`Some` rule for the rolled-back range's
        // scalar priors. Here the range contains exactly ONE scalar-changing
        // delta (block 10), so its "before" IS the pre-target scalar state —
        // the rule is only distinguishable from a naive "first `Some`" when
        // the range holds TWO or more distinct-block scalar deltas (covered by
        // `restore_rolls_back_two_distinct_block_scalar_deltas_to_oldest`).
        let s0 = ScalarPriors {
            sqrt_price_x96_before: U256::from(100u64),
            liquidity_before: 10,
            tick_before: 0,
        };
        let s1 = ScalarPriors {
            sqrt_price_x96_before: U256::from(200u64),
            liquidity_before: 20,
            tick_before: 5,
        };

        let mut j = ReorgJournal::<V3BlockDelta>::new(8);
        j.push_delta(v3_delta(1, Some(s0)));
        j.push_delta(v3_delta(5, None));
        j.push_delta(v3_delta(10, Some(s1)));

        let result = j
            .restore_before_block(7)
            .expect("non-empty journal restores");
        assert_eq!(
            result.scalar_priors,
            Some(s1),
            "single scalar delta in the popped range (block 10's S1) is the pre-target state"
        );
        assert_eq!(
            result.block, 10,
            "the popped delta's block (block 10) is the restore point — only block 10 had block >= target (7); block 5 is below the target and is NOT popped"
        );
    }

    #[test]
    fn restore_rolls_back_two_distinct_block_scalar_deltas_to_oldest() {
        // What: journal has TWO scalar-changing deltas at DIFFERENT blocks — a
        // Swap at block 5 (prior = pre-Swap S0) and an in-range Mint at block 6
        // (prior = post-Swap S1). Restoring before block 5 pops BOTH and must
        // return S0 (the OLDEST popped scalar delta's before-state = the scalar
        // state just before the target), NOT S1 (the newer delta's before,
        // which equals the older delta's AFTER — mid-chain, wrong).
        //
        // Why: an in-range Mint/Burn is now a scalar-changing event (it
        // adjusts active liquidity), so reorg rollback across a Swap followed
        // by an in-range liquidity event is a real, reachable shape. The
        // old "newest-with-`Some`" rule returned S1 and silently left scalars
        // one event into the chain instead of at the pre-target state.
        let s0 = ScalarPriors {
            sqrt_price_x96_before: U256::from(100u64),
            liquidity_before: 10,
            tick_before: 0,
        };
        let s1 = ScalarPriors {
            sqrt_price_x96_before: U256::from(200u64),
            liquidity_before: 20,
            tick_before: 5,
        };

        let mut j = ReorgJournal::<V3BlockDelta>::new(8);
        j.push_delta(v3_delta(5, Some(s0))); // Swap @5
        j.push_delta(v3_delta(6, Some(s1))); // in-range Mint @6

        let result = j
            .restore_before_block(5)
            .expect("non-empty journal restores");
        assert_eq!(
            result.scalar_priors,
            Some(s0),
            "rollback across two distinct-block scalar deltas unwinds to the OLDEST before-state (S0), not the newer mint's S1"
        );
        assert_eq!(result.block, 5, "restore point is the oldest popped block");
    }

    #[test]
    fn restore_returns_none_when_newest_delta_is_tick_only_and_before_target() {
        // What: a journal whose newest delta (single tick-only at block 5) is
        // before the restore target (block 10). The no-op branch returns
        // `scalar_priors: None`.
        // Why: anchors the no-op branch (the `newest_block < block` case) for
        // the ADR-004 Option shape — ensures downstream callers see `None`
        // rather than panicking or substituting zero for scalars. The newest
        // delta is tick-only here so `None` holds either way; the
        // `restore_noop_when_newest_before_target_returns_no_priors` test
        // covers the case where the newest delta DOES carry scalars.
        let _ = (U128::ZERO, newly_initialized_tick()); // touch helpers to keep them live
        let mut j = ReorgJournal::<V3BlockDelta>::new(8);
        j.push_delta(v3_delta(5, None));

        let result = j
            .restore_before_block(10)
            .expect("non-empty journal restores");
        assert!(
            result.scalar_priors.is_none(),
            "early-return path must propagate scalar_priors: None from the newest delta"
        );
        assert_eq!(result.block, 5);
    }

    /// Helper: construct a `V3BlockDelta` with explicit scalars AND a tick
    /// prior, so the no-op regression tests below can prove the newest delta's
    /// priors are NOT propagated.
    fn v3_delta_with_tick(block: u64, scalars: ScalarPriors, tick_idx: i32) -> V3BlockDelta {
        V3BlockDelta {
            block,
            scalar_priors: Some(scalars),
            update_block_before: None,
            tick_data_block_before: None,
            tick_priors: vec![(tick_idx, newly_initialized_tick())],
        }
    }

    /// Regression: a journal whose single delta (block 10) carries real scalar
    /// and tick priors. `restore_before_block(12)` (target past the newest)
    /// must be a TRUE no-op — return `scalar_priors: None` and empty
    /// `tick_priors` so the caller (`v3_restore_before_block`) writes nothing
    /// back and leaves the current (landed-at) state untouched.
    ///
    /// The no-op branch returning `newest.scalar_priors` and
    /// `newest.tick_priors` (the PRE-newest-delta state) is the corruption
    /// this pins: the caller reverse-applies them, silently rolling back a
    /// delta that landed BEFORE the reorg target. Mirrors the V2 bug fixed at
    /// line 317-323.
    #[test]
    fn restore_noop_when_newest_before_target_returns_no_priors() {
        let s1 = ScalarPriors {
            sqrt_price_x96_before: U256::from(200u64),
            liquidity_before: 20,
            tick_before: 5,
        };
        let mut j = ReorgJournal::<V3BlockDelta>::new(8);
        j.push_delta(v3_delta_with_tick(10, s1, 7));
        assert_eq!(j.len(), 1);

        let result = j
            .restore_before_block(12)
            .expect("non-empty journal restores");

        assert!(
            result.scalar_priors.is_none(),
            "no-op restore must NOT propagate the newest delta's scalar priors — they describe pre-newest state, not the current landed-at state"
        );
        assert!(
            result.tick_priors.is_empty(),
            "no-op restore must NOT propagate the newest delta's tick priors — reverse-applying them would roll back a delta that landed before the target"
        );
        assert_eq!(result.block, 10, "no-op: block is the newest delta's block");
        assert_eq!(j.len(), 1, "no-op: nothing popped");
    }

    /// Regression (multi-delta): deltas at blocks 5, 8, 12. Restoring before
    /// block 15 (past the newest) is a no-op — returns `None`/empty, not the
    /// pre-block-12 state. The current (post-block-12) state must survive.
    #[test]
    fn restore_noop_with_multi_delta_journal_below_target() {
        let s0 = ScalarPriors {
            sqrt_price_x96_before: U256::from(100u64),
            liquidity_before: 10,
            tick_before: 0,
        };
        let s1 = ScalarPriors {
            sqrt_price_x96_before: U256::from(200u64),
            liquidity_before: 20,
            tick_before: 5,
        };
        let s2 = ScalarPriors {
            sqrt_price_x96_before: U256::from(300u64),
            liquidity_before: 30,
            tick_before: 9,
        };
        let mut j = ReorgJournal::<V3BlockDelta>::new(8);
        j.push_delta(v3_delta(5, Some(s0)));
        j.push_delta(v3_delta(8, Some(s1)));
        j.push_delta(v3_delta_with_tick(12, s2, 7));

        let result = j
            .restore_before_block(15)
            .expect("non-empty journal restores");

        assert!(
            result.scalar_priors.is_none(),
            "multi-delta no-op must return None"
        );
        assert!(
            result.tick_priors.is_empty(),
            "multi-delta no-op must return empty tick priors"
        );
        assert_eq!(result.block, 12, "no-op: block is the newest delta's block");
        assert_eq!(j.len(), 3, "no-op: nothing popped");
    }

    /// V3 same-block coalesce preserves the EARLIEST pre-block scalar
    /// priors. A `push_delta` that wholesale-replaces the first Swap makes
    /// the recorded `scalar_priors` post-first-Swap; `restore_before_block`
    /// then returns post-first-Swap instead of pre-block.
    #[test]
    fn push_delta_same_block_coalesces_keeping_earliest_scalar_priors() {
        let pre_b = ScalarPriors {
            sqrt_price_x96_before: U256::from(100u64),
            liquidity_before: 10,
            tick_before: 0,
        };
        let post_first = ScalarPriors {
            sqrt_price_x96_before: U256::from(200u64),
            liquidity_before: 20,
            tick_before: 5,
        };
        let mut j = ReorgJournal::<V3BlockDelta>::new(8);
        j.push_delta(v3_delta(9, Some(pre_b)));
        // Same-block second Swap — coalesce must keep `pre_b` (earliest).
        assert!(j.push_delta(v3_delta(9, Some(post_first))));
        assert_eq!(j.len(), 1, "same-block V3 deltas coalesce to one entry");
        assert_eq!(
            j.deltas[0].scalar_priors,
            Some(pre_b),
            "coalesced scalar_priors is the earliest (pre-block) state, not post-first-Swap"
        );
    }

    /// End-to-end (public interface): pushing two same-block Swap
    /// deltas at block B with different scalars, then `restore_before_block(B)`
    /// must return the EARLIEST (pre-B) scalar priors — not post-first-Swap.
    /// Exercising the coalesce-then-restore path through the public
    /// `restore_before_block` API: the surrounding `push_delta_same_block_*`
    /// tests assert on the internal `deltas[0]` field, this one pins the
    /// *observable restored result* a caller would write back into pool state.
    ///
    /// V3 partial-delta note: the journal stores no post-swap "after" snapshot,
    /// so a reorg rolling block B out restores by *popping* the block-B delta
    /// and reverse-applying the returned `scalar_priors` to current state.
    /// Hence the target is `B` (not `B+1`, which would land past the newest and
    /// hit the no-op branch — leaving the post-second-Swap landed state).
    #[test]
    fn restore_after_same_block_double_swap_returns_pre_block_scalars() {
        // Registration (genesis) at block 5 — tick-only so it carries no scalar
        // priors and stays out of the scalar assertion; it survives the pop so
        // the journal models the realistic registration + block-B-swaps shape.
        let pre_b = ScalarPriors {
            sqrt_price_x96_before: U256::from(100u64),
            liquidity_before: 10,
            tick_before: 0,
        };
        // second Swap at block B records the post-first-Swap scalars as its
        // "before"; coalescing keeps the FIRST delta's priors, so these never
        // become the rolled-back row.
        let post_first = ScalarPriors {
            sqrt_price_x96_before: U256::from(200u64),
            liquidity_before: 20,
            tick_before: 5,
        };
        let mut j = ReorgJournal::<V3BlockDelta>::new(8);
        j.push_delta(v3_delta(5, None)); // genesis (tick-only) at block 5
        j.push_delta(v3_delta(9, Some(pre_b))); // first Swap at B=9 (priors = pre-B)
        j.push_delta(v3_delta(9, Some(post_first))); // second Swap at B: coalesces
        assert_eq!(j.len(), 2, "two distinct blocks: genesis(5) + coalesced(9)");

        // Reorg rolls block B out: restore to before block B (== 9).
        let result = j
            .restore_before_block(9)
            .expect("non-empty journal restores");
        assert_eq!(
            result.scalar_priors,
            Some(pre_b),
            "restored scalars must be pre-B (first-Swap priors), not post-first-Swap"
        );
        assert_eq!(result.block, 9, "restore point is the popped block-B delta");
        assert_eq!(j.len(), 1, "only the genesis delta survives the pop");
    }

    /// the earliest `Some` `scalar_priors` survives regardless of order
    /// (tick-only `None` never clobbers a `Some`; a `Some` followed by
    /// tick-only keeps the `Some`).
    #[test]
    fn push_delta_same_block_coalesce_scalar_priors_earliest_some_wins() {
        let s_pre = ScalarPriors {
            sqrt_price_x96_before: U256::from(111u64),
            liquidity_before: 11,
            tick_before: 1,
        };
        // tick-only(None) then scalar(Some): earliest Some wins.
        let mut j = ReorgJournal::<V3BlockDelta>::new(8);
        j.push_delta(v3_delta(7, None));
        j.push_delta(v3_delta(7, Some(s_pre)));
        assert_eq!(
            j.deltas[0].scalar_priors,
            Some(s_pre),
            "tick-only then scalar: earliest Some wins"
        );
        // scalar(Some) then tick-only(None): Some survives (None must not overwrite).
        let mut j2 = ReorgJournal::<V3BlockDelta>::new(8);
        j2.push_delta(v3_delta(7, Some(s_pre)));
        j2.push_delta(v3_delta(7, None));
        assert_eq!(
            j2.deltas[0].scalar_priors,
            Some(s_pre),
            "scalar then tick-only: earliest Some survives, not clobbered by None"
        );
    }

    /// same-block `tick_priors` coalesce accumulates with
    /// oldest-wins de-dupe — a tick modified by both deltas keeps the EARLIER
    /// (previous) delta's prior (the pre-block tick state).
    #[test]
    fn push_delta_same_block_coalesces_tick_priors_oldest_wins() {
        let scalars = || ScalarPriors {
            sqrt_price_x96_before: U256::from(1u64),
            liquidity_before: 1,
            tick_before: 0,
        };
        // First delta: tick 60 prior = pre-block gross 100.
        let first = V3BlockDelta {
            block: 9,
            scalar_priors: Some(scalars()),
            update_block_before: None,
            tick_data_block_before: None,
            tick_priors: vec![(
                60,
                TickBefore {
                    liquidity_gross_before: Some(U128::from(100)),
                    liquidity_net_before: 100,
                    block_before: 5,
                },
            )],
        };
        // Second same-block delta: tick 60 prior = mid-block gross 500, plus
        // tick 120 (newly initialized).
        let second = V3BlockDelta {
            block: 9,
            scalar_priors: Some(ScalarPriors {
                sqrt_price_x96_before: U256::from(2u64),
                liquidity_before: 2,
                tick_before: 2,
            }),
            update_block_before: None,
            tick_data_block_before: None,
            tick_priors: vec![
                (
                    60,
                    TickBefore {
                        liquidity_gross_before: Some(U128::from(500)),
                        liquidity_net_before: 500,
                        block_before: 9,
                    },
                ),
                (
                    120,
                    TickBefore {
                        liquidity_gross_before: None,
                        liquidity_net_before: 0,
                        block_before: 0,
                    },
                ),
            ],
        };
        let mut j = ReorgJournal::<V3BlockDelta>::new(8);
        j.push_delta(first);
        j.push_delta(second);
        assert_eq!(j.len(), 1);
        assert_eq!(j.deltas[0].scalar_priors, Some(scalars()));
        let by_tick: std::collections::HashMap<i32, &TickBefore> = j.deltas[0]
            .tick_priors
            .iter()
            .map(|(t, b)| (*t, b))
            .collect();
        assert_eq!(by_tick.len(), 2, "both distinct ticks kept");
        assert_eq!(
            by_tick[&60].liquidity_gross_before,
            Some(U128::from(100)),
            "tick 60 prior is the earliest (pre-block) value, oldest-wins"
        );
        assert_eq!(
            by_tick[&60].block_before, 5,
            "tick 60 prior carries the earliest row's stamp, oldest-wins"
        );
        assert!(
            by_tick.contains_key(&120),
            "tick 120 (only in second delta) carried through"
        );
    }
}

/// Two-stamp rule: a Swap-style delta records both clock before-
/// values; restoring before it returns them so the caller rewinds the
/// price AND liquidity clocks to their exact pre-target values.
#[expect(clippy::expect_used)]
#[test]
fn restore_returns_clock_priors_for_scalar_delta() {
    let mut j = ReorgJournal::<V3BlockDelta>::new(8);
    j.push_delta(V3BlockDelta {
        block: 7,
        scalar_priors: None,
        update_block_before: Some(5),
        tick_data_block_before: Some(6),
        tick_priors: vec![],
    });
    let result = j
        .restore_before_block(7)
        .expect("non-empty journal restores");
    assert_eq!(result.update_block_before, Some(5));
    assert_eq!(result.tick_data_block_before, Some(6));
}

/// same-block coalesce keeps the EARLIEST clock priors (previous
/// wins), mirroring the scalar-prior oldest-wins rule.
#[test]
fn push_delta_same_block_coalesces_clock_priors_oldest_wins() {
    let mut j = ReorgJournal::<V3BlockDelta>::new(8);
    // Earliest: clock priors 3/4; later same block: clock priors 5/6.
    j.push_delta(V3BlockDelta {
        block: 9,
        scalar_priors: None,
        update_block_before: Some(3),
        tick_data_block_before: Some(4),
        tick_priors: vec![],
    });
    j.push_delta(V3BlockDelta {
        block: 9,
        scalar_priors: None,
        update_block_before: Some(5),
        tick_data_block_before: Some(6),
        tick_priors: vec![],
    });
    assert_eq!(j.len(), 1, "same-block deltas coalesce");
    assert_eq!(
        j.deltas[0].update_block_before,
        Some(3),
        "earliest price prior wins"
    );
    assert_eq!(
        j.deltas[0].tick_data_block_before,
        Some(4),
        "earliest liq prior wins"
    );
}

/// restore across a tick-only delta (no clock prior) keeps the
/// older scalar delta's clock priors — the pre-target clock state.
#[expect(clippy::expect_used)]
#[test]
fn restore_keeps_oldest_clock_prior_when_newest_delta_is_tick_only() {
    let mut j = ReorgJournal::<V3BlockDelta>::new(8);
    j.push_delta(V3BlockDelta {
        block: 5,
        scalar_priors: None,
        update_block_before: Some(4),
        tick_data_block_before: Some(4),
        tick_priors: vec![],
    });
    j.push_delta(V3BlockDelta {
        block: 6,
        scalar_priors: None,
        update_block_before: None, // tick-only: price clock untouched
        tick_data_block_before: Some(5),
        tick_priors: vec![],
    });
    // Restore before 6 pops block 6 (and only 6), returning its priors:
    // price None (not advanced by 6) → caller leaves price clock as-is;
    // liquidity Some(5) → caller rewinds liquidity clock to 5.
    let result = j
        .restore_before_block(6)
        .expect("non-empty journal restores");
    assert_eq!(result.update_block_before, None);
    assert_eq!(result.tick_data_block_before, Some(5));
}

// ---------------------------------------------------------------------------
// Property-based tests
// ---------------------------------------------------------------------------

#[expect(clippy::expect_used)]
#[cfg(test)]
mod proptests {
    use super::*;
    use alloy::primitives::aliases::U112;
    use proptest::prelude::*;

    /// A faithful model that tracks exactly the same state as the journal — a
    /// bounded list subject to same-block replacement, discards, restores, and
    /// `max_depth` eviction. Mirrors the landed-at semantics:
    /// genesis + `*_after`, `restore` lands at the largest delta below target,
    /// `discard` no-ops when earliest >= target and errors when newest < target.
    struct Model {
        deltas: Vec<V2BlockDelta>,
        max_depth: usize,
    }

    impl Model {
        fn new(max_depth: usize) -> Self {
            Self {
                deltas: Vec::new(),
                max_depth,
            }
        }

        /// Mirror the journal's `push_delta` semantics exactly.
        fn push_delta(&mut self, delta: V2BlockDelta) -> bool {
            if let Some(last) = self.deltas.last() {
                if delta.block < last.block {
                    return false;
                }
                if delta.block == last.block {
                    let len = self.deltas.len();
                    self.deltas[len - 1] = delta;
                    return true;
                }
            }
            self.deltas.push(delta);
            // Enforce max_depth eviction (matching journal's pop-front).
            while self.deltas.len() > self.max_depth {
                self.deltas.remove(0);
            }
            true
        }

        /// Mirror the journal's `discard_before_block` landed-at semantics.
        /// Returns `Ok(true)` if the journal call should proceed (and mutate),
        /// `Ok(false)` if it's a no-op (earliest >= target), `Err(())` if it
        /// would error (newest < target).
        fn discard_before_block(&mut self, block: u64) -> Result<bool, ()> {
            if self.deltas.is_empty() {
                return Ok(false); // no-op
            }
            let earliest = self.deltas[0].block;
            if earliest >= block {
                return Ok(false); // no-op
            }
            let len = self.deltas.len();
            let newest = self.deltas[len - 1].block;
            if newest < block {
                return Err(()); // would remove all — error
            }
            self.deltas.retain(|d| d.block >= block);
            Ok(true)
        }

        /// Mirror the journal's `restore_before_block` landed-at semantics.
        /// Returns `Some((r0, r1, blk))` on the Ok paths (no-op returns newest
        /// after; rollback returns new-newest after), `None` if the journal
        /// would error (empty, or target at/before genesis).
        fn restore_before_block(&mut self, block: u64) -> Option<(U112, U112, u64)> {
            if self.deltas.is_empty() {
                return None;
            }
            let len = self.deltas.len();
            let newest = &self.deltas[len - 1];
            let newest_block = newest.block;
            if newest_block < block {
                // No-op: return the current (landed-at newest) after-values.
                return Some((newest.reserve0_after, newest.reserve1_after, newest_block));
            }
            // newest >= block: there's something to pop. Earliest at/after
            // target → no state before it → error (None).
            let earliest = self.deltas[0].block;
            if earliest >= block {
                return None;
            }
            // Pop all at/after target; the new newest is the landed-at state.
            while self.deltas.last().map(|d| d.block) >= Some(block) {
                self.deltas.pop();
            }
            let landed = self
                .deltas
                .last()
                .expect("earliest < block guarantees a survivor");
            Some((landed.reserve0_after, landed.reserve1_after, landed.block))
        }
    }

    /// Operations that can be applied to a journal.
    #[derive(Clone, Debug)]
    enum Op {
        /// Push a transition delta at `block`. `r0_before`/`r1_before` are the
        /// pre-update reserves; `r0_after`/`r1_after` the landed-at reserves.
        Push {
            block: u64,
            r0_before: u64,
            r1_before: u64,
            r0_after: u64,
            r1_after: u64,
        },
        /// Discard deltas before the given block.
        DiscardBefore { block: u64 },
        /// Restore to before the given block. Only performed when the model
        /// says it's valid (won't error).
        RestoreBefore { block: u64 },
    }

    fn op_strategy() -> impl Strategy<Value = Op> {
        prop_oneof![
            (
                1u64..=100u64,
                0u64..=1000u64,
                0u64..=1000u64,
                0u64..=1000u64,
                0u64..=1000u64
            )
                .prop_map(|(block, r0b, r1b, r0a, r1a)| Op::Push {
                    block,
                    r0_before: r0b,
                    r1_before: r1b,
                    r0_after: r0a,
                    r1_after: r1a,
                }),
            (1u64..=100u64).prop_map(|block| Op::DiscardBefore { block }),
            (1u64..=100u64).prop_map(|block| Op::RestoreBefore { block }),
        ]
    }

    proptest! {
        /// After any sequence of valid operations, the journal's contents
        /// should match the model's exact state.
        #[test]
        fn journal_matches_model_after_ops(
            ops in proptest::collection::vec(op_strategy(), 0..100),
            max_depth in 1usize..=16,
        ) {
            let mut journal = ReorgJournal::<V2BlockDelta>::new(max_depth);
            let mut model = Model::new(max_depth);

            for op in &ops {
                match op {
                    Op::Push { block, r0_before, r1_before, r0_after, r1_after } => {
                        let d = V2BlockDelta {
                            block: *block,
                            reserve0_before: U112::from(*r0_before),
                            reserve1_before: U112::from(*r1_before),
                            reserve0_after: U112::from(*r0_after),
                            reserve1_after: U112::from(*r1_after),
                        };
                        let journal_accepted = journal.push_delta(d.clone());
                        let model_accepted = model.push_delta(d);
                        assert_eq!(journal_accepted, model_accepted,
                            "push_delta acceptance mismatch at block {block}");
                    }

                    Op::DiscardBefore { block } => {
                        match model.discard_before_block(*block) {
                            Ok(_) => {
                                // Model says Ok (no-op or mutate); journal must also be Ok.
                                journal.discard_before_block(*block)
                                    .expect("journal discard must be Ok when model says Ok");
                            }
                            Err(()) => {
                                // Model says error — journal must error too.
                                assert!(journal.discard_before_block(*block).is_err(),
                                    "journal discard must error when model says error");
                            }
                        }
                    }

                    Op::RestoreBefore { block } => {
                        match model.restore_before_block(*block) {
                            Some(expected) => {
                                let got = journal.restore_before_block(*block)
                                    .expect("journal restore must be Ok when model says Ok");
                                assert_eq!(got.0, expected.0,
                                    "restore reserve0 mismatch at block {block}");
                                assert_eq!(got.1, expected.1,
                                    "restore reserve1 mismatch at block {block}");
                                assert_eq!(got.2, expected.2,
                                    "restore block mismatch at block {block}");
                            }
                            None => {
                                assert!(journal.restore_before_block(*block).is_err(),
                                    "journal restore must error when model says error");
                            }
                        }
                    }
                }

                // After every operation: verify journal contents match model exactly.
                assert_eq!(
                    journal.len(),
                    model.deltas.len(),
                    "length mismatch after op {op:?}: journal={}, model={}",
                    journal.len(),
                    model.deltas.len(),
                );

                // Verify block ordering is strictly increasing.
                let delta_blocks: Vec<u64> = model.deltas.iter().map(|d| d.block).collect();
                for w in delta_blocks.windows(2) {
                    assert!(w[0] < w[1], "non-monotonic blocks: {} then {}", w[0], w[1]);
                }

                // Verify journal entries match model entries field-by-field.
                for (i, expected) in model.deltas.iter().enumerate() {
                    assert_eq!(journal.deltas[i].block, expected.block, "block mismatch at index {i}");
                    assert_eq!(journal.deltas[i].reserve0_before, expected.reserve0_before, "reserve0_before mismatch at index {i}");
                    assert_eq!(journal.deltas[i].reserve1_before, expected.reserve1_before, "reserve1_before mismatch at index {i}");
                    assert_eq!(journal.deltas[i].reserve0_after, expected.reserve0_after, "reserve0_after mismatch at index {i}");
                    assert_eq!(journal.deltas[i].reserve1_after, expected.reserve1_after, "reserve1_after mismatch at index {i}");
                }
            }
        }

        /// After a sequence of pushes (genesis + transitions), restoring to any
        /// non-first delta's block lands at the PREVIOUS delta and returns its
        /// landed-at (after) values + its block. Restoring to the first (genesis)
        /// block errors (no state before registration).
        #[test]
        fn restore_lands_at_previous_delta_after_values(
            deltas in proptest::collection::vec(
                (1u64..=50u64, 0u64..=1000u64, 0u64..=1000u64),
                1..20,
            ),
        ) {
            // Build a monotonic sequence of deltas with distinct before/after.
            // First push is genesis; subsequent pushes are transitions whose
            // after-values derive from their block (so they're trackable).
            let mut ordered: Vec<V2BlockDelta> = Vec::new();
            for (block, _r0, _r1) in &deltas {
                if let Some(last) = ordered.last() {
                    if *block <= last.block {
                        continue; // skip non-monotonic (incl. same-block, which
                                  // the journal replaces — keep it simple here)
                    }
                }
                let after0 = U112::from(*block) * U112::from(7u64);
                let after1 = U112::from(*block) * U112::from(11u64);
                let before0 = ordered.last().map_or(after0, |d| d.reserve0_after);
                let before1 = ordered.last().map_or(after1, |d| d.reserve1_after);
                ordered.push(V2BlockDelta {
                    block: *block,
                    reserve0_before: before0,
                    reserve1_before: before1,
                    reserve0_after: after0,
                    reserve1_after: after1,
                });
            }

            if ordered.is_empty() {
                return Ok(());
            }

            let max_depth = 8;
            let mut journal = ReorgJournal::<V2BlockDelta>::new(max_depth);
            for d in &ordered {
                journal.push_delta(d.clone());
            }

            // Only deltas surviving max_depth eviction are in the journal.
            let in_journal: Vec<&V2BlockDelta> = if ordered.len() > max_depth {
                ordered.iter().skip(ordered.len() - max_depth).collect()
            } else {
                ordered.iter().collect()
            };

            if in_journal.len() < 2 {
                return Ok(());
            }

            // For each non-first entry, restore(block) lands at the previous
            // entry and returns its after-values + block.
            for window in in_journal.windows(2) {
                let prev = window[0];
                let entry = window[1];
                let target = entry.block;

                let mut j = journal.clone();
                let (r0, r1, blk) = j.restore_before_block(target)
                    .expect("restore must land at previous delta");

                prop_assert_eq!(r0, prev.reserve0_after);
                prop_assert_eq!(r1, prev.reserve1_after);
                prop_assert_eq!(blk, prev.block);
            }

            // Restoring to the journal's first (genesis) delta's block errors:
            // no state exists before registration (decision 3).
            let genesis_block = in_journal[0].block;
            let mut j = journal.clone();
            prop_assert!(j.restore_before_block(genesis_block).is_err());
        }

        /// The journal never exceeds max_depth entries.
        #[test]
        fn journal_never_exceeds_max_depth(
            deltas in proptest::collection::vec(
                (1u64..=100u64, 0u64..=1000u64, 0u64..=1000u64),
                0..200,
            ),
            max_depth in 1usize..=8,
        ) {
            let mut journal = ReorgJournal::<V2BlockDelta>::new(max_depth);
            let mut current_block = 0u64;

            for (i, (block, r0, r1)) in deltas.iter().copied().enumerate() {
                // Ensure monotonic progression.
                let effective_block = if block <= current_block {
                    current_block
                } else {
                    block
                };
                current_block = effective_block;

                journal.push_delta(V2BlockDelta {
                    block: effective_block,
                    reserve0_before: U112::from(r0),
                    reserve1_before: U112::from(r1),
                    reserve0_after: U112::from(r0),
                    reserve1_after: U112::from(r1),
                });

                prop_assert!(
                    journal.len() <= max_depth,
                    "journal exceeded max_depth at step {i}: len={}, max_depth={}",
                    journal.len(),
                    max_depth,
                );

                // Blocks are strictly increasing.
                let blocks: Vec<u64> = journal.deltas.iter().map(|d| d.block).collect();
                for w in blocks.windows(2) {
                    prop_assert!(w[0] < w[1]);
                }
            }
        }
    }
}
