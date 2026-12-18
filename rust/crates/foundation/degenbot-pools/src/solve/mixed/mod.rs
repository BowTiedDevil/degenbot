//! Mixed-path solver intake contract — hop-state value types + boundary
//! types + consts (ADR-015).
//!
//! These are the solver's **intake protocol**, not pool vocabulary and not
//! math-leaf vocabulary. `degenbot-bot`'s `resolve_path` projects `BotState`
//! into these types under `core.read()`, then the guard drops, then the
//! pure solve family (`solve_path` + the `solve_*_path_int` arms) runs
//! lock-free over a `ResolvedMixedPath`. See `GLOSSARY.md` → "Resolve→solve
//! boundary" and ADR-015 for the seam rationale and the deferred hop-shape
//! review.
//!
//! Relocated from `degenbot-bot/src/solvers/arb_engine/mod.rs`; re-exported
//! at the old path so callers compile unchanged during the staged relocation.

use hashbrown::HashMap;
use std::sync::Arc;

use alloy::primitives::{Address, U256};

use crate::solve::concentrated_liquidity::{
    ConcentratedLiquidityWordProfile, IntTickRangeCrossing, IntV3TickRangeSequence,
    PreparedConcentratedLiquidityHop,
};
use crate::solve::gas_floor::HopGasProfile;
use crate::{
    BalanceVectorVariant, Caveats, ConcentratedLiquidityVariant, Identity, ReservePairVariant,
};
use degenbot_math::balancer::BalancerMathError;
use degenbot_math::curve::CurveMathError;
use degenbot_math::solidly::SolidlyMathError;
use degenbot_math::v2::{HopSwapError, IntHopState};
use degenbot_uniswap::dex_identity::DexVariant;

// ---------------------------------------------------------------------------
// Snapshot data (V3/V4 registration intake)
// ---------------------------------------------------------------------------

/// V3 snapshot data: pool address → tick data (consumed at registration).
pub type V3SnapshotData = HashMap<Address, HashMap<i32, crate::TickInfo>>;

/// V4 snapshot data: (`pool_manager`, `pool_id`) → tick data (consumed at registration).
pub type V4SnapshotData = HashMap<(Address, [u8; 32]), HashMap<i32, crate::TickInfo>>;

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

/// The one rule relating a path's per-hop outputs to its consumed inputs:
/// hop 0 consumes `optimal_input`; hop `i > 0` consumes `hop_outputs[i - 1]`.
#[must_use]
pub(crate) fn consumed_inputs_from_hop_outputs(
    optimal_input: U256,
    hop_outputs: &[U256],
) -> Vec<U256> {
    let mut consumed_inputs = Vec::with_capacity(hop_outputs.len());
    consumed_inputs.push(optimal_input);
    for i in 1..hop_outputs.len() {
        consumed_inputs.push(hop_outputs[i - 1]);
    }
    consumed_inputs
}

/// Maximum value that fits in a signed 128-bit integer.
///
/// V4's `BalanceDelta` packs two `int128` values. The `toInt128()` cast in
/// V4's `toBalanceDelta()` reverts with `SafeCastOverflow` if either
/// component exceeds this value. The solver must reject paths where any
/// V4 hop would produce amounts exceeding this limit.
pub const INT128_MAX: U256 = match U256::from_str_radix("ffffffffffffffffffffffffffffffff", 16) {
    Ok(v) => v,
    Err(_) => panic!("INT128_MAX hex is a valid U256"),
};

// ---------------------------------------------------------------------------
// Path types
// ---------------------------------------------------------------------------

/// Which engine owns a given hop. `Ord` is the discriminant order — used
/// only for deterministic key sorting (`AffectedKey`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum HopType {
    /// V2 constant-product hop
    V2,
    /// V3 concentrated-liquidity hop
    V3,
    /// V4 concentrated-liquidity hop (same math as V3, different settlement)
    V4,
    /// Solidly/Aerodrome/Camelot stable or volatile hop. Owns its own solve
    /// branch (Möbius precheck + golden-section over the
    /// `degenbot-solidly-math` leaf) — not concentrated-liquidity.
    SolidlyStable,
    /// Balancer V2 weighted pool hop (∏xᵂⁱ ≥ k). Owns its own solve branch
    /// (Möbius precheck + golden-section over the
    /// `degenbot-balancer-math` weighted leaf) — not concentrated-liquidity.
    BalancerWeighted,
    /// Balancer V2 stable pool hop (`StableSwap` invariant). Owns its own
    /// solve branch — not concentrated-liquidity.
    BalancerStable,
    /// Curve stableswap pool hop (`StableSwap` y-iteration). Owns its own
    /// solve branch — not concentrated-liquidity.
    CurveStableswap,
}

impl HopType {
    /// Every variant, in discriminant order.
    ///
    /// ADR-071 D3: the family dispatch table is DATA, so the compiler cannot
    /// see that each family is registered. The `family_dispatch_table_...`
    /// test iterates this list and pairs it with an exhaustive `match` (no
    /// wildcard arm) over the variants, so a newly added `HopType` fails
    /// compilation of that test until its registration is asserted.
    pub const ALL: &[HopType] = &[
        Self::V2,
        Self::V3,
        Self::V4,
        Self::SolidlyStable,
        Self::BalancerWeighted,
        Self::BalancerStable,
        Self::CurveStableswap,
    ];

    /// Whether this hop type uses concentrated-liquidity math.
    ///
    /// V3 and V4 hops are both concentrated liquidity — they share the same solver dispatch.
    #[must_use]
    pub const fn is_concentrated_liquidity(&self) -> bool {
        matches!(self, Self::V3 | Self::V4)
    }

    /// The registration family this hop belongs to.
    ///
    /// Total over both closed sets: the seven solver families are the seven
    /// registry families, named differently by each vocabulary
    /// (`SolidlyStable` is the math name for the reserve-pair family the
    /// registry tags `aerodrome-v2`).
    ///
    /// Deliberately a SECOND projection, not a read of the identity-layer family
    /// table (`degenbot_pools::state::capability`): this map is keyed by the
    /// solver's own closed set of seven hop types (one per solve branch), a
    /// different key space than the three identity kinds the table is keyed over,
    /// so deriving one from the other would have to invent keys.
    #[must_use]
    pub const fn registered_family(self) -> crate::RegisteredPoolFamily {
        use crate::RegisteredPoolFamily as Family;

        match self {
            Self::V2 => Family::V2,
            Self::V3 => Family::V3,
            Self::V4 => Family::V4,
            Self::SolidlyStable => Family::AerodromeV2,
            Self::BalancerWeighted => Family::BalancerWeighted,
            Self::BalancerStable => Family::BalancerStable,
            Self::CurveStableswap => Family::Curve,
        }
    }

    /// The internal family tag this hop spells — the registry's kebab
    /// vocabulary (`v2` … `curve`), never a second spelling of its own.
    #[must_use]
    pub const fn as_tag(self) -> &'static str {
        self.registered_family().tag()
    }

    /// The capability family this hop declares (ADR-059 D1), the key of the
    /// declaration table admission reads.
    ///
    /// A projection of its own, not a read of [`Self::registered_family`]:
    /// the registry vocabulary erases the Aerodrome species bit that separates
    /// the constant-product family from the Solidly-stable one, and this hop
    /// set never erases it.
    #[must_use]
    pub const fn capability_family(self) -> crate::Family {
        use crate::Family;

        match self {
            Self::V2 => Family::V2,
            Self::V3 => Family::V3,
            Self::V4 => Family::V4,
            Self::SolidlyStable => Family::SolidlyStable,
            Self::BalancerWeighted => Family::BalancerWeighted,
            Self::BalancerStable => Family::BalancerStable,
            Self::CurveStableswap => Family::CurveStableswap,
        }
    }
}

/// A taxonomy identity whose structure the mixed solver has no hop engine for.
/// Every current taxonomy identity projects onto a solver hop; the error type
/// stays as the projection's refusal vocabulary for a future identity that
/// outruns the solver.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UnsupportedHopIdentity;

impl TryFrom<&Identity> for HopType {
    type Error = UnsupportedHopIdentity;

    /// Project the pool taxonomy onto the solver's hop engine (ADR-059 D1).
    ///
    /// The FEATURED set is finer than the graph's — it names the Solidly and
    /// balance-vector solve branches discovery does not carry.
    /// `ReservePair::UniswapV2` is the constant-product family (its `dex` only
    /// names the fork; the V2 math is shared), and an `AerodromeV2` pair is
    /// constant-product when volatile, Solidly-stable when stable.
    ///
    /// The ladder is lossy by design: a fork whose behavior diverges inside a
    /// taxonomy variant (Camelot's `stable_swap` V2 species is not a distinct
    /// `Identity`) is still derived at registration by the engine's
    /// `derive_hop_type`, not from this projection.
    fn try_from(identity: &Identity) -> Result<Self, Self::Error> {
        match identity {
            Identity::ReservePair { variant, .. } => Ok(match variant {
                ReservePairVariant::UniswapV2
                | ReservePairVariant::AerodromeV2 { stable: false } => Self::V2,
                ReservePairVariant::AerodromeV2 { stable: true } => Self::SolidlyStable,
            }),
            Identity::ConcentratedLiquidity { variant, .. } => Ok(match variant {
                ConcentratedLiquidityVariant::UniswapV3 => Self::V3,
                ConcentratedLiquidityVariant::UniswapV4 => Self::V4,
            }),
            Identity::BalanceVector { variant, .. } => Ok(match variant {
                BalanceVectorVariant::Curve => Self::CurveStableswap,
                BalanceVectorVariant::BalancerWeighted => Self::BalancerWeighted,
                BalanceVectorVariant::BalancerStable => Self::BalancerStable,
            }),
        }
    }
}

/// A pool reference in a mixed path.
///
/// Internal representation: `hop_type` is derived from the associated
/// `BotState`'s `PoolEntry` variant at `register_path` time (ADR-006 D3 — the
/// engine never constructs pools, so it learns each hop's family from the
/// `BotState` that owns it). The public intake is [`PoolHop`].
#[derive(Clone, Debug)]
pub struct MixedPoolRef {
    /// Which engine owns this hop
    pub hop_type: HopType,
    /// For V2: `pool_id` in V2 engine. For V3: `pool_idx` in V3 engine.
    pub pool_key: u64,
    /// Direction (V2: implied by `pool_id` orientation; V3: explicit)
    pub zero_for_one: bool,
}

/// A single hop in a path submitted to `ArbitrageEngine::register_path`.
///
/// The caller supplies the `BotState`-owned `pool_id` (obtained from
/// `PyBot::register_v*_pool` / `BotState::register_v*_pool`) and the swap
/// direction; the engine derives the pool family (`hop_type`) from the
/// `BotState`'s `PoolEntry` and rejects any `pool_id` not registered there
/// (ADR-006 D3). One `pool_id` per pool; orientation is selected via
/// `zero_for_one` (no forward/reverse id duplication).
#[derive(Clone, Copy, Debug)]
pub struct PoolHop {
    /// The `BotState`-owned pool id this hop references.
    pub pool_id: u64,
    /// Swap direction: token0→token1 when `true`.
    pub zero_for_one: bool,
}

/// A registered mixed arbitrage path.
#[derive(Clone, Debug)]
pub struct MixedPath {
    pub pools: Vec<MixedPoolRef>,
}

/// Resolved state for a single hop in a mixed path.
///
/// Each variant bundles only the data its hop type needs — no parallel
/// `Vec<Option<T>>` with `None` placeholders. The hop type is the enum
/// variant itself, not a separate index.
///
/// Variant sizes differ because V2 carries full reserve/fee state while
/// concentrated liquidity hops only carry a pre-built integer sequence pointer. This is
/// intentional and not a hot allocation path.
#[derive(Clone, Debug)]
pub enum ResolvedHop {
    /// V2 constant-product hop
    V2 { state: IntHopState },
    /// V3 concentrated-liquidity hop. `prepared` is the projection's
    /// derivation value ([`PreparedConcentratedLiquidityHop`]): the tick-range sequence paired
    /// with its `Arc`-shared crossing table + word profiles, built once per
    /// `(pool, direction)` projection and shared across N paths reusing the
    /// pool.
    V3 {
        prepared: PreparedConcentratedLiquidityHop,
    },
    /// V4 concentrated-liquidity hop (same concentrated liquidity math as V3, different
    /// settlement). `prepared`: as `Self::V3`.
    V4 {
        prepared: PreparedConcentratedLiquidityHop,
    },
    /// Solidly/Aerodrome/Camelot stable or volatile hop. Owns its own solve
    /// branch — NOT concentrated-liquidity, so `as_int_sequence()` returns
    /// `None`. See [`SolidlyHopState`].
    SolidlyStable { state: SolidlyHopState },
    /// Balancer V2 weighted hop. Owns its own solve branch — NOT
    /// concentrated-liquidity, so `as_int_sequence()` returns `None`.
    /// See [`BalancerWeightedHopState`].
    BalancerWeighted { state: BalancerWeightedHopState },
    /// Balancer V2 stable hop (`StableSwap`). Owns its own solve branch —
    /// NOT concentrated-liquidity, so `as_int_sequence()` returns `None`.
    /// See [`BalancerStableHopState`].
    BalancerStable { state: BalancerStableHopState },
    /// Curve stableswap hop. See [`CurveStableswapHopState`].
    CurveStableswap { state: CurveStableswapHopState },
}

impl ResolvedHop {
    /// The hop type for this resolved hop.
    #[must_use]
    pub const fn hop_type(&self) -> HopType {
        match self {
            Self::V2 { .. } => HopType::V2,
            Self::V3 { .. } => HopType::V3,
            Self::V4 { .. } => HopType::V4,
            Self::SolidlyStable { .. } => HopType::SolidlyStable,
            Self::BalancerWeighted { .. } => HopType::BalancerWeighted,
            Self::BalancerStable { .. } => HopType::BalancerStable,
            Self::CurveStableswap { .. } => HopType::CurveStableswap,
        }
    }

    /// The V2 `IntHopState`, if this is a V2 hop.
    #[must_use]
    pub const fn as_v2_state(&self) -> Option<&IntHopState> {
        match self {
            Self::V2 { state, .. } => Some(state),
            _ => None,
        }
    }

    /// The integer tick-range sequence, if this is a concentrated liquidity hop (V3 or V4).
    #[must_use]
    pub fn as_int_sequence(&self) -> Option<&IntV3TickRangeSequence> {
        // The sequence is Arc-shared (built once per projection;
        // the memo deep-cloning it per path was the point of this change).
        match self {
            Self::V3 { prepared } | Self::V4 { prepared } => Some(&prepared.int_seq),
            Self::V2 { .. }
            | Self::SolidlyStable { .. }
            | Self::BalancerWeighted { .. }
            | Self::BalancerStable { .. }
            | Self::CurveStableswap { .. } => None,
        }
    }

    /// The precomputed dense-range word-boundary profile table (Stage-1 cache),
    /// if this is a concentrated liquidity hop (V3 or V4). `Arc`-shared across paths reusing the hop.
    #[must_use]
    pub fn as_word_profiles(
        &self,
    ) -> Option<&Arc<Vec<Option<Arc<ConcentratedLiquidityWordProfile>>>>> {
        match self {
            Self::V3 { prepared } | Self::V4 { prepared } => Some(&prepared.profiles),
            Self::V2 { .. }
            | Self::SolidlyStable { .. }
            | Self::BalancerWeighted { .. }
            | Self::BalancerStable { .. }
            | Self::CurveStableswap { .. } => None,
        }
    }

    /// The precomputed per-ending-range crossing table, if this is a concentrated liquidity hop
    /// (V3 or V4). `Arc`-shared across paths reusing the hop; entries parallel
    /// `int_seq.ranges`.
    #[must_use]
    pub fn as_crossing_table(&self) -> Option<&Arc<Vec<IntTickRangeCrossing>>> {
        match self {
            Self::V3 { prepared } | Self::V4 { prepared } => Some(&prepared.crossings),
            Self::V2 { .. }
            | Self::SolidlyStable { .. }
            | Self::BalancerWeighted { .. }
            | Self::BalancerStable { .. }
            | Self::CurveStableswap { .. } => None,
        }
    }

    /// The projection's [`PreparedConcentratedLiquidityHop`] derivation value (sequence +
    /// `Arc` tables), if this is a concentrated liquidity hop (V3 or V4).
    #[must_use]
    pub fn as_prepared_concentrated_liquidity_hop(
        &self,
    ) -> Option<&PreparedConcentratedLiquidityHop> {
        match self {
            Self::V3 { prepared } | Self::V4 { prepared } => Some(prepared),
            Self::V2 { .. }
            | Self::SolidlyStable { .. }
            | Self::BalancerWeighted { .. }
            | Self::BalancerStable { .. }
            | Self::CurveStableswap { .. } => None,
        }
    }

    /// The [`SolidlyHopState`], if this is a Solidly/Aerodrome/Camelot hop.
    #[must_use]
    pub const fn as_solidly_state(&self) -> Option<&SolidlyHopState> {
        match self {
            Self::SolidlyStable { state, .. } => Some(state),
            _ => None,
        }
    }
}

/// Resolved state for a mixed path, ready for solving.
///
/// V3 and V4 hops both use the same `IntV3TickRangeSequence` type (concentrated liquidity math
/// is identical). The [`ResolvedHop`] enum variant distinguishes which engine
/// owns each hop at the path level.
#[derive(Clone, Debug, Default)]
pub struct ResolvedMixedPath {
    /// Hops in path order.
    pub hops: Vec<ResolvedHop>,
    /// Whether this path is valid for solving
    pub valid: bool,
    /// Per-hop state nonces captured at resolve time (the staleness gate).
    /// `state_nonces[i]` is `pool_state_nonce(pool_refs[i].pool_key)` at the
    /// resolve-time `core.read()` snapshot. The dispatch seam re-reads each
    /// hop's current nonce and skips candidates whose nonce has advanced —
    /// the solver computed against state the pump has since superseded.
    pub state_nonces: Vec<u64>,
    /// The max price-clock `update_block` across the path's concentrated
    /// liquidity (and V2) hops, captured at resolve time (two-stamp). The
    /// dispatch seam rejects a path whose max `update_block` is AHEAD of the
    /// solve `block_number` — solving with a future price is never legitimate
    /// and is caught BEFORE the publish-point verifier.
    pub max_update_block: u64,
    /// The path-level trust flags, captured per hop at admission (resolve time)
    /// and unioned: a path is APPROXIMATE when ANY hop's registration-time tick
    /// coverage is Sparse, exactly as the per-pool swap read flags its own
    /// sparse coverage. Empty means every hop is exact. The solve copies this
    /// onto [`SolvePathResult::caveats`], so the signal reaches dispatch and
    /// telemetry with the result instead of dying at the projection.
    pub caveats: Caveats,
}

// ---------------------------------------------------------------------------
// Path-simulation failures
// ---------------------------------------------------------------------------

/// One hop could not be priced: its math leaf reverted, or the path carried a
/// hop the engine has no simulated branch for.
///
/// WHY typed: `U256::ZERO` is a legitimate quote (on-chain `getAmountOut(0) =
/// 0`, and a dust input floors to zero), so a simulation that answered zero on
/// failure handed the solve a number it could not tell apart from a real one —
/// and "no profit" is the one verdict that discards a path without a trace. The
/// failing hop's position and the engine family ride the error, so a consumer
/// can name the leg without re-walking the path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MixedPathError {
    /// Position of the failing hop in path order (`0` for an empty path, which
    /// has no hop to name).
    pub hop_index: usize,
    /// The family engine the simulation was running — the path's dispatch row.
    pub family: HopType,
    /// What went wrong at that hop.
    pub kind: MixedPathErrorKind,
}

impl MixedPathError {
    /// Attach the path position and engine family to a hop-level failure.
    pub(crate) fn at(kind: MixedPathErrorKind, hop_index: usize, family: HopType) -> Self {
        Self {
            hop_index,
            family,
            kind,
        }
    }
}

/// The failure a [`MixedPathError`] names at one hop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MixedPathErrorKind {
    /// A V2 constant-product hop's `getAmountOut` reverted (its on-chain
    /// `SafeMath` conditions).
    V2(HopSwapError),
    /// A Solidly/Aerodrome/Camelot leaf reverted.
    Solidly(SolidlyMathError),
    /// A Balancer leaf reverted.
    Balancer(BalancerMathError),
    /// A Curve stableswap leaf reverted.
    Curve(CurveMathError),
    /// The path's hop state could not be priced (empty or degenerate proxy).
    Unpriceable,
    /// The hop carries a `stable` flag on a DEX whose leaves have no stable
    /// branch: there is no math to call.
    UnsupportedVariant { variant: DexVariant },
    /// The path presented a hop family this engine cannot simulate — the
    /// dispatch row and the resolved hop disagree.
    UnexpectedHop { hop_type: HopType },
    /// A path with no hops: there is no amount to quote. Reported at hop index
    /// `0`.
    EmptyPath,
}

impl core::fmt::Display for MixedPathError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let Self {
            hop_index,
            family,
            kind,
        } = self;
        write!(
            f,
            "mixed path hop {hop_index} ({}): {kind}",
            family.as_tag()
        )
    }
}

impl std::error::Error for MixedPathError {}

impl core::fmt::Display for MixedPathErrorKind {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::V2(error) => write!(f, "V2 constant-product leaf reverted: {error:?}"),
            Self::Solidly(error) => write!(f, "Solidly math leaf reverted: {error:?}"),
            Self::Balancer(error) => write!(f, "Balancer math leaf reverted: {error:?}"),
            Self::Curve(error) => write!(f, "Curve stableswap leaf reverted: {error:?}"),
            Self::Unpriceable => write!(f, "path hop state cannot be priced"),
            Self::UnsupportedVariant { variant } => {
                write!(f, "stable flag on a DEX with no stable leaf: {variant:?}")
            }
            Self::UnexpectedHop { hop_type } => {
                write!(
                    f,
                    "hop family this engine does not simulate: {}",
                    hop_type.as_tag()
                )
            }
            Self::EmptyPath => write!(f, "path has no hops"),
        }
    }
}

/// The family's path-level solve return (the [`SolveFn`] row shape): the value
/// when profitable, the typed refusal when the arm declined without walking
/// (see [`crate::solve::concentrated_liquidity::WalkRefusal`] for the
/// walked/unwalked boundary), the typed hop failure when the arm ran but could
/// not price a quote, plus the walk telemetry.
#[derive(Debug)]
pub struct SolveArmOutcome {
    /// The arm's value, or `None` when it found no profit **or** could not
    /// price one (see [`Self::error`]).
    pub result: Option<SolvePathResult>,
    /// Set only when the surface declined the shape before any search.
    pub refusal: Option<crate::solve::concentrated_liquidity::WalkRefusal>,
    /// Set only when the search ran and a hop could not be priced: there is no
    /// quote to return, and the reason is a fact about the path rather than
    /// about its profitability.
    pub error: Option<MixedPathError>,
    pub stats: crate::solve::concentrated_liquidity::WalkStats,
}

impl SolveArmOutcome {
    /// The arm ran its search (walk or golden section) and produced `result`
    /// (possibly `None` = no profit found).
    pub(crate) fn walked(
        result: Option<SolvePathResult>,
        stats: crate::solve::concentrated_liquidity::WalkStats,
    ) -> Self {
        Self {
            result,
            refusal: None,
            error: None,
            stats,
        }
    }

    /// The arm declined the shape before any search: the named refusal.
    pub(crate) fn refused(refusal: crate::solve::concentrated_liquidity::WalkRefusal) -> Self {
        Self {
            result: None,
            refusal: Some(refusal),
            error: None,
            stats: crate::solve::concentrated_liquidity::WalkStats::default(),
        }
    }

    /// The arm's search answered a fallible simulation: the quote, or the hop
    /// failure that stopped the arm from pricing one.
    pub(crate) fn from_path_solve(
        result: Result<Option<SolvePathResult>, MixedPathError>,
        stats: crate::solve::concentrated_liquidity::WalkStats,
    ) -> Self {
        match result {
            Ok(result) => Self::walked(result, stats),
            Err(error) => Self {
                result: None,
                refusal: None,
                error: Some(error),
                stats,
            },
        }
    }
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct SolvePathResult {
    /// Optimal input amount (uint256).
    pub optimal_input: U256,
    /// Profit = `final_output` - `consumed_inputs[0]` (uint256).
    /// Uses consumed input (not full specified input) for correct profit
    /// when the first hop partial-fills at a range boundary.
    pub profit: U256,
    /// Per-hop output amounts. `hop_outputs[i]` = output after hop `i`.
    /// For a 2-hop path: `[forward_out, final_output]`.
    pub hop_outputs: Vec<U256>,
    /// Per-hop consumed input amounts. `consumed_inputs[i]` = gross input
    /// actually consumed by hop `i` (including fees). For V2 hops, this
    /// equals the input to that hop. For V3/V4 hops, if the range boundary
    /// is hit, this may be less than the input — the unused remainder is
    /// retained by the caller (matching on-chain partial-fill behavior).
    pub consumed_inputs: Vec<U256>,
    /// Per-hop state nonces captured at resolve time (the staleness gate).
    /// The dispatch seam re-reads each hop's current nonce and skips
    /// candidates whose nonce has advanced — the solver computed against
    /// state the pump has since superseded (the block-N solve used pool@N-1
    /// while on-chain@N has pool@N after a user swap).
    pub state_nonces: Vec<u64>,
    /// Per-hop solver pool state at solve time — for diagnostic cross-
    /// referencing against the sim's captured swaps. Each element is a
    /// hop-family-specific string, e.g.
    /// `"V3:sq=0x...,liq=...,fee=...,zfo=..."` or
    /// `"V2:rin=...,rout=..."`. Empty when the hop type has no pool-state
    /// diagnostic. Populated by `solve_path`; threaded into the
    /// `[sim-diag]` JSON so solver-state vs sim-state can be compared
    /// directly on `no-profit` / revert failures.
    pub solver_pool_states: Vec<String>,
    /// Trust flags for this result (see [`Caveats`]): a NON-EMPTY set means the
    /// amounts are approximate. Copied from [`ResolvedMixedPath::caveats`] at
    /// solve time, so a result computed over a Sparse pool carries
    /// [`Caveats::SPARSE_COVERAGE`] — the operator contract that sparse pools'
    /// solve results are approximate (correctness is not guaranteed for them).
    pub caveats: Caveats,
    /// The pre-sim gas floor's input: one [`HopGasProfile`] per hop, carrying
    /// the family row and the walk's own census at THIS result's optimal input.
    ///
    /// Populated by the solve that produced the result — the walk records the
    /// winning evaluation's census, so admission prices the path without
    /// re-walking it. Empty when the solve surface reported no projection (a
    /// family with no coefficient row, or a hand-built result), which leaves
    /// the path unpriced rather than guessed.
    pub gas_hops: Vec<HopGasProfile>,
}

// ---------------------------------------------------------------------------
// Pure solve + simulate family (ADR-015)
// ---------------------------------------------------------------------------

pub mod solve;

// Re-export the solve dispatcher + the simulate entry points reached by the
// orchestrator/tests so callers can use `crate::solve::solve_path`
// without descending into `solve`. Each family module owns its resolved state
// slice (ADR-071 D1); the Solidly simulate entry is re-exported here too. The
// dispatcher stays in `solve`.
pub use crate::families::balancer_stable::solve::BalancerStableHopState;
pub use crate::families::balancer_weighted::solve::BalancerWeightedHopState;
pub use crate::families::curve_stableswap::solve::CurveStableswapHopState;
pub use crate::families::solidly::solve::SolidlyHopState;
// The solve entry re-exports live at the `solve` root door (ADR-084).

#[cfg(test)]
mod taxonomy_tests {
    //! ADR-059 D1 parity: every `Structure` x variant projects to the solver
    //! hop engine the old hand classification produced. These are the tests
    //! that make a taxonomy change reviewable — a new variant fails to compile
    //! the exhaustive `match`, and a changed mapping fails here.
    use super::HopType;
    use crate::{BalanceVectorVariant, ConcentratedLiquidityVariant, Identity, ReservePairVariant};

    fn reserve_pair(variant: ReservePairVariant) -> Identity {
        Identity::ReservePair { variant, dex: None }
    }

    fn concentrated_liquidity(variant: ConcentratedLiquidityVariant) -> Identity {
        Identity::ConcentratedLiquidity { variant, dex: None }
    }

    fn balance_vector(variant: BalanceVectorVariant) -> Identity {
        Identity::BalanceVector { variant, dex: None }
    }

    fn hop(identity: Identity) -> HopType {
        #[expect(clippy::unwrap_used)] // the taxonomy arm is pinned below
        HopType::try_from(&identity).unwrap()
    }

    #[test]
    fn reserve_pair_projects_to_the_constant_product_or_solidly_engine() {
        assert_eq!(
            hop(reserve_pair(ReservePairVariant::UniswapV2)),
            HopType::V2
        );
        assert_eq!(
            hop(reserve_pair(ReservePairVariant::AerodromeV2 {
                stable: false
            })),
            HopType::V2
        );
        assert_eq!(
            hop(reserve_pair(ReservePairVariant::AerodromeV2 {
                stable: true
            })),
            HopType::SolidlyStable
        );
    }

    #[test]
    fn concentrated_liquidity_projects_to_its_own_engine() {
        assert_eq!(
            hop(concentrated_liquidity(
                ConcentratedLiquidityVariant::UniswapV3
            )),
            HopType::V3
        );
        assert_eq!(
            hop(concentrated_liquidity(
                ConcentratedLiquidityVariant::UniswapV4
            )),
            HopType::V4
        );
    }

    #[test]
    fn balance_vector_projects_to_its_own_solve_branch() {
        assert_eq!(
            hop(balance_vector(BalanceVectorVariant::Curve)),
            HopType::CurveStableswap
        );
        assert_eq!(
            hop(balance_vector(BalanceVectorVariant::BalancerWeighted)),
            HopType::BalancerWeighted
        );
        assert_eq!(
            hop(balance_vector(BalanceVectorVariant::BalancerStable)),
            HopType::BalancerStable
        );
    }
}
