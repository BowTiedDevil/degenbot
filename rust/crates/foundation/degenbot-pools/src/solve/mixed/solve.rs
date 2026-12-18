//! Pure solve + simulate family for mixed multi-hop paths (ADR-015).
//!
//! Receiver-free: `solve_path(&ResolvedMixedPath) -> Option<SolvePathResult>`
//! is the dispatcher; the `solve_*_path_int` arms are golden-section / mixed
//! Möbius searches over the math leaves; the `simulate_*_hop` leaves are the
//! per-hop swap functions the searches call.
//!
//! The concentrated liquidity hop uses `crate::solve::concentrated_liquidity::*` (same crate); the V2 + concentrated liquidity
//! Möbius arms call `crate::solve::mobius_int::*` / `crate::solve::mobius_int_anchor::*`.

use std::collections::BTreeSet;

use alloy::primitives::{U256, U512};

use crate::families::balancer_stable::solve::{
    balancer_stable_hop_lines, solve_balancer_stable_entry, stable_to_math,
};
use crate::families::balancer_weighted::solve::{
    solve_balancer_weighted_entry, weighted_hop_lines, weighted_to_math,
};
use crate::families::concentrated_liquidity::solve::{
    concentrated_liquidity_hop_lines, concentrated_liquidity_to_math, solve_walkable_path_int,
};
use crate::families::curve_stableswap::solve::{curve_hop_lines, curve_to_math, solve_curve_entry};
use crate::families::solidly::solve::{solidly_hop_lines, solidly_to_math, solve_solidly_entry};
use crate::solve::gate::{
    path_profit_bound_with_floor, refuse_lines, reserve_cap_hop_lines, v2_hop_lines, Envelope,
    GateDeps, GateStats, HopMath, Line, PathBoundLines, PrefixCache,
};
use crate::solve::runtime::SolveRuntimeConfig;

use crate::solve::{
    HopType, MixedPathError, MixedPathErrorKind, ResolvedHop, ResolvedMixedPath, SolveArmOutcome,
    SolvePathResult, INT128_MAX,
};

/// The mixed solve entry's whole return: result + typed envelope verdict +
/// returned walk telemetry (no frozen thread-locals on the
/// read-back path).
#[derive(Debug)]
pub struct SolveOutcome {
    pub result: Option<SolvePathResult>,
    /// Set when a solve surface produced no value for a named cause other than
    /// "no profitable composition": a pre-walk refusal, the envelope gate's
    /// rejection (which also rides [`Self::envelope`]), the V4 int128 bound
    /// reject, or a degenerate walk terminal.
    pub refusal: Option<crate::solve::concentrated_liquidity::WalkRefusal>,
    /// Set only when the arm ran and a hop's math leaf refused to price the
    /// quote it would have returned: `result` is `None` for a reason that is
    /// NOT "no profit", and the failing hop rides the error.
    pub error: Option<MixedPathError>,
    /// The gate's typed fact, carried independently of walk telemetry.
    /// Planning maps `Bound` at or below its floor to the no-envelope-profit
    /// rejection; `Unsupported` remains solve-unscreened.
    pub envelope: Envelope,
    pub stats: crate::solve::concentrated_liquidity::WalkStats,
    /// The gate phase counters this solve produced — carried out on the
    /// outcome (the asymmetric twin of `stats`; no thread-local read-back).
    pub gate_stats: GateStats,
}

/// Dispatches based on path composition:
/// - V2-V2: integer-exact Möbius solver (closed-form U512 isqrt)
/// - V3-V3 / V4-V4 / V3-V4 / V4-V3: integer piecewise-Möbius (concentrated liquidity × concentrated liquidity)
/// - V2-V3 / V3-V2 / V2-V4 / V4-V2: mixed integer-exact solver
///
/// A freestanding fn over pure dispatch to the math helpers; the static form
/// lets callers invoke it from parallel iterators without borrowing the engine.
#[must_use]
pub fn solve_path(resolved: &ResolvedMixedPath, gate: &GateDeps<'_>) -> SolveOutcome {
    solve_path_with_min_profit(resolved, U256::ZERO, gate)
}

/// [`solve_path`] with the profit-envelope gate active at floor `min_profit`:
/// when the rigorous upper bound on path profit falls below the floor, the
/// path is provably unprofitable and returns `None` WITHOUT running any
/// walk. See GLOSSARY.md → "Profit envelope gate". The gate's epoch / cache /
/// capture stance rides [`GateDeps`] — `GateDeps::per_block` in the engine,
/// `GateDeps::offline` in tests and replays.
#[must_use]
pub fn solve_path_with_min_profit(
    resolved: &ResolvedMixedPath,
    min_profit: U256,
    gate: &GateDeps<'_>,
) -> SolveOutcome {
    let views: Vec<Option<crate::solve::gate::HopMath<'_>>> =
        resolved.hops.iter().map(hop_math_for).collect();
    let (envelope, mut gate_stats) = path_profit_bound_with_floor(&views, gate, min_profit);
    match envelope {
        // Unsupported families are SOLVED unscreened, never skipped — the
        // gate counts its own verdicts (evaluated / unsupported / cause).
        Envelope::Unsupported(_) => {}
        Envelope::Bound(bound) => {
            // `<=`: a path whose rigorous max profit cannot STRICTLY exceed the
            // floor is unexecutable at that floor (dispatch discards zero-profit
            // results downstream), so skipping is outcome-identical and saves
            // the walk.
            if bound <= min_profit {
                gate_stats.skipped += 1;
                return SolveOutcome {
                    result: None,
                    refusal: Some(
                        crate::solve::concentrated_liquidity::WalkRefusal::EnvelopeRejected,
                    ),
                    error: None,
                    envelope,
                    stats: crate::solve::concentrated_liquidity::WalkStats::default(),
                    gate_stats,
                };
            }
        }
    }
    // Hand the walk the composed envelope bound so its refine windows skip
    // inputs the bound disproves. The query shares the gate's prefix store, so
    // the concentrated liquidity tangent fans and composed prefixes are reused
    // rather than re-derived; its derive/prune/exact-compose counters merge into
    // the returned `GateStats`.
    let walk_env = if gate.runtime.envelope_pruned_refine {
        crate::solve::gate::path_bound_lines_with_stats(
            &views,
            &gate.runtime,
            gate.fan_cache(),
            &mut gate_stats,
        )
    } else {
        None
    };
    let arm = solve_path_inner(resolved, gate, walk_env.as_ref());
    SolveOutcome {
        result: arm.result,
        refusal: arm.refusal,
        error: arm.error,
        envelope,
        stats: arm.stats,
        gate_stats,
    }
}

/// Map one resolved hop to the gate's hop view, or `None` when the family has
/// no rigorous bound (an unmapped hop POISONS the whole path — no skip without
/// a proof). Dispatch is a row lookup on the hop's family plus a one-line
/// delegation to that row's `to_math` projection (ADR-071 D3). Each family's
/// projection lives in its own fn so the two stableswap arms can BORROW the
/// leaf's state slices instead of cloning a `Vec` per hop per candidate path.
fn hop_math_for(hop: &ResolvedHop) -> Option<crate::solve::gate::HopMath<'_>> {
    (family_row_for(hop.hop_type()).to_math.f)(hop)
}

/// The V2 family's gate projection: the resolved constant-product state.
fn v2_to_math(hop: &ResolvedHop) -> Option<HopMath<'_>> {
    match hop {
        ResolvedHop::V2 { state } => Some(HopMath::V2(state)),
        _ => None,
    }
}

/// The refusal rows' projection: no hop view (an unmapped hop poisons the
/// path). Never reached through a family row's `to_math`.
fn refuse_to_math(_hop: &ResolvedHop) -> Option<HopMath<'_>> {
    None
}

/// The family's path-level solve entry (ADR-071 D3): maps a resolved path to
/// its result plus walk telemetry. Dispatch runs ONCE per solve, never per
/// candidate input (ADR-059 D6), so a static fn pointer costs nothing in the
/// hot loop.
pub(crate) type SolveFn =
    fn(&ResolvedMixedPath, &GateDeps<'_>, Option<&PathBoundLines>) -> SolveArmOutcome;

/// The family's `ResolvedHop -> Option<HopMath>` gate projection.
pub(crate) type ToMathFn = fn(&ResolvedHop) -> Option<HopMath<'_>>;

/// The family's envelope line builder — the per-family arm of the former
/// `hop_lines_and_cap_cached` match.
pub(crate) type LinesFn = fn(
    &HopMath<'_>,
    &SolveRuntimeConfig,
    Option<(&PrefixCache, u64)>,
    &mut GateStats,
) -> Option<(Vec<Line>, U256)>;

/// One row of [`FAMILY_DISPATCH`]: the family set a path may present, the
/// family it must present, and the family's entry surface. The row IS the
/// registration (ADR-071 D3): adding a family adds a row, not a central
/// `match` arm.
/// A registered entry fn together with its identity: the fn ITEM's spelling,
/// captured by [`named_fn!`] at the ONE site where the item is coerced into
/// the row's erased fn-pointer field.
///
/// WHY the name and not the pointer's code address: a crate-private fn may be
/// instantiated once per codegen unit, so `std::ptr::fn_addr_eq` on the SAME
/// fn can compare unequal depending on profile flags (the ADR-071 D3 identity
/// gate fails in CI under `CARGO_PROFILE_DEV_DEBUG=0 CARGO_INCREMENTAL=0`
/// while passing locally). The name derives from the same
/// token as the pointer, so it matches iff the same fn item is registered, in
/// every build layout.
pub(crate) struct NamedFn<F> {
    /// The registered entry point.
    pub(crate) f: F,
    /// The registration token's spelling (`stringify!` of the fn item ident).
    /// `cfg(test)`: only the ADR-071 D3 identity gate reads it.
    #[cfg(test)]
    pub(crate) name: &'static str,
}

/// Register an entry fn as [`NamedFn`]: the pointer and its identity come from
/// the SAME token, so a cross-wired registration cannot keep its old name.
macro_rules! named_fn {
    ($f:ident) => {
        NamedFn {
            f: $f,
            #[cfg(test)]
            name: stringify!($f),
        }
    };
}

pub(crate) struct FamilyRow {
    /// Families the path may contain for this row to match (`None` = any).
    allowed: Option<&'static [HopType]>,
    /// A family the path must contain for this row to match.
    required: Option<HopType>,
    /// Whether this row REFUSES the family set it matches: the solve-only
    /// families' `allowed: None` catch-alls. The verdict lives on the row, so
    /// the set a row refuses and the set it registers cannot drift apart.
    refuses: bool,
    /// The family's path-level solve entry.
    pub(crate) solve: NamedFn<SolveFn>,
    /// The family's `ResolvedHop -> Option<HopMath>` projection.
    pub(crate) to_math: NamedFn<ToMathFn>,
    /// The family's envelope line builder.
    pub(crate) lines: NamedFn<LinesFn>,
    /// The family's label token (the `HopMath::family_label` family name).
    pub(crate) label: &'static str,
}

/// The ordered family-set dispatch table. The FIRST row whose `allowed` set
/// contains every present family (and whose `required` family, when set, is
/// present) selects the row. A path matching no row falls to [`WALKABLE_ROW`].
///
/// The order is load-bearing, not cosmetic: a V2+Solidly path must reach the
/// Solidly row before the concentrated liquidity/mixed walk, and a Solidly+concentrated liquidity pairing (or a
/// Solidly hop beside a weighted/stable/Curve hop) must be refused rather
/// than walked. Each refusal row therefore requires its family with no
/// allowed-set constraint — it fires only once the narrower rows above it have
/// all failed.
static FAMILY_DISPATCH: &[FamilyRow] = &[
    // ExactV2: every hop V2 → the integer-exact Möbius solve.
    FamilyRow {
        allowed: Some(&[HopType::V2]),
        required: None,
        solve: named_fn!(solve_exact_v2_entry),
        to_math: named_fn!(v2_to_math),
        lines: named_fn!(v2_hop_lines),
        label: "v2",
        refuses: false,
    },
    // Concentrated liquidity: every hop V3/V4 → the all-concentrated-liquidity walk.
    FamilyRow {
        allowed: Some(&[HopType::V3, HopType::V4]),
        required: None,
        solve: named_fn!(solve_walkable_path_int),
        to_math: named_fn!(concentrated_liquidity_to_math),
        lines: named_fn!(concentrated_liquidity_hop_lines),
        label: "concentrated_liquidity",
        refuses: false,
    },
    // Solidly accept row: V2 ∪ Solidly with ≥1 Solidly hop. A lone Solidly
    // path is the arm's own len<2 concern, not the dispatch's.
    FamilyRow {
        allowed: Some(&[HopType::V2, HopType::SolidlyStable]),
        required: Some(HopType::SolidlyStable),
        solve: named_fn!(solve_solidly_entry),
        to_math: named_fn!(solidly_to_math),
        lines: named_fn!(solidly_hop_lines),
        label: "solidly",
        refuses: false,
    },
    // Solidly refusal row: Solidly beside a concentrated liquidity hop (or a second non-V2 family).
    FamilyRow {
        allowed: None,
        required: Some(HopType::SolidlyStable),
        refuses: true,
        solve: named_fn!(refuse_path),
        to_math: named_fn!(refuse_to_math),
        lines: named_fn!(refuse_lines),
        label: "unsupported",
    },
    // Weighted accept row, then its refusal row beside a concentrated liquidity hop.
    FamilyRow {
        allowed: Some(&[HopType::V2, HopType::BalancerWeighted]),
        required: Some(HopType::BalancerWeighted),
        solve: named_fn!(solve_balancer_weighted_entry),
        to_math: named_fn!(weighted_to_math),
        lines: named_fn!(weighted_hop_lines),
        label: "weighted",
        refuses: false,
    },
    FamilyRow {
        allowed: None,
        required: Some(HopType::BalancerWeighted),
        refuses: true,
        solve: named_fn!(refuse_path),
        to_math: named_fn!(refuse_to_math),
        lines: named_fn!(refuse_lines),
        label: "unsupported",
    },
    // Stable accept row, then its refusal row beside a concentrated liquidity hop / second family.
    FamilyRow {
        allowed: Some(&[HopType::V2, HopType::BalancerStable]),
        required: Some(HopType::BalancerStable),
        solve: named_fn!(solve_balancer_stable_entry),
        to_math: named_fn!(stable_to_math),
        lines: named_fn!(balancer_stable_hop_lines),
        label: "balancer_stable",
        refuses: false,
    },
    FamilyRow {
        allowed: None,
        required: Some(HopType::BalancerStable),
        refuses: true,
        solve: named_fn!(refuse_path),
        to_math: named_fn!(refuse_to_math),
        lines: named_fn!(refuse_lines),
        label: "unsupported",
    },
    // Curve accept row, then its refusal row beside a concentrated liquidity hop.
    FamilyRow {
        allowed: Some(&[HopType::V2, HopType::CurveStableswap]),
        required: Some(HopType::CurveStableswap),
        solve: named_fn!(solve_curve_entry),
        to_math: named_fn!(curve_to_math),
        lines: named_fn!(curve_hop_lines),
        label: "curve_stableswap",
        refuses: false,
    },
    FamilyRow {
        allowed: None,
        required: Some(HopType::CurveStableswap),
        refuses: true,
        solve: named_fn!(refuse_path),
        to_math: named_fn!(refuse_to_math),
        lines: named_fn!(refuse_lines),
        label: "unsupported",
    },
];

/// The mixed V2+concentrated liquidity walk — the fallback for a path matching no row above, and
/// the ONLY cross-family composition the walk supports.
static WALKABLE_ROW: FamilyRow = FamilyRow {
    allowed: None,
    required: None,
    solve: named_fn!(solve_walkable_path_int),
    to_math: named_fn!(refuse_to_math),
    lines: named_fn!(refuse_lines),
    label: "walkable",
    refuses: false,
};

/// The gate-only `ReserveCap` pseudo-family's row. `ReserveCap` is not a hop
/// family (no [`HopType`], never selected by the path ladder) but it is a
/// [`HopMath`] variant, so `HopMath::family_row` needs a registration for its
/// line builder and label. Its `solve` / `to_math` are never reached.
pub(crate) static RESERVE_CAP_ROW: FamilyRow = FamilyRow {
    allowed: None,
    required: None,
    solve: named_fn!(refuse_path),
    to_math: named_fn!(refuse_to_math),
    lines: named_fn!(reserve_cap_hop_lines),
    label: "reserve_cap",
    refuses: false,
};

/// Classify a path by the SET of hop families it contains — the dispatch key.
/// The table is consulted in order and the first matching row wins.
fn row_matches(row: &FamilyRow, families: &BTreeSet<HopType>) -> bool {
    row.required.is_none_or(|f| families.contains(&f))
        && row
            .allowed
            .is_none_or(|allowed| families.iter().all(|f| allowed.contains(f)))
}

fn family_row(families: &BTreeSet<HopType>) -> &'static FamilyRow {
    FAMILY_DISPATCH
        .iter()
        .find(|row| row_matches(row, families))
        .unwrap_or(&WALKABLE_ROW)
}

/// Whether the mixed solver has an accepting composition row for this hop
/// family set — the static, amount-independent composition fact admission
/// reads (ADR-107 D3).
///
/// The row selection IS the verdict: a set reaching a refusal row has no
/// engine for that pairing, while one reaching an accept row (or the walkable
/// default) composes. This answers a question the encoder's per-hop roster
/// cannot: every hop family here may be individually representable and the
/// SET still unsolvable.
#[must_use]
pub fn composes_families(families: &BTreeSet<HopType>) -> bool {
    !family_row(families).refuses
}

/// The row a SINGLE hop family selects — the per-hop analogue of
/// [`family_row`], used by the gate projection and by `HopMath`'s line/label
/// sites. The narrow accept rows sit above the refusal rows, so a singleton
/// set always reaches the family's accept row.
pub(crate) fn family_row_for(ht: HopType) -> &'static FamilyRow {
    let families = BTreeSet::from([ht]);
    FAMILY_DISPATCH
        .iter()
        .find(|row| !row.refuses && row_matches(row, &families))
        .unwrap_or(&WALKABLE_ROW)
}

/// The refusal rows' path entry: no engine for the pairing → the named
/// refusal, never a silent empty result.
fn refuse_path(
    _resolved: &ResolvedMixedPath,
    _gate: &GateDeps<'_>,
    _walk_env: Option<&PathBoundLines>,
) -> SolveArmOutcome {
    SolveArmOutcome::refused(crate::solve::concentrated_liquidity::WalkRefusal::NotWalkable)
}

/// The V2 family's path entry: the integer-exact Möbius solve.
fn solve_exact_v2_entry(
    resolved: &ResolvedMixedPath,
    _gate: &GateDeps<'_>,
    _walk_env: Option<&PathBoundLines>,
) -> SolveArmOutcome {
    let int_hops: Vec<_> = resolved
        .hops
        .iter()
        .filter_map(ResolvedHop::as_v2_state)
        .cloned()
        .collect();
    if int_hops.len() == resolved.hops.len() {
        SolveArmOutcome::walked(
            crate::solve::mobius_int_anchor::anchored_mobius_solve(&int_hops)
                .ok()
                .and_then(|r| {
                    if r.is_profitable && !r.optimal_input.is_zero() && !r.profit.is_zero() {
                        let consumed_inputs = crate::solve::mixed::consumed_inputs_from_hop_outputs(
                            r.optimal_input,
                            &r.hop_outputs,
                        );
                        Some(SolvePathResult {
                            optimal_input: r.optimal_input,
                            profit: r.profit,
                            hop_outputs: r.hop_outputs,
                            consumed_inputs,
                            // A constant-product-only path has no tick map to
                            // census, and the gas floor prices each hop at the
                            // family's flat leg cost.
                            gas_hops: vec![
                                crate::solve::gas_floor::HopGasProfile::V2;
                                int_hops.len()
                            ],
                            ..Default::default()
                        })
                    } else {
                        None
                    }
                }),
            crate::solve::concentrated_liquidity::WalkStats::default(),
        )
    } else {
        SolveArmOutcome::refused(crate::solve::concentrated_liquidity::WalkRefusal::NotWalkable)
    }
}

#[must_use]
#[hotpath::measure(label = "mixed.solve_path_inner")]
pub fn solve_path_inner(
    resolved: &ResolvedMixedPath,
    gate: &GateDeps<'_>,
    walk_env: Option<&crate::solve::gate::PathBoundLines>,
) -> SolveArmOutcome {
    // An invalid (partially-resolved) path has hops missing — don't solve.
    if !resolved.valid {
        return SolveArmOutcome::refused(
            crate::solve::concentrated_liquidity::WalkRefusal::Unresolved,
        );
    }
    // The distinct hop families present in this path — the dispatch key,
    // computed ONCE. [`family_row`] is a set-membership test against it; see
    // [`FAMILY_DISPATCH`] for the ordered row selection.
    let families: BTreeSet<HopType> = resolved.hops.iter().map(ResolvedHop::hop_type).collect();

    // The row lookup IS the dispatch (ADR-071 D3): the selected family's path
    // entry is a fn pointer on the row, so no central `match` arm names it.
    let arm = (family_row(&families).solve.f)(resolved, gate, walk_env);

    let arm = apply_v4_int128_guard(resolved, arm);

    let result = arm.result.map(|mut r| {
        r.state_nonces.clone_from(&resolved.state_nonces);
        // Resolve-time facts ride the result (the feed the dispatch seam's
        // staleness gate and telemetry consume): the path's trust flags are
        // captured at admission, where the per-hop coverage is known, and the
        // solve tree merely carries them — it never re-derives coverage.
        r.caveats = resolved.caveats;
        // The pool-state descriptions are consumed ONLY by the
        // [solver-st] debug sites in the bot - formatting U256s for every
        // solved path every cycle is pure waste unless a debug subscriber
        // is active (RUST_LOG=degenbot::solver=debug turns them back on).
        if !tracing::enabled!(
            target: "degenbot::solver",
            tracing::Level::DEBUG
        ) {
            return r;
        }
        // Capture solver pool state for diagnostic cross-referencing.
        let pool_states: Vec<String> = resolved.hops.iter().map(solver_pool_state).collect();
        r.solver_pool_states = pool_states;
        r
    });
    SolveArmOutcome {
        result,
        refusal: arm.refusal,
        error: arm.error,
        stats: arm.stats,
    }
}

/// The V4 int128 guard: reject a walked value whose V4 hop consumed input or
/// output exceeds `int128_max`, because V4's `toBalanceDelta()` calls
/// `toInt128()` and reverts with `SafeCastOverflow` outside that bound.
fn apply_v4_int128_guard(resolved: &ResolvedMixedPath, arm: SolveArmOutcome) -> SolveArmOutcome {
    if let Some(ref r) = arm.result {
        if r.consumed_inputs.len() != resolved.hops.len()
            || r.hop_outputs.len() != resolved.hops.len()
        {
            return SolveArmOutcome {
                result: None,
                refusal: Some(
                    crate::solve::concentrated_liquidity::WalkRefusal::MalformedWalkResult,
                ),
                error: None,
                stats: arm.stats,
            };
        }
        for (i, hop) in resolved.hops.iter().enumerate() {
            if matches!(hop, ResolvedHop::V4 { .. }) {
                let consumed = r.consumed_inputs[i];
                let output = r.hop_outputs[i];
                if consumed > INT128_MAX || output > INT128_MAX {
                    return SolveArmOutcome {
                        result: None,
                        refusal: Some(
                            crate::solve::concentrated_liquidity::WalkRefusal::Int128Overflow,
                        ),
                        error: None,
                        stats: arm.stats,
                    };
                }
            }
        }
    }
    arm
}

/// One hop's diagnostic pool-state description. Exhaustive over every resolved
/// hop family; a missing range sequence renders its family instead of an empty
/// string so the diagnostic never collapses two families into one value.
fn solver_pool_state(hop: &ResolvedHop) -> String {
    match hop {
        ResolvedHop::V3 { prepared, .. } | ResolvedHop::V4 { prepared, .. } => {
            let family = if matches!(hop, ResolvedHop::V3 { .. }) {
                "V3"
            } else {
                "V4"
            };
            if let Some(range) = prepared.int_seq.ranges.first() {
                #[expect(clippy::cast_possible_truncation)]
                let fee_bps = 10000u64.saturating_sub(range.gamma_numer / 100) as u16;
                format!(
                    "{family}:sq={},liq={},fee={fee_bps},zfo={}",
                    range.sqrt_price_x96, range.liquidity, range.zero_for_one
                )
            } else {
                format!("{family}:noranges")
            }
        }
        ResolvedHop::V2 { state } => {
            format!("V2:rin={},rout={}", state.reserve_in, state.reserve_out)
        }
        ResolvedHop::SolidlyStable { state } => {
            format!(
                "Solidly:r0={},r1={},stable={}",
                state.reserves_0, state.reserves_1, state.stable
            )
        }
        ResolvedHop::BalancerWeighted { state } => format!(
            "BalancerWeighted:bin={},bout={},win={},wout={},fee={}",
            state.balance_in, state.balance_out, state.weight_in, state.weight_out, state.swap_fee
        ),
        ResolvedHop::BalancerStable { state } => format!(
            "BalancerStable:amp={},in={},out={},fee={}",
            state.amp, state.token_index_in, state.token_index_out, state.swap_fee
        ),
        ResolvedHop::CurveStableswap { state } => format!(
            "Curve:amp={},in={},out={},fee={}",
            state.amp, state.token_index_in, state.token_index_out, state.fee
        ),
    }
}

/// Golden-section iteration count for ANCHORED brackets: 25 iterations is the
/// fixed budget for a bracket narrowed around the Möbius optimum. Unanchored
/// full-width brackets size the count to the width instead (see
/// [`solve_golden_section_path_int`]).
const GOLDEN_SECTION_ITERATIONS: usize = 25;

/// Shared golden-section solve template for the stable-family arms (Solidly,
/// Balancer weighted, Balancer stable, Curve stableswap).
///
/// Owns the whole search: the V2-equivalent Möbius bracket hint, the ±5x
/// bracket around the Möbius optimum, the phi-approximated golden loop, and the
/// single evaluation of the loop's closing midpoint that becomes the result.
/// The family-specific parts enter as closures: `simulate` evaluates one
/// candidate input against the real math leaf, and `simulate_outputs` returns
/// the per-hop outputs for the returned input.
///
/// The returned input is that closing midpoint, evaluated ONCE — there is no
/// local re-scan around it. The loop is a unimodal search on the REAL leaf (not
/// on the Möbius model that only supplied the bracket), so it converges to the
/// smooth argmax of the simulated profit curve; the midpoint therefore sits
/// within loop resolution of that argmax, and an integer polish could harvest
/// only the leaf's floor-division jog — the wei-scale staircase the true argmax
/// sits on. That jog is orders of magnitude below any executable profit signal,
/// so the sweep costs simulations without ever changing a dispatch decision.
///
/// Fallible simulation: `simulate` and `simulate_outputs` answer the family's
/// own error type `E` instead of a sentinel. A PROBE that errors steers the
/// bracket as a zero-profit input ([`probe_profit`]); the quote the template
/// RETURNS is evaluated by [`verify_best`], whose error propagates — so a path
/// the leaf cannot price is never reported as an unprofitable one.
pub(crate) fn solve_golden_section_path_int(
    v2_equiv: &[degenbot_math::v2::IntHopState],
    simulate: &impl Fn(U256) -> Result<U256, MixedPathError>,
    simulate_outputs: &impl Fn(U256) -> Result<Vec<U256>, MixedPathError>,
    family: HopType,
    out_of_domain: &impl Fn(&MixedPathError) -> bool,
) -> Result<Option<SolvePathResult>, MixedPathError> {
    use crate::solve::mobius_int::compute_int_mobius_coefficients;
    use crate::solve::mobius_int_anchor::compute_mobius_model_optimal_input;

    // --- Bracket hint (V2-equivalent Möbius) ---
    // The constant-product proxy coefficients serve ONLY to narrow the
    // bracket: the proxy is exact for 50/50-weighted-like paths and
    // approximate otherwise, so it must NOT reject — a non-50/50 weighted
    // path can be profitable while its CP proxy is not (the proxy entry rate
    // misses the w_in/w_out amplification), and a proxy-based rejection is a
    // hard false negative on genuinely profitable paths. Sound profitability
    // screening lives upstream in the profit-envelope gate
    // (`solve_path_with_min_profit`), whose per-family tangent bounds are
    // rigorous; here a wrong hint costs search quality, never correctness.
    // When the proxy finds no anchor (`x_mobius` zero) the search falls back
    // to the full `[1, max_reserve]` bracket with a width-sized iteration
    // count.
    // An unbuildable proxy declines the search: nothing was priced, so there
    // is no quote for the failure to be about.
    let Ok(coeffs) = compute_int_mobius_coefficients(v2_equiv) else {
        return Err(MixedPathError::at(
            MixedPathErrorKind::Unpriceable,
            0,
            family,
        ));
    };
    let x_mobius = compute_mobius_model_optimal_input(&coeffs);

    // --- Bracket: [1, max_reserve], narrowed around the Möbius optimum ---
    let one = U256::from(1u64);
    let five = U256::from(5u64);
    let max_reserve = v2_equiv
        .iter()
        .map(|h| h.reserve_in)
        .max()
        .unwrap_or(U256::ZERO);
    if max_reserve.is_zero() {
        return Err(MixedPathError::at(
            MixedPathErrorKind::Unpriceable,
            0,
            family,
        ));
    }
    let mut x_low = one;
    let mut x_high = max_reserve;
    if !x_mobius.is_zero() {
        let x_center = x_mobius.min(x_high);
        x_low = x_low.max(x_center / five);
        x_high = x_high.min(x_center.saturating_mul(five));
    }
    if x_high <= x_low {
        // Degenerate bracket — fall back to a single-point verification.
        return verify_best(simulate, simulate_outputs, x_low);
    }

    // --- Golden-section search ---
    // Anchor: the per-iteration budget has to resolve the bracket it starts
    // from, and the two bracket classes start from wildly different widths.
    // An ANCHORED bracket is the ±5x window around the Möbius optimum — always
    // within a factor of the model's answer, hence resolvable by a fixed count:
    // 25 iterations was measured on the pinned drift-net corpora (and on the
    // golden-parity matrix), where it lands the midpoint within the leaf's jog
    // of the discrete argmax. An UNANCHORED bracket is the full
    // `[1, max_reserve]` fallback, whose width a fixed count cannot resolve
    // (each iteration keeps phi ≈ 0.618 of the span, ~2^-0.694, so the
    // remaining width after `n` iterations is W·0.618^n regardless of how small
    // W was meant to be): that class sizes the count to the width instead.
    let iterations = if x_mobius.is_zero() {
        let width_bits = 256usize - (x_high - x_low).leading_zeros();
        (width_bits.saturating_sub(2) * 3 / 2).max(GOLDEN_SECTION_ITERATIONS)
    } else {
        GOLDEN_SECTION_ITERATIONS
    };
    // `phi = (sqrt(5) - 1) / 2` ≈ 0.6180339887498949, approximated as the
    // U256 fraction `phi_num / phi_den` and applied to the bracket span in
    // U512 (the span may approach U256 magnitude; the product does not fit
    // in U256 so the multiply is done in U512 then truncated back).
    let phi_num = U256::from(6_180_339_887_498_949u64); // phi * 1e16
    let phi_den = U256::from(10_000_000_000_000_000u64); // 1e16
    let phi_span = |lo: U256, hi: U256| -> U256 {
        let d = U512::from(hi - lo);
        let scaled = d * U512::from(phi_num) / U512::from(phi_den);
        degenbot_math::bigint::narrow_u512_to_u256(scaled)
    };
    let mut x1 = x_high - phi_span(x_low, x_high);
    let mut x2 = x_low + phi_span(x_low, x_high);
    let mut p1 = probe_profit(simulate, x1, out_of_domain)?;
    let mut p2 = probe_profit(simulate, x2, out_of_domain)?;

    for _ in 0..iterations {
        if p1 < p2 {
            x_low = x1;
            x1 = x2;
            p1 = p2;
            x2 = x_low + phi_span(x_low, x_high);
            p2 = probe_profit(simulate, x2, out_of_domain)?;
        } else {
            x_high = x2;
            x2 = x1;
            p2 = p1;
            x1 = x_high - phi_span(x_low, x_high);
            p1 = probe_profit(simulate, x1, out_of_domain)?;
        }
    }

    let x_opt = (x_low + x_high) / U256::from(2u64);
    verify_best(simulate, simulate_outputs, x_opt)
}

/// One golden-section PROBE's profit: the simulated output minus the input.
///
/// A leaf error classified OUT OF DOMAIN by the family predicate (e.g.
/// Balancer's 30%-of-balance cap at a hypothetical oversized probe) reads as
/// zero so it steers the bracket away from the domain edge; every other leaf
/// error propagates, so an internal math failure can never be mistaken for an
/// unprofitable path.
fn probe_profit(
    simulate: &impl Fn(U256) -> Result<U256, MixedPathError>,
    x: U256,
    out_of_domain: &impl Fn(&MixedPathError) -> bool,
) -> Result<U256, MixedPathError> {
    match simulate(x) {
        Ok(out) => Ok(out.saturating_sub(x)),
        Err(error) if out_of_domain(&error) => Ok(U256::ZERO),
        Err(error) => Err(error),
    }
}

/// Result construction for the golden-section template: evaluate the loop's
/// closing midpoint `center` once against the real leaf and build the
/// [`SolvePathResult`] from that evaluation. `Ok(None)` when it is not
/// profitable, `Err` when the leaf cannot price it — the quote the caller would
/// otherwise have to read as an unprofitable zero.
///
/// WHY the midpoint stands in for an integer polish: see
/// [`solve_golden_section_path_int`]'s anchor rationale — the loop converges to
/// the smooth argmax of the real leaf, and the leaf's floor jog is orders of
/// magnitude below any executable profit signal.
fn verify_best<E>(
    simulate: &impl Fn(U256) -> Result<U256, E>,
    simulate_outputs: &impl Fn(U256) -> Result<Vec<U256>, E>,
    center: U256,
) -> Result<Option<SolvePathResult>, E> {
    let profit = simulate(center)?.saturating_sub(center);
    if profit.is_zero() {
        return Ok(None);
    }

    let hop_outputs = simulate_outputs(center)?;
    let consumed_inputs =
        crate::solve::mixed::consumed_inputs_from_hop_outputs(center, &hop_outputs);
    Ok(Some(SolvePathResult {
        optimal_input: center,
        profit,
        hop_outputs,
        consumed_inputs,
        ..Default::default()
    }))
}

// ---------------------------------------------------------------------------
// Profit-envelope gate wiring tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod gate_tests {
    #![expect(clippy::expect_used)]

    use super::*;

    use crate::families::concentrated_liquidity::solve::{
        concentrated_liquidity_hop_lines, concentrated_liquidity_to_math, solve_walkable_path_int,
    };
    use crate::solve::{MixedPathErrorKind, ResolvedMixedPath};
    use crate::Caveats;
    use degenbot_math::v2::IntHopState;
    use degenbot_uniswap::dex_identity::DexVariant;

    fn v2_hop(r_in: u64, r_out: u64) -> ResolvedHop {
        ResolvedHop::V2 {
            state: IntHopState::new(U256::from(r_in), U256::from(r_out), 997_000, 1_000_000),
        }
    }

    /// A V2 round trip priced to net positive at the test reserves: the second
    /// pool returns at ~1.01:1, which clears both 0.997 fees.
    fn profitable_round_trip() -> ResolvedMixedPath {
        ResolvedMixedPath {
            hops: vec![v2_hop(1_000_000, 1_000_000), v2_hop(1_000_000, 1_010_000)],
            valid: true,
            state_nonces: vec![1, 2],
            max_update_block: 0,
            ..Default::default()
        }
    }

    /// The path's resolve-time trust flags ride the solve result: a path
    /// admitted over a Sparse pool yields an APPROXIMATE result, a fully-Tracked
    /// path an exact one. The solve tree never re-derives coverage — it carries
    /// the admission-time flag the resolver captured.
    #[test]
    fn path_caveats_ride_the_solve_result() {
        let mut approximate = profitable_round_trip();
        approximate.caveats = Caveats::SPARSE_COVERAGE;
        let result = solve_path_inner(&approximate, &GateDeps::offline(), None)
            .result
            .expect("the fixture path is profitable");
        assert!(
            result.caveats.contains(Caveats::SPARSE_COVERAGE),
            "a sparse hop's caveat must reach the solve result"
        );

        let exact = profitable_round_trip();
        let result = solve_path_inner(&exact, &GateDeps::offline(), None)
            .result
            .expect("the fixture path is profitable");
        assert!(
            result.caveats.is_empty(),
            "a fully-Tracked path carries no caveat"
        );
    }

    #[test]
    fn zero_floor_gate_matches_ungated_result() {
        let p = profitable_round_trip();
        let gated = solve_path_with_min_profit(&p, U256::ZERO, &GateDeps::offline());
        let ungated = solve_path_inner(&p, &GateDeps::offline(), None);
        assert!(
            gated.result.is_some(),
            "the profitable fixture must survive the zero-floor gate"
        );
        assert_eq!(
            gated.result, ungated.result,
            "offline deps (no prefix cache) must be bit-for-bit identical"
        );
        assert_eq!(gated.gate_stats.evaluated, 1);
        assert_eq!(gated.gate_stats.skipped, 0);
    }

    #[test]
    fn gate_huge_floor_skips_and_counts() {
        let p = profitable_round_trip();
        let r = solve_path_with_min_profit(&p, U256::MAX, &GateDeps::offline());
        assert!(
            r.result.is_none(),
            "infinite floor skips every screened path"
        );
        let stats = r.gate_stats;
        assert_eq!(stats.skipped, 1, "skip must be counted");
        assert_eq!(stats.evaluated, 1);
        assert_eq!(stats.unsupported, 0);
        assert!(matches!(r.envelope, Envelope::Bound(_)));
        assert_eq!(
            r.refusal,
            Some(crate::solve::concentrated_liquidity::WalkRefusal::EnvelopeRejected),
            "a gate rejection is a named refusal, not an unexplained None"
        );
        assert_eq!(r.stats.sims, 0, "gate skip carries no walk simulations");
    }

    #[test]
    fn gate_zero_floor_skips_provably_unprofitable_path() {
        // Identical V2 pools both ways: fees guarantee the round trip can
        // never net positive, so the envelope bound must be ZERO and the
        // path must be skipped even at floor 0.
        let p = ResolvedMixedPath {
            hops: vec![v2_hop(1_000_000, 1_000_000), v2_hop(1_000_000, 1_000_000)],
            valid: true,
            state_nonces: vec![1, 2],
            max_update_block: 0,
            ..Default::default()
        };
        let r = solve_path_with_min_profit(&p, U256::ZERO, &GateDeps::offline());
        assert!(
            r.result.is_none(),
            "fee-dominated round trip must be skipped at floor 0"
        );
        let stats = r.gate_stats;
        assert_eq!(stats.skipped, 1);
        assert_eq!(stats.evaluated, 1);
        assert_eq!(
            r.refusal,
            Some(crate::solve::concentrated_liquidity::WalkRefusal::EnvelopeRejected)
        );
    }

    #[test]
    fn v4_int128_guard_reports_a_named_refusal() {
        let prepared =
            crate::solve::concentrated_liquidity::PreparedConcentratedLiquidityHop::derive(
                std::sync::Arc::new(
                    crate::state::int_v3_hop::IntV3TickRangeSequence::empty_for_fingerprint(),
                ),
            );
        let resolved = ResolvedMixedPath {
            hops: vec![ResolvedHop::V4 { prepared }],
            valid: true,
            state_nonces: vec![1],
            ..Default::default()
        };
        let result = SolvePathResult {
            consumed_inputs: vec![INT128_MAX + U256::from(1u8)],
            hop_outputs: vec![U256::ZERO],
            ..Default::default()
        };
        let arm = SolveArmOutcome::walked(
            Some(result),
            crate::solve::concentrated_liquidity::WalkStats::default(),
        );
        let guarded = apply_v4_int128_guard(&resolved, arm);
        assert!(guarded.result.is_none());
        assert_eq!(
            guarded.refusal,
            Some(crate::solve::concentrated_liquidity::WalkRefusal::Int128Overflow)
        );
    }

    #[test]
    fn golden_section_propagates_a_non_domain_probe_error() {
        use degenbot_math::balancer::BalancerMathError;
        let hops = [
            IntHopState::new(
                U256::from(1_000_000u64),
                U256::from(1_000_000u64),
                997_000,
                1_000_000,
            ),
            IntHopState::new(
                U256::from(1_000_000u64),
                U256::from(1_010_000u64),
                997_000,
                1_000_000,
            ),
        ];
        let res = solve_golden_section_path_int(
            &hops,
            &|_| {
                Err(MixedPathError::at(
                    MixedPathErrorKind::Balancer(BalancerMathError::ZeroDivision),
                    0,
                    HopType::BalancerStable,
                ))
            },
            &|_| Ok(Vec::new()),
            HopType::BalancerStable,
            &|_| false,
        );
        assert!(
            matches!(
                res,
                Err(error) if error.kind == MixedPathErrorKind::Balancer(BalancerMathError::ZeroDivision)
            ),
            "a non-domain leaf error must propagate, never read as zero profit"
        );
    }

    #[test]
    fn golden_section_refuses_unpriceable_proxy_instead_of_ok_none() {
        let hops = [IntHopState::new(U256::ZERO, U256::ZERO, 997, 1_000)];
        let res = solve_golden_section_path_int(
            &hops,
            &|_| Ok(U256::ZERO),
            &|_| Ok(Vec::new()),
            HopType::BalancerStable,
            &|_| true,
        );
        assert!(
            matches!(
                res,
                Err(error) if error.kind == MixedPathErrorKind::Unpriceable
            ),
            "an empty/degenerate hop state is a refusal, not Ok(None)"
        );
    }

    #[test]
    fn v4_int128_guard_refuses_mismatched_result_lengths() {
        let prepared =
            crate::solve::concentrated_liquidity::PreparedConcentratedLiquidityHop::derive(
                std::sync::Arc::new(
                    crate::state::int_v3_hop::IntV3TickRangeSequence::empty_for_fingerprint(),
                ),
            );
        let resolved = ResolvedMixedPath {
            hops: vec![ResolvedHop::V4 { prepared }],
            valid: true,
            state_nonces: vec![1],
            ..Default::default()
        };
        let result = SolvePathResult {
            consumed_inputs: Vec::new(),
            hop_outputs: vec![U256::ZERO],
            ..Default::default()
        };
        let arm = SolveArmOutcome::walked(
            Some(result),
            crate::solve::concentrated_liquidity::WalkStats::default(),
        );
        let guarded = apply_v4_int128_guard(&resolved, arm);
        assert!(guarded.result.is_none());
        assert_eq!(
            guarded.refusal,
            Some(crate::solve::concentrated_liquidity::WalkRefusal::MalformedWalkResult)
        );
    }

    #[test]
    fn every_hop_family_has_a_nonempty_pool_state_description() {
        use crate::families::balancer_stable::solve::BalancerStableHopState;
        use crate::families::balancer_weighted::solve::BalancerWeightedHopState;
        use crate::families::curve_stableswap::solve::CurveStableswapHopState;
        use crate::solve::SolidlyHopState;
        use degenbot_math::balancer::PowVersion;
        use degenbot_math::curve::stableswap::{DVariant, YVariant};
        use degenbot_uniswap::dex_identity::DexVariant;

        let prepared =
            crate::solve::concentrated_liquidity::PreparedConcentratedLiquidityHop::derive(
                std::sync::Arc::new(
                    crate::state::int_v3_hop::IntV3TickRangeSequence::empty_for_fingerprint(),
                ),
            );
        let hops = [
            ResolvedHop::V3 {
                prepared: prepared.clone(),
            },
            ResolvedHop::V4 { prepared },
            v2_hop(1_000, 2_000),
            ResolvedHop::SolidlyStable {
                state: SolidlyHopState {
                    reserves_0: U256::from(1u64),
                    reserves_1: U256::from(2u64),
                    decimals_0: U256::from(1u64),
                    decimals_1: U256::from(1u64),
                    token_in: 0,
                    fee_numer: U256::from(3u64),
                    fee_denom: U256::from(1000u64),
                    stable: true,
                    variant: DexVariant::AerodromeV2Stable,
                },
            },
            ResolvedHop::BalancerWeighted {
                state: BalancerWeightedHopState {
                    balance_in: U256::from(1u64),
                    balance_out: U256::from(2u64),
                    weight_in: U256::from(5u64),
                    weight_out: U256::from(5u64),
                    swap_fee: U256::from(3u64),
                    pow_version: PowVersion::V2,
                    scaling_factor_in: U256::from(1u64),
                    scaling_factor_out: U256::from(1u64),
                },
            },
            ResolvedHop::BalancerStable {
                state: BalancerStableHopState {
                    amp: U256::from(1u64),
                    balances: vec![U256::from(1u64), U256::from(2u64)],
                    token_index_in: 0,
                    token_index_out: 1,
                    invariant: U256::from(3u64),
                    swap_fee: U256::from(3u64),
                    scaling_factor_in: U256::from(1u64),
                    scaling_factor_out: U256::from(1u64),
                },
            },
            ResolvedHop::CurveStableswap {
                state: CurveStableswapHopState {
                    amp: U256::from(1u64),
                    a_precision: U256::from(100u64),
                    xp: vec![U256::from(1u64), U256::from(2u64)],
                    token_index_in: 0,
                    token_index_out: 1,
                    n_coins: U256::from(2u64),
                    fee: U256::from(3u64),
                    fee_denom: U256::from(10_000u64),
                    precision: U256::from(1u64),
                    rate_multiplier_in: U256::from(1u64),
                    rate_multiplier_out: U256::from(1u64),
                    y_variant: YVariant::Standard,
                    d_variant: DVariant::Standard,
                },
            },
        ];
        for hop in &hops {
            let rendered = solver_pool_state(hop);
            assert!(
                !rendered.is_empty(),
                "hop family {hop:?} rendered an empty diagnostic state"
            );
        }
        assert_eq!(solver_pool_state(&hops[0]), "V3:noranges");
        assert_eq!(solver_pool_state(&hops[1]), "V4:noranges");
        assert!(solver_pool_state(&hops[2]).starts_with("V2:"));
        assert!(solver_pool_state(&hops[3]).starts_with("Solidly:"));
        assert!(solver_pool_state(&hops[4]).starts_with("BalancerWeighted:"));
        assert!(solver_pool_state(&hops[5]).starts_with("BalancerStable:"));
        assert!(solver_pool_state(&hops[6]).starts_with("Curve:"));
    }

    #[test]
    fn solidly_and_stableswap_hops_are_now_screened_not_unsupported() {
        // Solidly/Curve/Balancer hops now carry rigorous (or sound
        // reserve-cap) bounds, so the path is EVALUATED by the gate rather
        // than SOLVED unscreened. A single Solidly-stable hop yields a
        // `Some` bound (reserve cap) → `evaluated`, NOT `unsupported`.
        let solidly = ResolvedHop::SolidlyStable {
            state: crate::solve::SolidlyHopState {
                reserves_0: U256::from(1_000_000u64),
                reserves_1: U256::from(1_000_000u64),
                decimals_0: U256::from(1_000_000_000_000_000_000u64),
                decimals_1: U256::from(1_000_000_000_000_000_000u64),
                token_in: 0,
                fee_numer: U256::from(3u64),
                fee_denom: U256::from(1000u64),
                stable: true,
                variant: DexVariant::AerodromeV2Stable,
            },
        };
        let p = ResolvedMixedPath {
            hops: vec![solidly],
            valid: false, // invalid anyway; only counter behavior matters
            state_nonces: vec![],
            max_update_block: 0,
            ..Default::default()
        };
        let r = solve_path_with_min_profit(&p, U256::ZERO, &GateDeps::offline());
        let stats = r.gate_stats;
        assert_eq!(stats.unsupported, 0);
        assert_eq!(stats.evaluated, 1);
    }

    /// The EXACT entry surface each [`HopType`]'s row must register: the
    /// family's gate projection, envelope line builder, and path solve.
    ///
    /// ADR-071 D3 moved family exhaustiveness from the compiler into the
    /// `family_dispatch_table_...` test, because the dispatch table is DATA.
    /// This `match` gives the compiler its nag back for the one fact the
    /// table cannot carry: it has NO wildcard arm, so adding a `HopType`
    /// variant fails compilation of the test until the new variant's
    /// registration is named here.
    /// The entry-row identity comparison (ADR-071 D3 amendment), shared by the
    /// gate above and its teeth check below so the two cannot diverge: `None`
    /// when the row registers exactly the family's own entry fns, otherwise
    /// the first offending field as (field, registered, expected).
    fn entry_identity_mismatch(
        row: &FamilyRow,
        expected: &(
            &'static str,
            NamedFn<ToMathFn>,
            NamedFn<LinesFn>,
            NamedFn<SolveFn>,
        ),
    ) -> Option<(&'static str, &'static str, &'static str)> {
        if row.to_math.name != expected.1.name {
            return Some(("to_math", row.to_math.name, expected.1.name));
        }
        if row.lines.name != expected.2.name {
            return Some(("lines", row.lines.name, expected.2.name));
        }
        if row.solve.name != expected.3.name {
            return Some(("solve", row.solve.name, expected.3.name));
        }
        None
    }

    /// ADR-107 D3: the static composition fact admission reads. The refusal
    /// rows and the accept rows are the whole verdict, so this pins both sides:
    /// a set the solver composes, and the sets it refuses.
    #[test]
    fn composes_families_matches_the_dispatch_rows() {
        let set =
            |families: &[HopType]| -> BTreeSet<HopType> { families.iter().copied().collect() };

        for families in [
            vec![HopType::V2],
            vec![HopType::V3],
            vec![HopType::V4],
            vec![HopType::V3, HopType::V4],
            vec![HopType::V2, HopType::V3],
            vec![HopType::V2, HopType::V3, HopType::V4],
            vec![HopType::V2, HopType::SolidlyStable],
            vec![HopType::V2, HopType::BalancerWeighted],
            vec![HopType::V2, HopType::BalancerStable],
            vec![HopType::V2, HopType::CurveStableswap],
        ] {
            assert!(
                composes_families(&set(&families)),
                "{families:?} composes in the dispatch table"
            );
        }

        for families in [
            vec![HopType::SolidlyStable, HopType::V3],
            vec![HopType::BalancerWeighted, HopType::V3],
            vec![HopType::BalancerStable, HopType::BalancerWeighted],
            vec![HopType::CurveStableswap, HopType::V4],
            vec![
                HopType::V2,
                HopType::BalancerStable,
                HopType::BalancerWeighted,
            ],
        ] {
            assert!(
                !composes_families(&set(&families)),
                "{families:?} is refused by the dispatch table"
            );
        }

        for &family in &[
            HopType::SolidlyStable,
            HopType::BalancerWeighted,
            HopType::BalancerStable,
            HopType::CurveStableswap,
        ] {
            assert!(
                composes_families(&set(&[HopType::V2, family])),
                "{family:?} composes beside V2"
            );
            assert!(
                !composes_families(&set(&[HopType::V3, family])),
                "{family:?} is refused beside concentrated liquidity"
            );
        }

        assert_eq!(
            FAMILY_DISPATCH.iter().filter(|row| row.refuses).count(),
            4,
            "the four solve-only families own exactly one refusal row each"
        );
    }

    /// ADR-059 D1 + ADR-107 D3: [`HopType::capability_family`] is the
    /// declaration table's key, so a hop's solve branch and its declared
    /// composition verdict cannot be keyed by two different families.
    #[test]
    fn capability_family_is_the_declaration_table_key() {
        use crate::{capabilities, Arm, ENCODER_FAMILIES};

        for &hop in HopType::ALL {
            let family = hop.capability_family();
            let caps = capabilities(Arm::Settlement, family)
                .expect("every solver family owns a settlement declaration row");
            assert!(family.is_solver(), "{hop:?} projects onto a solver family");
            assert_eq!(
                caps.compose,
                ENCODER_FAMILIES.contains(&family),
                "{hop:?}: compose must track the encoder roster"
            );
        }

        assert_eq!(
            HopType::SolidlyStable.capability_family(),
            crate::Family::SolidlyStable,
            "the species bit survives the hop projection"
        );
    }

    /// Teeth for [`entry_identity_mismatch`]: the seeded cross-wire
    /// `to_math: named_fn!(weighted_to_math)` in the V2 row must fail the
    /// identity comparison, naming the offending field. Built from the same
    /// `named_fn!`/`expected_entry` pair the gate uses, so a registration that
    /// stops being distinguishable cannot keep a green gate.
    #[test]
    fn family_dispatch_identity_gate_rejects_a_cross_wired_registration() {
        let cross_wired = FamilyRow {
            allowed: Some(&[HopType::V2]),
            required: None,
            refuses: false,
            solve: named_fn!(solve_exact_v2_entry),
            to_math: named_fn!(weighted_to_math), // the seeded cross-wire
            lines: named_fn!(v2_hop_lines),
            label: "v2",
        };
        let expected = expected_entry(HopType::V2);
        assert_eq!(cross_wired.label, expected.0);
        assert_eq!(
            entry_identity_mismatch(&cross_wired, &expected).map(|(field, ..)| field),
            Some("to_math"),
            "the seeded cross-wire must fail the entry-row identity gate"
        );
    }

    fn expected_entry(
        ht: HopType,
    ) -> (
        &'static str,
        NamedFn<ToMathFn>,
        NamedFn<LinesFn>,
        NamedFn<SolveFn>,
    ) {
        match ht {
            HopType::V2 => (
                "v2",
                named_fn!(v2_to_math),
                named_fn!(v2_hop_lines),
                named_fn!(solve_exact_v2_entry),
            ),
            HopType::V3 | HopType::V4 => (
                "concentrated_liquidity",
                named_fn!(concentrated_liquidity_to_math),
                named_fn!(concentrated_liquidity_hop_lines),
                named_fn!(solve_walkable_path_int),
            ),
            HopType::SolidlyStable => (
                "solidly",
                named_fn!(solidly_to_math),
                named_fn!(solidly_hop_lines),
                named_fn!(solve_solidly_entry),
            ),
            HopType::BalancerWeighted => (
                "weighted",
                named_fn!(weighted_to_math),
                named_fn!(weighted_hop_lines),
                named_fn!(solve_balancer_weighted_entry),
            ),
            HopType::BalancerStable => (
                "balancer_stable",
                named_fn!(stable_to_math),
                named_fn!(balancer_stable_hop_lines),
                named_fn!(solve_balancer_stable_entry),
            ),
            HopType::CurveStableswap => (
                "curve_stableswap",
                named_fn!(curve_to_math),
                named_fn!(curve_hop_lines),
                named_fn!(solve_curve_entry),
            ),
        }
    }

    /// Guard that [`HopType::ALL`] lists every variant exactly once.
    ///
    /// The or-pattern names every variant, so a new variant fails compilation
    /// of THIS match; the count assertion then catches a variant that is
    /// named in the enum but left out of (or duplicated in) `HopType::ALL`.
    fn assert_all_variants_listed() {
        let mut covered = 0usize;
        for &ht in HopType::ALL {
            match ht {
                HopType::V2
                | HopType::V3
                | HopType::V4
                | HopType::SolidlyStable
                | HopType::BalancerWeighted
                | HopType::BalancerStable
                | HopType::CurveStableswap => covered += 1,
            }
        }
        assert_eq!(
            covered, 7,
            "HopType::ALL must list every HopType variant exactly once"
        );
    }

    /// Pin [`family_row`]'s row selection directly — every row of the accepted
    /// [`FAMILY_DISPATCH`] table plus the `WALKABLE_ROW` default — so a future
    /// row reorder or predicate edit cannot silently change the selection.
    ///
    /// WHY the FOUR refusal rows and the default exist: a path that pairs a
    /// Solidly, Balancer, or Curve hop with a concentrated liquidity hop — or
    /// with a second such family — has no single engine. The per-hop family
    /// solvers are incompatible with concentrated liquidity tick-range
    /// enumeration, so such a path MUST be refused, not silently composed. The rows above
    /// each refusal row are the narrower accept rows; the refusal rows are the
    /// `allowed: None` catch-alls that fire only once those fail. `WALKABLE_ROW`
    /// is the fallback — the mixed V2+concentrated liquidity case, the ONLY cross-family
    /// composition the walk supports — and a refusal that fell through to it
    /// would walk an unsupported path. The empty-set case is defensive: an
    /// empty family set is vacuously `⊆ {V2}`, so it selects the V2 row exactly
    /// as the old vacuous `all_v2` did.
    #[test]
    fn family_dispatch_table_selects_the_row_the_old_ladder_selected() {
        let set =
            |families: &[HopType]| -> BTreeSet<HopType> { families.iter().copied().collect() };

        // Every case names the SELECTED ROW by its `label` token: the row IS
        // the registration (ADR-071 D3), so the label is the row's identity.
        let cases: &[(&[HopType], &str)] = &[
            // V2 row: every hop V2 (a SET, so a duplicate V2 collapses).
            (&[HopType::V2], "v2"),
            (&[HopType::V2, HopType::V2], "v2"),
            // concentrated liquidity row: every hop concentrated liquidity (V3/V4).
            (&[HopType::V3], "concentrated_liquidity"),
            (&[HopType::V4], "concentrated_liquidity"),
            (&[HopType::V3, HopType::V4], "concentrated_liquidity"),
            // Solidly accept row: V2 ∪ Solidly with ≥1 Solidly hop. A lone
            // Solidly path is the family's own len<2 concern, not dispatch's.
            (&[HopType::V2, HopType::SolidlyStable], "solidly"),
            (&[HopType::SolidlyStable], "solidly"),
            // Solidly refusal row: Solidly beside a concentrated liquidity hop (or two concentrated-liquidity hops).
            (&[HopType::SolidlyStable, HopType::V3], "unsupported"),
            (
                &[HopType::SolidlyStable, HopType::V3, HopType::V4],
                "unsupported",
            ),
            // Weighted accept row, then its refusal row beside a concentrated liquidity hop.
            (&[HopType::V2, HopType::BalancerWeighted], "weighted"),
            (&[HopType::BalancerWeighted, HopType::V3], "unsupported"),
            // Stable accept row, then its refusal row beside a concentrated liquidity hop and
            // beside a second non-V2 family.
            (&[HopType::V2, HopType::BalancerStable], "balancer_stable"),
            (
                &[HopType::BalancerStable, HopType::BalancerWeighted],
                "unsupported",
            ),
            (
                &[
                    HopType::V2,
                    HopType::BalancerStable,
                    HopType::BalancerWeighted,
                ],
                "unsupported",
            ),
            // Curve accept row, then its refusal row beside a concentrated liquidity hop.
            (&[HopType::V2, HopType::CurveStableswap], "curve_stableswap"),
            (&[HopType::CurveStableswap, HopType::V3], "unsupported"),
            // Walkable default: mixed V2+concentrated liquidity is the only cross-family walk; the
            // set is unordered, so the hop order must not matter.
            (&[HopType::V2, HopType::V3], "walkable"),
            (&[HopType::V2, HopType::V3, HopType::V4], "walkable"),
            (&[HopType::V3, HopType::V2], "walkable"),
            // Defensive empty set: vacuously ⊆ {V2} → the V2 row.
            (&[], "v2"),
        ];

        for (families, expected) in cases {
            assert_eq!(
                family_row(&set(families)).label,
                *expected,
                "family_row({families:?}) selected the wrong row"
            );
        }

        // Exhaustiveness moves from the compiler to this named assertion
        // (ADR-071 D3): EVERY family's entry surface — the gate projection,
        // the envelope line builder, and the path solve its row registers —
        // must appear in the table, registering the EXACT fn the family owns.
        // A dropped row, a refusal stub, or a CROSS-WIRED live builder (e.g.
        // the concentrated liquidity row pointing at `weighted_hop_lines`) fails here: the check
        // is POSITIVE identity, not merely "not the refusal stub".
        //
        // Identity is the fn ITEM's spelling, captured by `named_fn!` at the
        // registration site from the same token that becomes the pointer —
        // never the fn's code ADDRESS. `ptr::fn_addr_eq` compares addresses of
        // crate-private fns, which rustc may instantiate once per codegen
        // unit; the same fn then compares unequal across profile flags
        // (this gate fails in CI under `CARGO_PROFILE_DEV_DEBUG=0
        // CARGO_INCREMENTAL=0` while passing locally). Names match iff the
        // same ident is registered, in every build layout.
        //
        // The compiler's nag is restored by `expected_entry`, whose exhaustive
        // `match` fails compilation on a new `HopType` variant until its
        // registration is named; `assert_all_variants_listed` guards that
        // `HopType::ALL` carries every variant.
        assert_all_variants_listed();
        for &hop_type in HopType::ALL {
            let expected = expected_entry(hop_type);
            let row = family_row_for(hop_type);
            assert_eq!(row.label, expected.0, "{hop_type:?} entry row label");
            assert!(
                !row.refuses,
                "{hop_type:?} singleton must select its accept row, never a refusal row"
            );
            assert_eq!(
                entry_identity_mismatch(row, &expected),
                None,
                "{hop_type:?} entry row must register the family's own entry fns, not a cross-wired or refusal pointer (mismatch is (field, registered, expected))"
            );
        }
    }

    /// The singleton row lookup filters refusal rows explicitly, so reversing
    /// the table's declaration order cannot turn a family's projection into
    /// `refuse_to_math` and solve the path unscreened.
    #[test]
    fn singleton_family_rows_are_order_independent() {
        #[expect(clippy::filter_next)]
        fn pick(iter: impl Iterator<Item = &'static FamilyRow>, ht: HopType) -> &'static FamilyRow {
            iter.filter(|row| {
                !row.refuses
                    && row.required.is_none_or(|f| f == ht)
                    && row.allowed.is_none_or(|allowed| allowed.contains(&ht))
            })
            .next()
            .unwrap_or(&WALKABLE_ROW)
        }
        for &ht in HopType::ALL {
            assert_eq!(
                family_row_for(ht).label,
                pick(FAMILY_DISPATCH.iter(), ht).label
            );
            assert_eq!(
                family_row_for(ht).label,
                pick(FAMILY_DISPATCH.iter().rev(), ht).label,
                "{ht:?} row selection must not depend on declaration order"
            );
        }
    }

    /// A Solidly hop whose `token_in` names no direction: the leaf reverts for
    /// every amount, so no quote on this path exists. Volatile, with the
    /// direction the gate reads (`token_in != 0` orients the reserves from
    /// `reserves_1` to `reserves_0`) priced above 1:1, so the envelope gate sees
    /// a profitable shape and runs the arm instead of pre-skipping it.
    fn unpriceable_solidly_hop() -> ResolvedHop {
        ResolvedHop::SolidlyStable {
            state: crate::solve::SolidlyHopState {
                reserves_0: U256::from(1_100_000u64),
                reserves_1: U256::from(1_000_000u64),
                decimals_0: U256::from(1_000_000u64),
                decimals_1: U256::from(1_000_000u64),
                token_in: 2,
                fee_numer: U256::from(3u64),
                fee_denom: U256::from(1000u64),
                stable: false,
                variant: DexVariant::AerodromeV2Volatile,
            },
        }
    }

    fn unpriceable_path() -> ResolvedMixedPath {
        ResolvedMixedPath {
            hops: vec![v2_hop(1_000_000, 1_000_000), unpriceable_solidly_hop()],
            valid: true,
            state_nonces: vec![1, 2],
            max_update_block: 0,
            ..Default::default()
        }
    }

    /// An arm that ran and could not price its quote says so: `result: None`
    /// (nothing executable) AND the named hop failure, never a zero-output
    /// quote the caller would read as "unprofitable".
    #[test]
    fn an_unpriceable_hop_is_a_named_error_not_an_unprofitable_result() {
        let outcome = solve_path_inner(&unpriceable_path(), &GateDeps::offline(), None);
        assert!(outcome.result.is_none());
        assert!(
            outcome.refusal.is_none(),
            "the arm ran its search; it did not decline the shape"
        );
        assert_eq!(
            outcome.error,
            Some(MixedPathError {
                hop_index: 1,
                family: HopType::SolidlyStable,
                kind: MixedPathErrorKind::Solidly(
                    degenbot_math::solidly::SolidlyMathError::InvalidTokenIn
                ),
            })
        );
    }

    /// The typed failure renders for an operator and composes as an error: the
    /// message names the failing hop, the engine family, and the leaf's own
    /// reason, and the value is a `std::error::Error`.
    #[test]
    fn a_mixed_path_error_renders_the_hop_the_family_and_the_leaf_reason() {
        let error = MixedPathError {
            hop_index: 1,
            family: HopType::SolidlyStable,
            kind: MixedPathErrorKind::Solidly(
                degenbot_math::solidly::SolidlyMathError::InvalidTokenIn,
            ),
        };
        let rendered = error.to_string();
        assert!(
            rendered.contains("hop 1"),
            "the message must name the failing hop index: {rendered}"
        );
        assert!(
            rendered.contains(HopType::SolidlyStable.as_tag()),
            "the message must name the engine family: {rendered}"
        );
        assert!(
            rendered.contains("InvalidTokenIn"),
            "the message must carry the leaf's own reason: {rendered}"
        );
        let composed: &dyn std::error::Error = &error;
        assert!(
            composed.source().is_none(),
            "the leaf errors are not `Error`s here, so the failure has no inner source"
        );
    }

    /// The failure reaches the solve entry's whole return, not just the arm's:
    /// a consumer reading [`SolveOutcome`] sees the hop that could not be
    /// priced.
    #[test]
    fn the_solve_outcome_carries_the_hop_failure() {
        let outcome =
            solve_path_with_min_profit(&unpriceable_path(), U256::ZERO, &GateDeps::offline());
        assert!(outcome.result.is_none());
        assert_eq!(
            outcome.error.map(|error| (error.hop_index, error.family)),
            Some((1, HopType::SolidlyStable))
        );
    }
}
