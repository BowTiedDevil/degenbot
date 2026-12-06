//! V4 concentrated-liquidity pool state — the single BotState-owned home for
//! V4 pool data (ADR-003). Supersedes the engine-side `V4PoolState` that lived
//! in `solvers/v4_block_engine.rs`; that engine's path/solve subsystem is
//! deleted as orphan dead code (the unified `ArbitrageEngine` already handles V4
//! paths via `HopType::V4` in its `register_path`/`solve_path`).
//!
//! V4 shares identical concentrated liquidity math with V3 (same tick structure, same
//! `sqrtPriceX96`, same liquidity tracking). The `build_int_v4_sequence`
//! produces the same `IntV3TickRangeSequence` the V3 path solver consumes.

use hashbrown::{HashMap, HashSet};
use std::sync::Arc;

use alloy::primitives::{Address, I256, U160, U256};

use crate::families::concentrated_liquidity::state_journal;
use crate::families::concentrated_liquidity::state_mutation;
use crate::families::concentrated_liquidity::state_seeding;
use crate::families::concentrated_liquidity::state_walk::{self, TickRangeCache};
use crate::families::liquidity_event::LiquidityEvent;
use crate::sim::tick_fetch::TickWordSource;
use crate::state::int_v3_hop::IntV3TickRangeSequence;
use crate::state::state_history::{
    JournalError, ReorgJournal, ReorgPoolState, ScalarPriors, V3BlockDelta,
};
use crate::state::tick_bitmap::gen_ticks_iter;
use crate::state::v3_state::{
    PoolTickCoverage, RegistrationLifecycle, SimulateSwapError, V3SwapOutcome,
};
use crate::TickInfo;
use degenbot_decoders::v4_swap_decoder::V4PoolId;
use degenbot_math::concentrated_liquidity::swap_math::compute_swap_step_v4;
use degenbot_math::concentrated_liquidity::tick_math::{
    get_sqrt_ratio_at_tick_internal, get_tick_at_sqrt_ratio_internal,
};

// ---------------------------------------------------------------------------
// Hook permissions — the ONE interpretation of a hook address's low 16 bits
// ---------------------------------------------------------------------------

/// A V4 hook permission: one bit of a hook contract address's low 16 bits
/// (Uniswap v4-core `Hooks.sol`).
///
/// This table is the workspace's single interpretation of the bitmask — which
/// bit names which permission, and which of them can change a swap's amounts.
/// The registration gate's grant, the simulation caveat, and the Python driver
/// (through the `PyO3` seam's `Pool.active_hook_permissions` /
/// `Pool.amount_modifying_hook_permissions`) all read their answers here, so no
/// consumer keeps a second copy of the mask to drift from.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum HookPermission {
    AfterRemoveLiquidityReturnsDelta = 0,
    AfterAddLiquidityReturnsDelta = 1,
    AfterSwapReturnsDelta = 2,
    BeforeSwapReturnsDelta = 3,
    AfterDonate = 4,
    BeforeDonate = 5,
    AfterSwap = 6,
    BeforeSwap = 7,
    AfterRemoveLiquidity = 8,
    BeforeRemoveLiquidity = 9,
    AfterAddLiquidity = 10,
    BeforeAddLiquidity = 11,
    AfterInitialize = 12,
    BeforeInitialize = 13,
}

impl HookPermission {
    /// The table, ascending by bit.
    pub const ALL: [Self; 14] = [
        Self::AfterRemoveLiquidityReturnsDelta,
        Self::AfterAddLiquidityReturnsDelta,
        Self::AfterSwapReturnsDelta,
        Self::BeforeSwapReturnsDelta,
        Self::AfterDonate,
        Self::BeforeDonate,
        Self::AfterSwap,
        Self::BeforeSwap,
        Self::AfterRemoveLiquidity,
        Self::BeforeRemoveLiquidity,
        Self::AfterAddLiquidity,
        Self::BeforeAddLiquidity,
        Self::AfterInitialize,
        Self::BeforeInitialize,
    ];

    /// The permission's flag bit (`1 << 0` .. `1 << 13`).
    #[must_use]
    pub const fn bit(self) -> u16 {
        1 << self as u8
    }

    /// The v4-core flag name, which is also the seam's spelling of it.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::AfterRemoveLiquidityReturnsDelta => "AFTER_REMOVE_LIQUIDITY_RETURNS_DELTA",
            Self::AfterAddLiquidityReturnsDelta => "AFTER_ADD_LIQUIDITY_RETURNS_DELTA",
            Self::AfterSwapReturnsDelta => "AFTER_SWAP_RETURNS_DELTA",
            Self::BeforeSwapReturnsDelta => "BEFORE_SWAP_RETURNS_DELTA",
            Self::AfterDonate => "AFTER_DONATE",
            Self::BeforeDonate => "BEFORE_DONATE",
            Self::AfterSwap => "AFTER_SWAP",
            Self::BeforeSwap => "BEFORE_SWAP",
            Self::AfterRemoveLiquidity => "AFTER_REMOVE_LIQUIDITY",
            Self::BeforeRemoveLiquidity => "BEFORE_REMOVE_LIQUIDITY",
            Self::AfterAddLiquidity => "AFTER_ADD_LIQUIDITY",
            Self::BeforeAddLiquidity => "BEFORE_ADD_LIQUIDITY",
            Self::AfterInitialize => "AFTER_INITIALIZE",
            Self::BeforeInitialize => "BEFORE_INITIALIZE",
        }
    }

    /// Whether a hook holding this permission can change a swap's AMOUNTS.
    ///
    /// The four swap-position bits can return a delta the caller would have to
    /// settle, so standard concentrated-liquidity math cannot model such a
    /// pool: it is excluded from SOLVING (ADR-037), its simulations carry
    /// `Caveats::HOOKED_POOL`, and a hypothetical read over it is refused.
    #[must_use]
    pub const fn is_amount_modifying(self) -> bool {
        self.bit() & AMOUNT_MODIFYING_HOOK_MASK != 0
    }
}

/// `Hooks.sol`'s `ALL_HOOK_MASK`: bits 0..=13 are permissions, bits 14 and 15
/// are not part of any permission set.
pub const ALL_HOOK_MASK: u16 = (1 << 14) - 1;

/// Bitmask of the permissions that can change a swap's amounts — the four
/// swap-position bits. Every "amount-modifying" answer derives from this one
/// constant.
pub const AMOUNT_MODIFYING_HOOK_MASK: u16 = HookPermission::BeforeSwap.bit()
    | HookPermission::AfterSwap.bit()
    | HookPermission::BeforeSwapReturnsDelta.bit()
    | HookPermission::AfterSwapReturnsDelta.bit();

/// The permission bitmask a hook address carries: its bytes `[18..20]`, read
/// big-endian. The address is the truth; the mask is always derived from it,
/// never carried beside it.
#[must_use]
pub fn derive_hook_flags(hook_address: Address) -> u16 {
    u16::from_be_bytes([hook_address[18], hook_address[19]])
}

/// The permissions a 16-bit flag word sets, ascending by bit.
#[must_use]
pub fn hook_permissions(flags: u16) -> Vec<HookPermission> {
    HookPermission::ALL
        .into_iter()
        .filter(|permission| flags & permission.bit() != 0)
        .collect()
}

/// The amount-modifying permissions a 16-bit flag word sets.
#[must_use]
pub fn amount_modifying_hook_permissions(flags: u16) -> Vec<HookPermission> {
    hook_permissions(flags)
        .into_iter()
        .filter(|permission| permission.is_amount_modifying())
        .collect()
}

/// Whether a hook address carries any amount-modifying permission bit.
#[must_use]
pub fn has_amount_modifying_hook(hooks: Address) -> bool {
    derive_hook_flags(hooks) & AMOUNT_MODIFYING_HOOK_MASK != 0
}

/// V4 dynamic-fee flag. A pool whose `fee` is EXACTLY `0x0080_0000` charges
/// whatever its hook charges: the sentinel is not a price. Such a pool is
/// ADMITTED (F1) and its search-time fee is the last measured hook charge per
/// direction ([`crate::state::v4_hook_fee::HookFeeRecord`]); a direction with no
/// record is not searchable, never searched at fee 0.
///
/// Upstream: Uniswap v4-core `LPFeeLibrary.sol:15`
/// (`uint24 constant DYNAMIC_FEE_FLAG = 0x800000`) and `isDynamicFee`, which
/// tests exact EQUALITY (`self == DYNAMIC_FEE_FLAG`) — the flag is a sentinel
/// value, never a mask. Two facts follow: a static fee sharing the high bit
/// (e.g. `0x800001`) is NOT dynamic, and no static pool can hold the sentinel
/// (`MAX_LP_FEE = 1_000_000 < 0x800000`).
pub const V4_DYNAMIC_FEE_FLAG: u32 = 0x0080_0000;

// ---------------------------------------------------------------------------
// V4 pool key
// ---------------------------------------------------------------------------

/// Identifies a V4 pool immutably (matches V4's `PoolKey` struct).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct V4PoolKey {
    pub currency0: Address,
    pub currency1: Address,
    pub fee: u32,
    pub tick_spacing: i32,
    /// The hook contract. Its low 16 bits ARE the permission mask:
    /// [`derive_hook_flags`] decodes them on demand and no struct carries the
    /// mask beside this address. Amount-modifying hooks (`& 0xCC != 0`,
    /// ADR-037) still admit — such pools register with `Caveats::HOOKED_POOL`
    /// on every simulation, are ranked by the standard-math walk at their
    /// measured hook charge, and are re-quoted black-box at a finalist.
    pub hooks: Address,
}

// ---------------------------------------------------------------------------
// Buffered liquidity update for unregistered V4 pools
// ---------------------------------------------------------------------------

/// A buffered `ModifyLiquidity` event for an unregistered V4 pool awaiting
/// registration. V4 uses a single `ModifyLiquidity` event covering both Mint
/// (positive delta) and Burn (negative delta).
#[derive(Clone, Debug)]
pub struct BufferedV4LiquidityUpdate {
    pub tick_lower: i32,
    pub tick_upper: i32,
    /// Signed liquidity delta, already narrowed to the `int128` bound v4-core
    /// enforces (`params.liquidityDelta.toInt128()`, which reverts outside it).
    /// The `int256` wire value narrows ONCE at the log decoder — the only
    /// fallible site — so nothing here round-trips through a wider type
    /// (ADR-082 D3).
    pub liquidity_delta: i128,
    pub block_number: u64,
}

impl LiquidityEvent for BufferedV4LiquidityUpdate {
    fn block_number(&self) -> u64 {
        self.block_number
    }
}

/// A buffered V4 `Swap` event awaiting application — either the
/// unregistered drop path (retained for symmetry) or the quarantine
/// deferral. Carries the scalar fields `apply_swap` mutates; no `tick_priors`
/// (the pump path passes `&[]`). The `(pool_manager, pool_id)` key lives on
/// the buffer, not here.
#[derive(Clone, Debug)]
pub struct BufferedV4SwapEvent {
    /// The post-swap `sqrtPriceX96`.
    pub sqrt_price_x96: U256,
    /// The post-swap active liquidity.
    pub liquidity: u128,
    /// The post-swap active tick.
    pub tick: i32,
    /// The block number of this event.
    pub block_number: u64,
}

impl LiquidityEvent for BufferedV4SwapEvent {
    fn block_number(&self) -> u64 {
        self.block_number
    }
}

/// A buffered V4 pool event — a `Swap` or a `ModifyLiquidity` update, unified
/// in one enum so the `LiquidityEventBuffer` preserves cross-type arrival order
/// within a block. The quarantine deferral routes BOTH variants through
/// the same gated drain, so the pin's `update_block` cannot outrun
/// `last_complete_block` regardless of event type (a live `Swap` alone would
/// otherwise advance `update_block` past the frontier while a same-block
/// `ModifyLiquidity` Burn stays retained → the 25647112 mismatch by exactly
/// the Burn's delta). V4 twin of `BufferedV3PoolEvent`.
#[derive(Clone, Debug)]
pub enum BufferedV4PoolEvent {
    /// A `ModifyLiquidity` (Mint/Burn-equivalent) update.
    Liquidity(BufferedV4LiquidityUpdate),
    /// A `Swap` (scalar update — does not touch `tick_data`).
    Swap(BufferedV4SwapEvent),
}

impl LiquidityEvent for BufferedV4PoolEvent {
    fn block_number(&self) -> u64 {
        match self {
            Self::Liquidity(u) => u.block_number,
            Self::Swap(s) => s.block_number,
        }
    }
}

// ---------------------------------------------------------------------------
// Registration params + swap update type
// ---------------------------------------------------------------------------

/// Parameters for registering a V4 pool with `BotState`.
#[derive(Clone, Debug)]
pub struct RegisterV4PoolParams {
    pub pool_manager: Address,
    pub pool_id: V4PoolId,
    pub pool_key: V4PoolKey,
    /// The `StateView` contract for the pool's tick-word reads (NOT the
    /// `PoolManager`). `Address::ZERO` when the registering path does not
    /// know one — such pools never build a chain read key.
    pub state_view: Address,
    /// The V4 pool's packed `slot0.protocolFee` (`uint24` — two 12-bit
    /// direction fees, `getZeroForOneFee | (getOneForZeroFee << 12)`).
    /// `PoolManager` `computeSwapStep` charges the COMBINED
    /// `calculateSwapFee(protocol_fee_dir, lp_fee)` pips, NOT `lp_fee` alone,
    /// so this MUST be threaded into the swap-step fee for byte-exact V4 hop
    /// outputs (the `CurrencyNotSettled` root cause — see the `sim_v4_swap_step_rounding`
    /// diagnosis, removed in the stale-docs cleanup `71ec78b2`). `0` for pools with
    /// no protocol fee set (swap fee == LP fee).
    pub protocol_fee: u32,
    pub sqrt_price_x96: U256,
    pub liquidity: u128,
    pub tick: i32,
    pub tick_data: HashMap<i32, TickInfo>,
    pub update_block: u64,
    /// The **liquidity** clock seed (two-stamp rule) — the block the
    /// supplied `tick_data` map is exact at. `None` (the default) falls back
    /// to [`Self::update_block`]. A fresh-read builder sets `update_block` to
    /// a HEAD slot0 read while `tick_data_block` stays at the DB liquidity
    /// snapshot block (V4 twin of `RegisterV3PoolParams::tick_data_block`).
    pub tick_data_block: Option<u64>,
    pub coverage: PoolTickCoverage,
    /// Sparse-tick backfill fetcher (stored on `V4PoolState` at registration;
    /// `None` for `Tracked` pools or when no Python fetcher was supplied).
    /// ADR-006 I/O trait object — same shape as V3.
    pub fetcher: Option<Arc<dyn TickWordSource>>,
    /// Checked tick-bitmap WORD positions the caller looked up on-chain at
    /// registration and found EMPTY — the V4 twin of
    /// `RegisterV3PoolParams::known_bitmap_words`. Seeded inline with the
    /// registration (Sparse pools only; `Tracked` pools ignore it, mirroring
    /// `mark_bitmap_words_known`'s no-op).
    pub known_bitmap_words: Vec<i32>,
}

impl Default for RegisterV4PoolParams {
    /// The fixture/struct-update base: fixture geometry is Uniswap-shaped,
    /// no `StateView` (the fixture pools never chain-read — their stored
    /// source, when any, ignores the key). PRODUCTION registrations must
    /// not rely on this — the door path resolves `state_view` from the
    /// deployment roster and the read descriptors from the built identity.
    fn default() -> Self {
        Self {
            pool_manager: Address::ZERO,
            pool_id: [0u8; 32],
            pool_key: V4PoolKey {
                currency0: Address::ZERO,
                currency1: Address::ZERO,
                fee: 500,
                tick_spacing: 10,
                hooks: Address::ZERO,
            },
            state_view: Address::ZERO,
            protocol_fee: 0,
            sqrt_price_x96: U256::from(1u128) << 96,
            liquidity: 0,
            tick: 0,
            tick_data: hashbrown::HashMap::new(),
            update_block: 0,
            tick_data_block: None,
            coverage: PoolTickCoverage::Sparse,
            fetcher: None,
            known_bitmap_words: Vec::new(),
        }
    }
}

/// Typed rejection from [`crate::BotState::register_v4_pool`].
///
/// Pool admission is a *correctness floor*: the solver's V3-concentrated-liquidity math assumes
/// no hook intervention, and a fixed fee. Per ADR-005 the standalone-core
/// target means a Rust consumer (no Python) must be protected, so the refusal
/// lives in the Rust core and surfaces at the `PyO3` seam as typed Python
/// exceptions (subclassing `ValueError` — a recoverable, per-candidate
/// decision) so Python classifies by type, not string matching.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RegisterV4PoolError {
    /// Pool carries an amount-modifying hook (`hook_flags & 0xCC != 0`).
    /// RESERVED since ADR-037: no raise site remains (hooked pools
    /// are admitted with a simulation caveat); kept so the `PyO3` error
    /// mapping stays stable.
    HookedPool { hook_flags: u16 },
    /// Pool uses a dynamic fee (`fee == 0x0080_0000`).
    /// RESERVED since F1: no raise site remains (the sentinel is admitted and
    /// priced from the measured per-direction hook charge); kept so the `PyO3`
    /// error mapping and the ledger's census vocabulary stay stable.
    DynamicFee { fee: u32 },
    /// Pool's static `fee` exceeds the `cmd_executor`'s 2-byte encoding limit
    /// (`fee >= degenbot_executor::encoders::V4_FEE_ENCODER_MAX`, i.e.
    /// `fee > 65_535`). Such a fee is V4-protocol-valid (`< 1 << 24`, not the
    /// dynamic-fee flag) but the executor encodes `fee` as `u16` in both
    /// `V4_SWAP_COMPACT` and `V4_SWAP_DYNAMIC`; any 3-hop composer hits
    /// `u16::try_from(fee).ok()?` and returns `None` → `encode-failed`. Such
    /// pools are also unprofitable (32%+ per swap). Rejected at admission
    /// , mirroring [`DynamicFee`], so they never enter the path
    /// graph.
    FeeExceedsEncoderLimit { fee: u32 },
    /// A pool with the same `(pool_manager, pool_id)` is already registered —
    /// a wiring/programming error, distinct from the two admission
    /// categories. Surfaces as a plain `PyValueError`.
    AlreadyRegistered {
        pool_manager: Address,
        pool_id: V4PoolId,
    },
    /// An out-of-spec field (`sqrt_price_x96` / `tick` / V4 `fee` /
    /// `tick_spacing`) — wraps a [`spec_bounds::SpecViolation`] from the
    /// validator helpers (`validate_sqrt_price` / `validate_tick` /
    /// `validate_v4_fee` / `validate_tick_spacing`); the four V4 spec checks
    /// fire together ahead of the hooked / dynamic-fee rejections. Mirrors
    /// the V2 (`RegisterV2PoolError::SpecViolation`) and V3
    /// (`RegisterV3PoolError::SpecViolation`) twins.
    SpecViolation(crate::state::spec_bounds::SpecViolation),
}

impl From<crate::state::spec_bounds::SpecViolation> for RegisterV4PoolError {
    fn from(v: crate::state::spec_bounds::SpecViolation) -> Self {
        Self::SpecViolation(v)
    }
}

/// Full V4 state overwrite applied by [`crate::BotState::sync_v4_pool_state`].
///
/// Groups the five mutable state fields so `sync_v4_pool_state` stays under
/// clippy's argument limit — the pool is identified separately by
/// `(pool_manager, pool_id)`.
#[derive(Clone, Debug)]
pub struct V4StateSync {
    /// New sqrt price (Q64.96).
    pub sqrt_price_x96: U256,
    /// New active in-range liquidity.
    pub liquidity: u128,
    /// Current tick.
    pub tick: i32,
    /// Full tick-data overwrite (`liquidity_gross`/`liquidity_net`).
    pub tick_data: HashMap<i32, TickInfo>,
    /// Block number of this state update.
    pub update_block: u64,
}

/// A pre-decoded V4 Swap update for testing without log decoding.
#[derive(Clone, Debug)]
pub struct V4SwapUpdate {
    pub pool_manager: Address,
    pub pool_id: V4PoolId,
    pub sqrt_price_x96: U256,
    pub liquidity: u128,
    pub tick: i32,
    /// Stored as `Box<[(i32, TickInfo)]>` (read-only once applied): `apply_swap`
    /// takes `&[(i32, TickInfo)]`, so the boxed slice drops the unused `Vec`
    /// capacity field.
    pub tick_priors: Box<[(i32, TickInfo)]>,
}

// ---------------------------------------------------------------------------
// V4 pool state
// ---------------------------------------------------------------------------

/// Immutable V4 registration identity (ADR-005 identity slice).
///
/// Pure registration data — the pool manager, on-chain `pool_id`, the V4
/// pool key (`currency0/currency1/fee/tick_spacing/hooks`), and the
/// `StateView` contract the pool's tick-word reads target. Set once at
/// `register_v4_pool` and never mutated. Mirrors `V3PoolIdentity`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct V4PoolIdentity {
    pub pool_manager: Address,
    pub pool_id: V4PoolId,
    pub pool_key: V4PoolKey,
    /// The `StateView` contract exposing `getTickBitmap`/`getTickLiquidity`
    /// (NOT the `PoolManager`) — the tick-word read target.
    /// [`Address::ZERO`] when the registering path does not know one (the
    /// raw registration with no `StateView` deployment); such pools never
    /// build a chain read key (their stored source ignores the key).
    pub state_view: Address,
}

/// V4 concentrated-liquidity pool state owned by [`crate::BotState`].
/// Carries authoritative mutable state plus a per-pool reorg journal (same
/// `V3BlockDelta` shape — V4 `ModifyLiquidity` carries a signed liquidity
/// delta, but the journal records the same scalar + per-tick priors as V3).
/// Immutable identity lives on [`V4PoolIdentity`]; look it up via the
/// typed `BotState::pool_slice` lens.
#[derive(Debug)]
pub struct V4PoolState {
    // --- Mutable state (authoritative) ---
    pub sqrt_price_x96: U256,
    pub liquidity: u128,
    pub tick: i32,
    /// The **price** clock — see [`V3PoolState::update_block`] (V4 twin, two-
    /// ). Monotonic non-decreasing; a backward stamp outside a
    /// reorg panics.
    pub update_block: u64,
    /// The **liquidity** clock — see [`V3PoolState::tick_data_block`] (V4
    /// twin, two-stamp rule). Monotonic non-decreasing; a backward stamp
    /// outside a reorg panics.
    pub tick_data_block: u64,
    /// The frozen registration/seed block — the `update_block` at
    /// construction. Historical-replay guard (twin of
    /// [`V3PoolState::initial_state_block`]): an in-range liquidity event
    /// replayed at `block_number <= initial_state_block` must NOT adjust the
    /// active-liquidity scalar (the seed already reflects it). Frozen.
    pub initial_state_block: u64,
    /// Per-mutation nonce — see [`V3PoolState::state_nonce`] (V4 twin).
    pub state_nonce: u64,
    /// The per-pool registration lifecycle (V4 twin of
    /// `V3PoolState::registration_lifecycle`). `Quarantined` during
    /// `register_v4_pool`'s drain+pin+verify; `Live` thereafter.
    pub registration_lifecycle: RegistrationLifecycle,
    /// The packed V4 `slot0.protocolFee` (`uint24`) — two 12-bit direction
    /// fees. Used by [`crate::state::v4_state::v4_simulate_swap`] +
    /// [`V4PoolState::build_int_v4_sequence`] to compute the effective
    /// `calculateSwapFee(protocol_fee_dir, lp_fee)` charged by V4's
    /// `computeSwapStep`. The `CurrencyNotSettled` root cause (diagnosed in the
    /// `sim_v4_swap_step_rounding` write-up, removed in the stale-docs cleanup `71ec78b2`).
    pub protocol_fee: u32,

    /// Initialized ticks: tick index → (`liquidity_gross`, `liquidity_net`).
    pub tick_data: HashMap<i32, TickInfo>,
    pub coverage: PoolTickCoverage,

    /// The pinned snapshot seed (see `V3PoolState::snapshot_seed`).
    /// A copy of the registration `tick_data`, immutable across pump
    /// `ModifyLiquidity` events, retained so step-1 verify compares the seed
    /// vs on-chain@snapshot_block. `Some` only for `Tracked` pools; cleared by
    /// `take_v4_snapshot_seed` after step-1 verify.
    pub snapshot_seed: Option<HashMap<i32, TickInfo>>,

    /// The pinned **post-drain** `(tick_data, block)` pair (step-2 rolling-start
    /// race fix, V4 twin of `V3PoolState::post_drain_snapshot`). Captured
    /// atomically with `apply_buffer_v4`'s final drain by
    /// `pin_v4_post_drain_snapshot`, consumed once by
    /// `take_v4_post_drain_snapshot` for step-2 verify. The pair carries the
    /// frozen `tick_data` AND the `update_block` it was computed at; step-2
    /// verify compares against on-chain@**the pinned block**, not a
    /// start()-time `verify_backfill_block` constant (see
    /// `V3PoolState::post_drain_snapshot` for the full rationale). `Some` only
    /// for `Tracked` pools.
    pub post_drain_snapshot: Option<(HashMap<i32, TickInfo>, u64)>,

    /// Tick-bitmap word positions known to be fetched. See
    /// [`V3PoolState::known_bitmap_words`] — V4 shares the same sparse
    /// miss-detection discipline (ADR-005 sparse-map feature parity).
    pub known_bitmap_words: HashSet<i32>,

    /// The sparse-tick backfill fetcher (ADR-006 I/O trait object). Set once
    /// at `register_v4_pool`; the fetch+retry loop in
    /// `calculate_tokens_out_with_fetch` / `simulate_*_with_fetch` clones
    /// this `Arc` out and calls it on a `MissingTickWord` miss. `None` for
    /// `Tracked` pools (complete tick data) or when no Python fetcher was
    /// supplied at registration.
    pub fetcher: Option<Arc<dyn TickWordSource>>,

    /// Reorg journal — scalar priors + per-tick priors for rollback (V4 uses
    /// the same `V3BlockDelta` shape; `tick_priors` store `ModifyLiquidity` reversal
    /// data).
    pub journal: ReorgJournal<V3BlockDelta>,

    cached_tick_ranges: parking_lot::Mutex<TickRangeCache>,
}

impl Clone for V4PoolState {
    fn clone(&self) -> Self {
        Self {
            sqrt_price_x96: self.sqrt_price_x96,
            liquidity: self.liquidity,
            tick: self.tick,
            update_block: self.update_block,
            tick_data_block: self.tick_data_block,
            initial_state_block: self.initial_state_block,
            state_nonce: self.state_nonce,
            registration_lifecycle: self.registration_lifecycle,
            protocol_fee: self.protocol_fee,
            tick_data: self.tick_data.clone(),
            coverage: self.coverage,
            known_bitmap_words: self.known_bitmap_words.clone(),
            fetcher: self.fetcher.clone(),
            journal: self.journal.clone(),
            // Clones (e.g. `registered_pools_snapshot()`) do NOT carry the pinned seed or
            // the pinned post-drain snapshot (step-2 race fix — see
            // V3PoolState::Clone).
            snapshot_seed: None,
            post_drain_snapshot: None,
            cached_tick_ranges: parking_lot::Mutex::new(TickRangeCache::default()),
        }
    }
}

impl V4PoolState {
    /// Directional swap viability — the V4 twin of
    /// [`V3PoolState::swap_is_viable`] (same O(1) extremes check); the verb
    /// lives once in the concentrated liquidity family state module
    /// (`families/concentrated_liquidity/state_walk.rs`).
    #[must_use]
    pub fn swap_is_viable(&self, zero_for_one: bool) -> bool {
        state_walk::swap_is_viable(self, zero_for_one)
    }

    /// Word position holding `tick` (V3/V4-shared helper); the derivation
    /// lives once in the tick-word capability
    /// (`sim/tick_fetch/policy.rs`, GLOSSARY **Tick-word merge**).
    #[must_use]
    pub fn word_of(tick: i32, tick_spacing: i32) -> i32 {
        crate::sim::tick_fetch::word_of(tick, tick_spacing)
    }

    /// The first boundary bitmap word of a liquidity event whose sparse region
    /// this pool has not checked yet; `None` when every boundary word is known
    /// or the pool is `Tracked` (V4 twin of
    /// [`V3PoolState::unknown_boundary_word`]).
    #[must_use]
    pub fn unknown_boundary_word(
        &self,
        tick_lower: i32,
        tick_upper: i32,
        tick_spacing: i32,
    ) -> Option<i32> {
        state_seeding::unknown_boundary_word(self, tick_lower, tick_upper, tick_spacing)
    }

    /// Seed `known_bitmap_words` from the current `tick_data` keys' word
    /// positions. Unlike V3, registration seeds for every coverage; the
    /// shared verb (`families/concentrated_liquidity/state_seeding.rs`)
    /// leaves the coverage scope to the caller.
    pub fn seed_known_bitmap_words(&mut self, tick_spacing: i32) {
        state_seeding::seed_known_bitmap_words(self, tick_spacing);
    }

    /// Monotonic advance of the **price** clock — see
    /// [`V3PoolState::advance_update_block`] (V4 twin, two-stamp rule); the
    /// verb lives once in the concentrated liquidity family state module
    /// (`families/concentrated_liquidity/state_walk.rs`).
    pub fn advance_update_block(&mut self, block: u64) {
        state_walk::advance_update_block(self, block);
    }

    /// Monotonic advance of the **liquidity** clock — see
    /// [`V3PoolState::advance_tick_data_block`] (V4 twin, two-stamp rule).
    pub fn advance_tick_data_block(&mut self, block: u64) {
        state_walk::advance_tick_data_block(self, block);
    }

    // `merge_tick_word` lives on the `ConcentratedLiquidityPoolMut` trait —
    // one body shared with `V3PoolState`. See
    // `impl ConcentratedLiquidityPoolMut for V4PoolState` in
    // `families/concentrated_liquidity/state_mutation.rs`.

    /// Construct from registration params with a journal of the given depth.
    #[must_use]
    pub fn from_params(
        params: RegisterV4PoolParams,
        journal_depth: usize,
    ) -> (V4PoolIdentity, V4PoolState) {
        let tick_spacing = params.pool_key.tick_spacing;
        let mut state = Self {
            sqrt_price_x96: params.sqrt_price_x96,
            liquidity: params.liquidity,
            tick: params.tick,
            update_block: params.update_block,
            // Two-stamp rule (V4 twin): price clock at `update_block`;
            // liquidity clock at `tick_data_block` when split, else the same
            // seed. The replay guard always keys on the PRICE seed block.
            tick_data_block: params.tick_data_block.unwrap_or(params.update_block),
            initial_state_block: params.update_block,
            state_nonce: 0,
            // ADR-close of the rolling-start direct-apply gap (V4 twin
            // of the V3 `from_params` change): `Tracked` pools start
            // `Quarantined` (no live event direct-applies before the two-step
            // verify; `mark_registration_live` is the sole transition to `Live`);
            // `Sparse` pools stay `Live`/direct-apply (no pin, no step-2
            // verify to protect — quarantining would re-raise the retained-tail
            // flush hazard at `set_live`).
            registration_lifecycle: state_seeding::registration_lifecycle_for(params.coverage),
            protocol_fee: params.protocol_fee,
            tick_data: params.tick_data,
            coverage: params.coverage,
            known_bitmap_words: HashSet::new(),
            fetcher: params.fetcher,
            journal: ReorgJournal::<V3BlockDelta>::new(journal_depth),
            snapshot_seed: None,
            post_drain_snapshot: None,
            cached_tick_ranges: parking_lot::Mutex::new(TickRangeCache::default()),
        };
        let identity = V4PoolIdentity {
            pool_manager: params.pool_manager,
            pool_id: params.pool_id,
            pool_key: params.pool_key,
            state_view: params.state_view,
        };
        // Seed the known-bitmap-word set from the tick_data keys for EVERY
        // coverage (mirrors `sync_tick_data_by_pool_id`). Seeding only for
        // `Sparse` leaves a `Tracked` inline seed (ADR-006 race closure)
        // relying on a later separate `update_tick_data` — the clobber the
        // closure removes. Seeding here makes the inline seed complete.
        state.seed_known_bitmap_words(tick_spacing);
        // Registration-supplied checked words (a caller's on-chain
        // checked-empty words) land in the same construction as the seed.
        state_seeding::seed_checked_bitmap_words(
            &mut state,
            &params.known_bitmap_words,
            params.coverage,
        );
        // pin the snapshot seed for Tracked pools so step-1 verify
        // compares the seed (not pump-mutated `tick_data`) against
        // on-chain@snapshot_block. Sparse pools have no complete seed.
        state.snapshot_seed = state_seeding::snapshot_seed_for(&state.tick_data, params.coverage);
        (identity, state)
    }

    // `apply_swap` + `apply_liquidity_update` live on the
    // `ConcentratedLiquidityPoolMut` trait — one body shared by V3 and V4.
    // See `impl ConcentratedLiquidityPoolMut for V4PoolState` in
    // `families/concentrated_liquidity/state_mutation.rs`.

    /// Invalidate the cached tick ranges (call after any state mutation) —
    /// the verb lives once in the concentrated liquidity family state module
    /// (`families/concentrated_liquidity/state_walk.rs`).
    pub fn invalidate_tick_range_cache(&self) {
        state_walk::invalidate_tick_range_cache(self);
    }

    /// Build an integer tick-range sequence for the V4 pool. Identical concentrated liquidity math
    /// to V3's `build_int_v3_sequence`; the type is named `IntV3TickRange-
    /// Sequence` but applies equally to V4 hops. The walk verb lives once in
    /// the concentrated liquidity family state module
    /// (`families/concentrated_liquidity/state_walk.rs`); V4's packed
    /// `slot0.protocolFee` scalar rides the call as the fee-combine input.
    ///
    /// Returns `None` if insufficient tick data.
    #[must_use]
    pub fn build_int_v4_sequence(
        &self,
        tick_spacing: i32,
        fee: u32,
        zero_for_one: bool,
    ) -> Option<IntV3TickRangeSequence> {
        state_walk::build_int_v4_sequence(self, self.protocol_fee, tick_spacing, fee, zero_for_one)
    }
}

// The reorg-journal verbs live once in the concentrated liquidity state module
// (`families/concentrated_liquidity/state_journal.rs`); this impl forwards
// through the `JournalHost` field seam and carries no restore logic of its
// own.
impl ReorgPoolState for V4PoolState {
    fn restore_before_block(&mut self, block: u64) -> Result<(), JournalError> {
        state_journal::restore_before_block(self, block);
        Ok(())
    }

    fn discard_before_block(&mut self, block: u64) -> Result<(), JournalError> {
        state_journal::discard_before_block(self, block)
    }

    fn journal_len(&self) -> usize {
        state_journal::journal_len(self)
    }

    fn newest_block(&self) -> Option<u64> {
        state_journal::newest_block(self)
    }
}

impl state_journal::JournalHost for V4PoolState {
    fn journal(&self) -> &ReorgJournal<V3BlockDelta> {
        &self.journal
    }

    fn journal_mut(&mut self) -> &mut ReorgJournal<V3BlockDelta> {
        &mut self.journal
    }

    fn tick_data_mut(&mut self) -> &mut HashMap<i32, TickInfo> {
        &mut self.tick_data
    }

    fn apply_scalar_priors(&mut self, priors: &ScalarPriors) {
        self.sqrt_price_x96 = priors.sqrt_price_x96_before;
        self.liquidity = priors.liquidity_before;
        self.tick = priors.tick_before;
    }

    fn apply_clock_priors(
        &mut self,
        update_block_before: Option<u64>,
        tick_data_block_before: Option<u64>,
    ) {
        if let Some(b) = update_block_before {
            self.update_block = b;
        }
        if let Some(b) = tick_data_block_before {
            self.tick_data_block = b;
        }
    }

    fn bump_state_nonce_and_invalidate_cache(&mut self) {
        self.state_nonce = self.state_nonce.wrapping_add(1);
        self.invalidate_tick_range_cache();
    }
}

impl state_seeding::SeedingHost for V4PoolState {
    fn tick_data(&self) -> &HashMap<i32, TickInfo> {
        &self.tick_data
    }

    fn known_bitmap_words_mut(&mut self) -> &mut HashSet<i32> {
        &mut self.known_bitmap_words
    }

    fn known_bitmap_words(&self) -> &HashSet<i32> {
        &self.known_bitmap_words
    }

    fn coverage(&self) -> PoolTickCoverage {
        self.coverage
    }

    fn sqrt_price_x96(&self) -> U256 {
        self.sqrt_price_x96
    }

    fn liquidity(&self) -> u128 {
        self.liquidity
    }

    fn tick(&self) -> i32 {
        self.tick
    }

    fn update_block(&self) -> u64 {
        self.update_block
    }

    fn tick_data_block(&self) -> u64 {
        self.tick_data_block
    }

    fn journal_mut(&mut self) -> &mut ReorgJournal<V3BlockDelta> {
        &mut self.journal
    }
}

// The walk/clock/cache verbs live once in the concentrated liquidity state module
// (`families/concentrated_liquidity/state_walk.rs`); this impl is the
// family-specific field access those verbs go through.
impl state_walk::WalkHost for V4PoolState {
    fn sqrt_price_x96(&self) -> U256 {
        self.sqrt_price_x96
    }

    fn liquidity(&self) -> u128 {
        self.liquidity
    }

    fn tick(&self) -> i32 {
        self.tick
    }

    fn tick_data(&self) -> &HashMap<i32, TickInfo> {
        &self.tick_data
    }

    fn tick_range_cache(&self) -> &parking_lot::Mutex<TickRangeCache> {
        &self.cached_tick_ranges
    }

    fn update_block(&self) -> u64 {
        self.update_block
    }

    fn tick_data_block(&self) -> u64 {
        self.tick_data_block
    }

    fn set_update_block(&mut self, block: u64) {
        self.update_block = block;
    }

    fn set_tick_data_block(&mut self, block: u64) {
        self.tick_data_block = block;
    }
}

// The five write verbs live once in the concentrated liquidity state module
// (`families/concentrated_liquidity/state_mutation.rs`); this impl is the
// family-specific field access those verbs go through.
impl state_mutation::StateMutationHost for V4PoolState {
    fn initial_state_block(&self) -> u64 {
        self.initial_state_block
    }

    fn bump_state_nonce(&mut self) {
        self.state_nonce = self.state_nonce.wrapping_add(1);
    }

    fn set_sqrt_price_x96(&mut self, sqrt_price_x96: U256) {
        self.sqrt_price_x96 = sqrt_price_x96;
    }

    fn set_active_liquidity(&mut self, liquidity: u128) {
        self.liquidity = liquidity;
    }

    fn set_current_tick(&mut self, tick: i32) {
        self.tick = tick;
    }
}

// ---------------------------------------------------------------------------
// V4 single-pool swap simulation (ADR-003: "Pool's authority over its own math")
// ---------------------------------------------------------------------------
//
// V4 uses identical concentrated liquidity math to V3 with one sign-convention divergence: V3
// uses `amountSpecified > 0` for exact-in, V4 uses `amountSpecified < 0`.
// (Verified in `v3_simulator.py:93` — `exact_input = amount_specified > 0`
// for V3.) The V4 `compute_swap_step_v4` clamp + flow match V3 after the
// sign flip, so the simulator mirrors `v3_simulate_swap` delegating to
// `compute_swap_step_v4`. We reuse V3SwapOutcome (same amount0/amount1 shape).

/// Simulate a V4 swap, mirroring [`v3_simulate_swap`] but using V4's
/// `compute_swap_step_v4` (which takes the V4 sign convention).
///
/// `amount_specified` uses the V4 sign convention supplied by the caller:
/// negative = exact input, positive = exact output (opposite to V3). The
/// `BotState` `calculate_tokens_*` callers flip before calling so this stays
/// a pure V4 port.
///
/// # Errors
///
/// Same discipline as [`v3_simulate_swap`]: [`SimulateSwapError::NotComputable`]
/// for zero amount / overflow / invariant violations;
/// [`SimulateSwapError::MissingTickWord(w)`] when `coverage == Sparse` and the
/// walk entered an unfetched tick-bitmap word (caller fetches + retries).
// Faithful port of V3/V4's `_calculate_swap`; mirroring `v3_simulate_swap`.
#[expect(clippy::too_many_lines)]
pub fn v4_simulate_swap(
    state: &V4PoolState,
    fee: u32,
    tick_spacing: i32,
    zero_for_one: bool,
    amount_specified: I256,
    sqrt_price_limit: U256,
) -> Result<V3SwapOutcome, SimulateSwapError> {
    if amount_specified.is_zero() {
        return Err(SimulateSwapError::NotComputable); // AS: zero amount (V3 reverts)
    }
    // V4 sign convention: `amount_specified < 0` = exact INPUT, `> 0` = exact OUTPUT
    // (opposite to V3). Matches Solidity V4 `Pool.sol:295`
    // `bool exactInput = params.amountSpecified < 0;` and `compute_swap_step_v4`'s
    // internal `amount_remaining < I256::ZERO` check. Verified against the
    // integer-exact oracle suite in `degenbot_math::concentrated_liquidity::swap_math::tests`.
    let exact_in = amount_specified.is_negative();

    // V4 `computeSwapStep` charges the COMBINED `swapFee =
    // calculateSwapFee(protocol_fee_dir, lp_fee)` — NOT `lp_fee` alone — when
    // `slot0.protocolFee > 0`. PoolManager computes this in `Pool.swap` and
    // passes it as the `fee` pips to `computeSwapStep`. Omitting it
    // over-predicts the output → `CurrencyNotSettled` on multi-hop paths
    // (the V4-only divergence pinned in the sim_v4_swap_step_rounding
    // diagnosis, removed in the stale-docs cleanup `71ec78b2`). `fee` here is the
    // pool's static LP fee (`PoolKey.fee`); the protocol fee is read from
    // `state.protocol_fee`. `Pool.swap` sources that `lpFee` from `slot0.lpFee`
    // (the hook's `beforeSwap` override when it returned one), a word
    // `initialize` seeds from `key.fee` and only a dynamic-fee pool's hook may
    // move — so on a STATIC pool the key fee threaded here IS the chain's figure
    // (a dynamic-fee pool's charge is its recorded black-box measurement instead).
    let direction_protocol_fee = if zero_for_one {
        degenbot_math::concentrated_liquidity::swap_math::protocol_fee_zero_for_one(
            state.protocol_fee,
        )
    } else {
        degenbot_math::concentrated_liquidity::swap_math::protocol_fee_one_for_zero(
            state.protocol_fee,
        )
    };
    let swap_fee = degenbot_math::concentrated_liquidity::swap_math::calculate_swap_fee(
        direction_protocol_fee,
        fee,
    )
    .map_err(|_| SimulateSwapError::NotComputable)?;
    let fee_pips = U256::from(swap_fee);

    let mut amount_specified_remaining = amount_specified;
    let mut amount_calculated = I256::ZERO;
    let mut sqrt_price_x96 = state.sqrt_price_x96;
    let mut tick = state.tick;
    let mut liquidity =
        i128::try_from(state.liquidity).map_err(|_| SimulateSwapError::NotComputable)?;
    // `tick_spacing` is the immutable-config parameter (threaded from identity).

    // Sparse-map miss detection (V3/V4-shared; see `v3_simulate_swap`).
    let sparse = state.coverage == PoolTickCoverage::Sparse;
    if sparse
        && !state
            .known_bitmap_words
            .contains(&V4PoolState::word_of(tick, tick_spacing))
    {
        return Err(SimulateSwapError::MissingTickWord(V4PoolState::word_of(
            tick,
            tick_spacing,
        )));
    }

    let ticks = gen_ticks_iter(&state.tick_data, tick, tick_spacing, zero_for_one, 30_000)
        .map_err(|_| SimulateSwapError::NotComputable)?;

    for tick_along_path in ticks {
        if amount_specified_remaining.is_zero() || sqrt_price_x96 == sqrt_price_limit {
            break;
        }

        let mut tick_next = tick_along_path.tick;
        let initialized = tick_along_path.is_initialized;

        tick_next = if zero_for_one {
            tick_next.max(-887_272)
        } else {
            tick_next.min(887_272)
        };

        let sqrt_price_next = U256::from(
            get_sqrt_ratio_at_tick_internal(tick_next)
                .map_err(|_| SimulateSwapError::NotComputable)?,
        );

        let sqrt_price_target = if (zero_for_one && sqrt_price_next < sqrt_price_limit)
            || (!zero_for_one && sqrt_price_next > sqrt_price_limit)
        {
            sqrt_price_limit
        } else {
            sqrt_price_next
        };

        let sqrt_price_start = sqrt_price_x96;
        let step = compute_swap_step_v4(
            sqrt_price_x96,
            sqrt_price_target,
            liquidity,
            amount_specified_remaining,
            fee_pips,
        )
        .map_err(|_| SimulateSwapError::NotComputable)?;

        sqrt_price_x96 = step.sqrt_price_next;

        // V4 accounting — matches Uniswap V4 `Pool.sol::swap()` (lines 371-381):
        //   exactInput  (amountSpecified < 0): remaining += (amountIn + feeAmount);
        //                                      calculated += amountOut
        //   exactOutput (amountSpecified > 0): remaining -= amountOut;
        //                                      calculated -= (amountIn + feeAmount)
        // The earlier code had both the flag polarity inverted (is_positive vs
        // V4's is_negative) AND the quantities swapped between remaining/
        // calculated — they partially cancelled, producing a ~1-wei over-count
        // instead of total breakage. See
        // https://github.com/Uniswap/v4-core/blob/v4.0.0/src/libraries/Pool.sol.
        if exact_in {
            let consumed = I256::try_from(step.amount_in.saturating_add(step.fee_amount))
                .map_err(|_| SimulateSwapError::NotComputable)?;
            amount_specified_remaining = amount_specified_remaining
                .checked_add(consumed)
                .ok_or(SimulateSwapError::NotComputable)?;
            amount_calculated = amount_calculated
                .checked_add(
                    I256::try_from(step.amount_out)
                        .map_err(|_| SimulateSwapError::NotComputable)?,
                )
                .ok_or(SimulateSwapError::NotComputable)?;
        } else {
            amount_specified_remaining = amount_specified_remaining
                .checked_sub(
                    I256::try_from(step.amount_out)
                        .map_err(|_| SimulateSwapError::NotComputable)?,
                )
                .ok_or(SimulateSwapError::NotComputable)?;
            let gross_input = I256::try_from(step.amount_in.saturating_add(step.fee_amount))
                .map_err(|_| SimulateSwapError::NotComputable)?;
            amount_calculated = amount_calculated
                .checked_sub(gross_input)
                .ok_or(SimulateSwapError::NotComputable)?;
        }

        if sqrt_price_x96 == sqrt_price_next {
            // Gated sparse miss-detection — see `v3_simulate_swap`: only fire
            // when the walk actually crosses into `tick_next`'s word, so an
            // unreached proposed boundary does not false-trigger.
            if sparse
                && !state
                    .known_bitmap_words
                    .contains(&V4PoolState::word_of(tick_next, tick_spacing))
            {
                return Err(SimulateSwapError::MissingTickWord(V4PoolState::word_of(
                    tick_next,
                    tick_spacing,
                )));
            }
            if initialized {
                if let Some(info) = state.tick_data.get(&tick_next) {
                    let liquidity_net = info.liquidity_net;
                    let net = if zero_for_one {
                        -liquidity_net
                    } else {
                        liquidity_net
                    };
                    liquidity = liquidity
                        .checked_add(net)
                        .ok_or(SimulateSwapError::NotComputable)?;
                    if liquidity < 0 {
                        return Err(SimulateSwapError::NotComputable); // LO: invariant violated
                    }
                }
            }
            tick = if zero_for_one {
                tick_next - 1
            } else {
                tick_next
            };
        } else if sqrt_price_x96 != sqrt_price_start {
            tick = get_tick_at_sqrt_ratio_internal(sqrt_price_x96.to::<U160>())
                .map_err(|_| SimulateSwapError::NotComputable)?
                .as_i32();
            // An amount-capped step (the ELSE branch — the step
            // moved the price but did not reach `sqrt_price_next`) can land
            // inside an UNFETCHED word whose initialized ticks `gen_ticks`
            // never proposed (they are absent from `tick_data`). The CROSS
            // branch above guards its `tick_next`, but this branch derived
            // `tick` from the price with no word-knownness check — so the walk
            // could terminate having skipped that word's liquidity-nets,
            // producing a short output (the V4 `test_cached_calculations`
            // divergence on multi-word ofz swaps). Raise `MissingTickWord` so
            // the fetch+retry loop backfills the word; on re-run `gen_ticks`
            // proposes its ticks as `init=true` and they are crossed + applied
            // like the dense path. Proven by the captured corpus fixture
            // (`test_rust_v4_sparse_fetch_corpus_diverges_from_dense`).
            if sparse
                && !state
                    .known_bitmap_words
                    .contains(&V4PoolState::word_of(tick, tick_spacing))
            {
                return Err(SimulateSwapError::MissingTickWord(V4PoolState::word_of(
                    tick,
                    tick_spacing,
                )));
            }
        }
    }

    let input_consumed = amount_specified
        .checked_sub(amount_specified_remaining)
        .ok_or(SimulateSwapError::NotComputable)?;

    // Solidity V4 `Pool.swap()` final delta assembly:
    //   if (zeroForOne != (amountSpecified < 0)) { (amount0, amount1) = (calculated,   consumed) }
    //   else                                    { (amount0, amount1) = (consumed, calculated) }
    let (amount0_signed, amount1_signed) = if zero_for_one == exact_in {
        (input_consumed, amount_calculated)
    } else {
        (amount_calculated, input_consumed)
    };

    Ok(V3SwapOutcome {
        amount0: amount0_signed.unsigned_abs(),
        amount1: amount1_signed.unsigned_abs(),
        sqrt_price_x96,
        liquidity: u128::try_from(liquidity.max(0)).unwrap_or(0),
        tick,
        input_consumed: input_consumed.unsigned_abs(),
    })
}

// ===========================================================================
// Tests for the relocated apply methods (ADR-014 D1 — concentrated liquidity half of Q1).
// V4 shares identical concentrated liquidity math + the V3BlockDelta journal type with V3, so the
// apply contract is the same shape (scalars-on-swap, tick-only-on-mint). These
// exercise `V4PoolState::apply_swap` / `apply_liquidity_update` directly.
// ===========================================================================
#[expect(unused_imports)]
#[cfg(test)]
mod apply_inherent_tests {
    use super::*;
    use crate::families::concentrated_liquidity::state_mutation::ConcentratedLiquidityPoolMut;
    use crate::state::state_history::{ReorgJournal, V3BlockDelta};
    use crate::state::v3_state::PoolTickCoverage;
    use crate::TickInfo;
    use alloy::primitives::{Address, I256, U128, U256};
    use degenbot_math::concentrated_liquidity::tick_math::{MAX_SQRT_RATIO, MIN_SQRT_RATIO};
    use hashbrown::{HashMap, HashSet};

    /// Minimal V4 state at tick 0, 1:1 price, liquidity `liq`, with a
    /// [-60, +60] position. The journal is fresh (depth 8); snapshot fields
    /// are `None`. `tick_spacing` 60 (read off the constructed `pool_key`).
    fn state_with_position(liq: u128) -> V4PoolState {
        let sp_0 = U256::from(1u128) << 96;
        let liq_u128 = U256::from(liq).to::<U128>();
        let mut tick_data = HashMap::new();
        tick_data.insert(
            -60,
            TickInfo {
                liquidity_gross: liq_u128,
                liquidity_net: i128::try_from(liq).unwrap_or(0),
                block: 0,
            },
        );
        tick_data.insert(
            60,
            TickInfo {
                liquidity_gross: liq_u128,
                liquidity_net: -i128::try_from(liq).unwrap_or(0),
                block: 0,
            },
        );
        V4PoolState {
            sqrt_price_x96: sp_0,
            liquidity: liq,
            tick: 0,
            update_block: 0,
            tick_data_block: 0,
            initial_state_block: 0,
            state_nonce: 0,
            registration_lifecycle: RegistrationLifecycle::default(),
            protocol_fee: 0,
            tick_data,
            coverage: PoolTickCoverage::Tracked,
            known_bitmap_words: HashSet::new(),
            fetcher: None,
            journal: ReorgJournal::<V3BlockDelta>::new(8),
            snapshot_seed: None,
            post_drain_snapshot: None,
            cached_tick_ranges: parking_lot::Mutex::new(TickRangeCache::default()),
        }
    }

    // --- swap_is_viable (directional viability, V4 twin of the archived
    // Python v3_liquidity_pool.py::swap_is_viable) ---

    #[test]
    fn apply_swap_updates_scalars_advances_block_and_journals_priors() {
        let liq = 1_000_000u128;
        let mut state = state_with_position(liq);

        let new_tick_info = TickInfo {
            liquidity_gross: U256::from(500u64).to::<U128>(),
            liquidity_net: 500i128,
            block: 7,
        };
        let tick_priors = vec![(100, new_tick_info.clone())];

        let new_sqrt = U256::from(2u128) << 96;
        let before_len = state.journal.len();

        state.apply_swap(new_sqrt, liq + 1, 1, 7, &tick_priors);

        assert_eq!(state.sqrt_price_x96, new_sqrt);
        assert_eq!(state.liquidity, liq + 1);
        assert_eq!(state.tick, 1);
        assert_eq!(state.update_block, 7);
        assert_eq!(state.tick_data.get(&100), Some(&new_tick_info));
        assert_eq!(state.journal.len(), before_len + 1);
        assert_eq!(state.journal.newest_block(), Some(7));
        {
            let cache = state.cached_tick_ranges.lock();
            assert!(matches!(
                cache.zfo,
                crate::state::v3_state::CachedTickRanges::StillEmpty
            ));
            assert!(matches!(
                cache.ofz,
                crate::state::v3_state::CachedTickRanges::StillEmpty
            ));
        }
    }

    // ------------------------------------------------------------------
    // ReorgPoolState trait (ADR-016 D4 — concentrated liquidity family adopts the trait).
    // `restore_before_block` returns `()`; the landed-at state lives in the
    // struct's own fields (read-after-restore). `V3RestoreResult` stays
    // internal to the impl and never escapes. Byte-identical to the V3 impl.
    // ------------------------------------------------------------------
}

/// The dynamic-fee sentinel's value (upstream `LPFeeLibrary.DYNAMIC_FEE_FLAG`).
#[cfg(test)]
mod dynamic_fee_flag_tests {
    use super::V4_DYNAMIC_FEE_FLAG;

    #[test]
    fn dynamic_fee_flag_is_the_upstream_sentinel() {
        assert_eq!(
            V4_DYNAMIC_FEE_FLAG, 0x0080_0000,
            "v4-core LPFeeLibrary.DYNAMIC_FEE_FLAG = 0x800000"
        );
        assert_eq!(V4_DYNAMIC_FEE_FLAG, 1 << 23, "0x800000 is bit 23");
    }
}

/// The V4 adapter's fixture seam for the merged concentrated liquidity state test suites
/// (ADR-080 D4).
#[cfg(test)]
mod fixture_impl;

/// The v4-core `Hooks.sol` permission table, ascending by bit: its name, its
/// bit, and whether an active bit can change a swap's amounts. This ORACLE is
/// what the crate's single interpretation is checked against — a bit that moves
/// here must move in the table, or the corpus says so.
#[cfg(test)]
mod hook_permission_oracle {
    #![expect(clippy::expect_used, reason = "test assertions fail loudly")]

    use super::*;

    const ORACLE: [(u16, &str, bool); 14] = [
        (1 << 0, "AFTER_REMOVE_LIQUIDITY_RETURNS_DELTA", false),
        (1 << 1, "AFTER_ADD_LIQUIDITY_RETURNS_DELTA", false),
        (1 << 2, "AFTER_SWAP_RETURNS_DELTA", true),
        (1 << 3, "BEFORE_SWAP_RETURNS_DELTA", true),
        (1 << 4, "AFTER_DONATE", false),
        (1 << 5, "BEFORE_DONATE", false),
        (1 << 6, "AFTER_SWAP", true),
        (1 << 7, "BEFORE_SWAP", true),
        (1 << 8, "AFTER_REMOVE_LIQUIDITY", false),
        (1 << 9, "BEFORE_REMOVE_LIQUIDITY", false),
        (1 << 10, "AFTER_ADD_LIQUIDITY", false),
        (1 << 11, "BEFORE_ADD_LIQUIDITY", false),
        (1 << 12, "AFTER_INITIALIZE", false),
        (1 << 13, "BEFORE_INITIALIZE", false),
    ];

    /// An address whose low 16 bits are `flags`.
    fn address_carrying(flags: u16) -> Address {
        let [high, low] = flags.to_be_bytes();
        let mut bytes = [0u8; 20];
        bytes[18] = high;
        bytes[19] = low;
        Address::from(bytes)
    }

    fn oracle_for(flags: u16) -> Option<&'static (u16, &'static str, bool)> {
        ORACLE.iter().find(|(bit, _, _)| *bit == flags)
    }

    #[test]
    fn the_table_is_the_oracle_bit_for_bit() {
        assert_eq!(HookPermission::ALL.len(), ORACLE.len());
        for (permission, (bit, name, modifies)) in HookPermission::ALL.iter().zip(ORACLE) {
            assert_eq!(permission.bit(), bit, "{name} bit");
            assert_eq!(permission.name(), name);
            assert_eq!(
                permission.is_amount_modifying(),
                modifies,
                "{name} classification"
            );
        }
    }

    #[test]
    fn every_permission_owns_one_distinct_bit_inside_the_mask() {
        let mut union = 0;
        for permission in HookPermission::ALL {
            assert!(
                permission.bit() & ALL_HOOK_MASK != 0,
                "bit outside ALL_HOOK_MASK"
            );
            assert_eq!(
                union & permission.bit(),
                0,
                "duplicate bit for {}",
                permission.name()
            );
            union |= permission.bit();
        }
        assert_eq!(union, ALL_HOOK_MASK);
        let names = HookPermission::ALL.map(HookPermission::name);
        for (index, name) in names.iter().enumerate() {
            assert_eq!(
                names.iter().filter(|other| *other == name).count(),
                1,
                "duplicate name at {index}"
            );
        }
    }

    #[test]
    fn all_sixteen_low_bits_are_classified_and_the_top_two_are_not_permissions() {
        for bit in 0..16u16 {
            let flags = 1 << bit;
            let permissions = hook_permissions(flags);
            match oracle_for(flags) {
                Some((_, name, _)) => {
                    assert_eq!(permissions.len(), 1, "bit {bit}");
                    assert_eq!(
                        permissions.first().map(|permission| permission.name()),
                        Some(*name),
                        "bit {bit}"
                    );
                }
                None => assert!(permissions.is_empty(), "bit {bit} is not a permission"),
            }
        }
    }

    #[test]
    fn the_amount_modifying_mask_is_the_named_classification() {
        assert_eq!(AMOUNT_MODIFYING_HOOK_MASK, 0x00CC);
        let named = HookPermission::ALL
            .iter()
            .filter(|permission| permission.is_amount_modifying())
            .fold(0, |mask, permission| mask | permission.bit());
        assert_eq!(named, AMOUNT_MODIFYING_HOOK_MASK);
        for (bit, name, modifies) in ORACLE {
            assert_eq!((bit & AMOUNT_MODIFYING_HOOK_MASK) != 0, modifies, "{name}");
        }
    }

    #[test]
    fn a_hook_address_carries_its_low_bytes_big_endian() {
        assert_eq!(derive_hook_flags(address_carrying(0x4888)), 0x4888);
        assert_eq!(derive_hook_flags(Address::ZERO), 0);
        let incident: Address = "0x64f4861c0A45C0Ab9Ec7E4B076dCFA05898f4888"
            .parse()
            .expect("the pinned mainnet hook address parses");
        assert_eq!(derive_hook_flags(incident), 0x4888);
        assert_eq!(
            hook_permissions(derive_hook_flags(incident))
                .iter()
                .map(|permission| permission.name())
                .collect::<Vec<_>>(),
            vec![
                "BEFORE_SWAP_RETURNS_DELTA",
                "BEFORE_SWAP",
                "BEFORE_ADD_LIQUIDITY",
            ],
        );
    }

    #[test]
    fn has_amount_modifying_hook_matches_the_mask_over_all_sixteen_bits() {
        for bit in 0..16u16 {
            let flags = 1 << bit;
            let modifies = oracle_for(flags).is_some_and(|(_, _, modifies)| *modifies);
            assert_eq!(
                has_amount_modifying_hook(address_carrying(flags)),
                modifies,
                "bit {bit}"
            );
            assert_eq!(
                amount_modifying_hook_permissions(flags).is_empty(),
                !modifies,
                "bit {bit}"
            );
        }
        assert!(!has_amount_modifying_hook(Address::ZERO));
    }

    /// Registration carries the mask through the KEY's hook address: a hooked
    /// registration round-trips the address, and the one derivation answers the
    /// mask.
    #[test]
    fn registration_carries_the_mask_through_the_key_address_only() {
        let hooks = address_carrying(0x00C4);
        let (identity, _state) = V4PoolState::from_params(
            RegisterV4PoolParams {
                pool_key: V4PoolKey {
                    currency0: Address::ZERO,
                    currency1: Address::repeat_byte(0x01),
                    fee: 500,
                    tick_spacing: 10,
                    hooks,
                },
                ..RegisterV4PoolParams::default()
            },
            1,
        );
        assert_eq!(identity.pool_key.hooks, hooks);
        assert_eq!(derive_hook_flags(identity.pool_key.hooks), 0x00C4);
        assert!(has_amount_modifying_hook(identity.pool_key.hooks));
    }
}
