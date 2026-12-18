//! Diagnostic state snapshots for the mixed Uniswap engine.
//!
//! Provides a read-only view of the engine's current pool state for a
//! registered path. Intended for debugging simulation failures. All access is
//! synchronous and does not mutate engine state.
//!
//! ## Ground truth: captured swaps
//!
//! `[sim-diag]` reads the inspector's **captured swaps**, which ARE the
//! byte-exact ground truth because the capture comes from the executed sim.
//! There is no second on-chain quote authority and no RPC re-fetch: the
//! classifier compares each captured swap's output amount against the
//! solver-reported `hop_outputs[i]` — `SolverCalc` = mismatch, `Encoding` = all
//! match but the sim reverted.
//!
//! This module provides the pure typed field-diff utilities (`FieldDiff`,
//! `compute_field_diffs`) and the engine-state-read half (`DiagnosticPoolState`,
//! `DiagnosticHop`, `DiagnosticPathState`, `diagnostic_path_state`). The
//! `DiagnosticHop` comparison fields (`onchain_state`, `diff`, `drift`,
//! `field_drift`) default empty so the JSON shape stays stable for a future
//! lightweight drift detector fed by `compute_field_diffs`.
use super::{ArbitrageEngine, ClampStatus};
use ::degenbot_pools::solve::{HopType, MixedPoolRef};
use alloy::primitives::{Address, U256};
use serde::{Deserialize, Serialize};
/// A single typed field-level divergence between the engine's view of a pool
/// and the on-chain snapshot. The string rendering is the single
/// source of truth for the legacy human-readable `DiagnosticHop::diff` entry:
/// `to_diff_string()` reproduces the exact `"<field>: engine=<v>, onchain=<v>"`
/// shape callers and tests already depend on.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FieldDiff {
    /// Field name (e.g. `reserve_in`, `sqrt_price_x96`, `tick`, `liquidity`).
    pub field: String,
    /// Engine-side value, rendered exactly as it appeared in the diff string.
    pub engine: String,
    /// On-chain-side value, rendered exactly as it appeared in the diff string.
    pub onchain: String,
}
impl FieldDiff {
    /// Render the legacy `"<field>: engine=<engine>, onchain=<onchain>"` line.
    #[must_use]
    pub fn to_diff_string(&self) -> String {
        format!(
            "{}: engine={}, onchain={}",
            self.field, self.engine, self.onchain
        )
    }
}
/// `skip_serializing_if` helper: skip `drift` when it is `false` (the common
/// no-drift case) so the default JSON stays compact.
///
/// `serde`'s `skip_serializing_if` passes the field by reference, so this must
/// take `&bool` despite clippy wanting pass-by-value.
#[expect(clippy::trivially_copy_pass_by_ref)]
fn is_false(b: &bool) -> bool {
    !*b
}
/// Compute typed field-level differences between engine and on-chain pool
/// state. Pure — no RPC. Single source of truth for `diff`: a future
/// lightweight drift detector calls this and derives `DiagnosticHop::diff`
/// lines via `FieldDiff::to_diff_string`, so the two never drift.
///
/// Fields compared per family:
/// - V2: `reserve_in`, `reserve_out`
/// - V3/V4: `sqrt_price_x96`, `tick`, `liquidity` (identical for both concentrated liquidity
///   families — merged with `|`)
///
/// Only true divergences are returned (matching fields are omitted). A
/// cross-family mismatch (e.g. engine V2 vs onchain V3) is recorded as a
/// single `FieldDiff { field: "pool_family" }` so the analyzer sees non-empty
/// `field_drift` instead of silently empty diffs.
#[must_use]
pub fn compute_field_diffs(
    engine: &DiagnosticPoolState,
    onchain: &DiagnosticPoolState,
) -> Vec<FieldDiff> {
    let mut diffs = Vec::new();
    let mut push = |field: &str, eng: String, chain: String| {
        if eng != chain {
            diffs.push(FieldDiff {
                field: field.to_string(),
                engine: eng,
                onchain: chain,
            });
        }
    };
    match (engine, onchain) {
        (
            DiagnosticPoolState::V2 {
                reserve_in: e_rin,
                reserve_out: e_rout,
                ..
            },
            DiagnosticPoolState::V2 {
                reserve_in: c_rin,
                reserve_out: c_rout,
                ..
            },
        ) => {
            push("reserve_in", e_rin.clone(), c_rin.clone());
            push("reserve_out", e_rout.clone(), c_rout.clone());
        }
        (
            DiagnosticPoolState::V3 {
                sqrt_price_x96: e_sp,
                tick: e_tick,
                liquidity: e_liq,
                ..
            },
            DiagnosticPoolState::V3 {
                sqrt_price_x96: c_sp,
                tick: c_tick,
                liquidity: c_liq,
                ..
            },
        )
        | (
            DiagnosticPoolState::V4 {
                sqrt_price_x96: e_sp,
                tick: e_tick,
                liquidity: e_liq,
                ..
            },
            DiagnosticPoolState::V4 {
                sqrt_price_x96: c_sp,
                tick: c_tick,
                liquidity: c_liq,
                ..
            },
        ) => {
            push("sqrt_price_x96", e_sp.clone(), c_sp.clone());
            push("tick", e_tick.to_string(), c_tick.to_string());
            push("liquidity", e_liq.clone(), c_liq.clone());
        }
        (engine, onchain) => {
            push(
                "pool_family",
                engine.family_tag().to_string(),
                onchain.family_tag().to_string(),
            );
        }
    }
    diffs
}
/// A snapshot of a single pool's state, formatted for diagnostics.
///
/// Numeric values are stored as hex strings so the output is
/// JSON-serializable without custom `U256` serializers and is easy to
/// compare against RPC results.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "pool_family")]
pub enum DiagnosticPoolState {
    /// V2 constant-product pool state.
    V2 {
        address: String,
        /// Reserve of the input token, accounting for the path direction.
        reserve_in: String,
        /// Reserve of the output token, accounting for the path direction.
        reserve_out: String,
        /// Fee denominator (e.g. 1000 for 0.3%).
        fee_denom: String,
        /// Gamma numerator — retained fraction after fees (e.g. 997).
        gamma_numer: String,
    },
    /// V3 concentrated-liquidity pool state.
    V3 {
        address: String,
        token0: String,
        token1: String,
        fee: u32,
        tick_spacing: i32,
        sqrt_price_x96: String,
        tick: i32,
        liquidity: String,
    },
    /// V4 concentrated-liquidity pool state.
    V4 {
        pool_manager: String,
        pool_id: String,
        currency0: String,
        currency1: String,
        fee: u32,
        tick_spacing: i32,
        hook_flags: u16,
        hooks: String,
        sqrt_price_x96: String,
        tick: i32,
        liquidity: String,
    },
    /// The typed verdict for a hop family with no authoritative quote at this
    /// seam: Curve, Balancer (weighted and stable), and Solidly have no
    /// byte-exact twin, so none of the hop's figures were verified. `reason`
    /// carries the clamp's own status for such a hop, so the snapshot speaks the
    /// merge's vocabulary instead of inventing a second one.
    Unsupported {
        #[serde(with = "hop_family_serde")]
        family: HopType,
        reason: ClampStatus,
    },
}

/// The short diagnostic tag for a hop family — the ONE spelling the snapshot's
/// `hop_type` column, its `path_type` string, and an unsupported verdict's
/// family all share.
#[must_use]
fn hop_type_tag(hop: HopType) -> &'static str {
    match hop {
        HopType::V2 => "V2",
        HopType::V3 => "V3",
        HopType::V4 => "V4",
        HopType::SolidlyStable => "Solidly",
        HopType::BalancerWeighted => "BalW",
        HopType::BalancerStable => "BalS",
        HopType::CurveStableswap => "Crv",
    }
}

/// The serde wire form of an unsupported verdict's `family`: [`hop_type_tag`],
/// so the verdict's family and the hop's own tag can never disagree.
mod hop_family_serde {
    use super::hop_type_tag;
    use ::degenbot_pools::solve::HopType;
    use serde::{Deserialize, Deserializer, Serializer};

    // `serialize_with` hands the field by reference by contract.
    #[expect(clippy::trivially_copy_pass_by_ref)]
    pub(super) fn serialize<S: Serializer>(
        family: &HopType,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(hop_type_tag(*family))
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<HopType, D::Error> {
        let raw = String::deserialize(deserializer)?;
        HopType::ALL
            .iter()
            .copied()
            .find(|hop| hop_type_tag(*hop) == raw)
            .ok_or_else(|| serde::de::Error::custom(format!("unknown hop family {raw:?}")))
    }
}

impl DiagnosticPoolState {
    /// The unsupported verdict for `family`: no authoritative quote exists at
    /// this seam, so the clamp's status for that hop is `Unverified`.
    #[must_use]
    fn unsupported(family: HopType) -> Self {
        Self::Unsupported {
            family,
            reason: ClampStatus::Unverified,
        }
    }
    /// Short family tag used by `compute_field_diffs` for the cross-family
    /// mismatch case (e.g. engine V2 vs onchain V3).
    #[must_use]
    pub fn family_tag(&self) -> &'static str {
        match self {
            Self::V2 { .. } => "V2",
            Self::V3 { .. } => "V3",
            Self::V4 { .. } => "V4",
            Self::Unsupported { family, .. } => hop_type_tag(*family),
        }
    }
}
/// A single hop inside a diagnostic path snapshot.
///
/// The onchain-comparison fields (`onchain_state`, `diff`, `drift`,
/// `field_drift`) are retained on the struct but stay at default (no fetch
/// populates them) after the `fetch_onchain` retirement. A future
/// lightweight drift detector may repopulate them via `compute_field_diffs`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DiagnosticHop {
    /// Zero-based position of the hop in the path.
    pub position: usize,
    /// Short hop-type tag: the family's [`hop_type_tag`] spelling.
    pub hop_type: String,
    /// Whether the hop is zero-for-one in the path direction.
    pub zero_for_one: bool,
    /// The hop's typed engine-state verdict: the family's real state, or the
    /// typed `Unsupported` verdict when no authoritative quote exists.
    pub engine_state: DiagnosticPoolState,
    /// On-chain state fetched after the lock was released (`None` — the
    /// `fetch_onchain` half is unused; retained for a future lightweight drift
    /// detector).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub onchain_state: Option<DiagnosticPoolState>,
    /// Human-readable field-level differences between engine and chain.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diff: Vec<String>,
    /// True iff ANY field differs between `engine_state` and `onchain_state`
    /// `false` when no on-chain fetch ran or every fetched field
    /// matched.
    #[serde(default, skip_serializing_if = "is_false")]
    pub drift: bool,
    /// Typed field-level differences engine vs on-chain. Empty when
    /// the fetch was skipped or every field matched. The `diff` strings are
    /// derived from these (`FieldDiff::to_diff_string`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub field_drift: Vec<FieldDiff>,
}
/// Diagnostic snapshot for a single registered mixed path.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DiagnosticPathState {
    /// Rust path ID.
    pub path_id: u64,
    /// Path type string, e.g. "V2-V3".
    pub path_type: String,
    /// Block number associated with the engine results when the snapshot
    /// was taken. Falls back to `last_processed_block` if no results yet.
    pub solve_block: Option<u64>,
    /// The engine's last-applied block at the moment this snapshot was taken
    /// (the engine's `last_processed_block`). Distinct from `solve_block`
    /// (which is the *published* solve block = `results_block`): when
    /// `engine_processed_block > solve_block`, the engine has advanced past
    /// the published solve block by the time `[sim-diag]` reads live
    /// `engine_state` — so any visible `drift` against an onchain fetch pinned
    /// to `solve_block` is a SNAPSHOT TIMING ARTIFACT (the post-publish swap
    /// the live engine read includes but the pinned `solve_block` RPC
    /// excludes), NOT a real publish-time state lag. The analyzer
    /// classifies this case as `DriftArtifact`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine_processed_block: Option<u64>,
    /// Block number at which on-chain state was fetched, if a fetch was
    /// attempted. Always `None` after the `fetch_onchain` retirement.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub onchain_block: Option<u64>,
    /// The hop snapshots.
    pub hops: Vec<DiagnosticHop>,
    /// The solver's reported optimal input for this path; threaded in
    /// from the settlement-arbitrage strategy's `simulate_path_on_evm`). `None` until
    /// populated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub optimal_input: Option<String>,
    /// The solver's reported per-hop output amounts in path order;
    /// threaded in from the settlement-arbitrage strategy's `simulate_path_on_evm`). Empty
    /// until populated.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hop_outputs: Vec<String>,
    /// Call data that produced the revert, if captured from a sim failure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_calldata: Option<String>,
    /// Revert selector or decoded reason, if available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revert_info: Option<String>,
}
impl DiagnosticPathState {
    /// Create a new diagnostic snapshot for a path.
    #[must_use]
    pub fn new(path_id: u64, solve_block: Option<u64>) -> Self {
        Self {
            path_id,
            path_type: String::new(),
            solve_block,
            engine_processed_block: None,
            onchain_block: None,
            hops: Vec::new(),
            optimal_input: None,
            hop_outputs: Vec::new(),
            failed_calldata: None,
            revert_info: None,
        }
    }
}
// ---------------------------------------------------------------------------
// Formatting helpers
// ---------------------------------------------------------------------------
fn fmt_addr(addr: Address) -> String {
    addr.to_checksum(None)
}
fn fmt_u256(value: U256) -> String {
    format!("0x{value:x}")
}
fn u256_to_hex(value: U256) -> String {
    format!("0x{value:x}")
}
/// Snapshot the engine-owned state for every hop in `path_id`.
///
/// Takes `&ArbitrageEngine` (the caller already holds the engine lock) and
/// copies the immutable pool refs and current scalar state from each
/// sub-engine under its own `read_at(LockSite::Solver)` window. No RPC calls
/// are made here.
///
/// Returns `None` if the path is not registered. A crate-internal free
/// function: the stage surface owns the public seam.
#[must_use]
pub(crate) fn diagnostic_path_state(
    engine: &ArbitrageEngine,
    path_id: u64,
) -> Option<DiagnosticPathState> {
    let path = engine.registry.get(path_id)?;
    let solve_block = if engine.cycle.cursor.coordinates().is_anchored() {
        Some(engine.cycle.cursor.coordinates().results_block)
    } else {
        engine.cycle.cursor.coordinates().last_processed_block
    };
    let mut snapshot = DiagnosticPathState::new(path_id, solve_block);
    // capture the engine's last-applied block alongside the
    // published `solve_block`. When `engine_processed_block >
    // solve_block`, the engine has advanced past the published solve block
    // by the time the snapshot is read, so visible drift against an
    // onchain fetch pinned to `solve_block` is a SNAPSHOT TIMING ARTIFACT
    // (post-publish swap included in live engine_state but excluded by the
    // pinned RPC), not real publish-time lag.
    snapshot.engine_processed_block = engine.cycle.cursor.coordinates().last_processed_block;
    // ADR-003: V2 state lives in BotState. One core-lock window covers all
    // V2 lookups in this loop; V3/V4 state still reads the per-family
    // block engines (disjoint fields, immutable borrows coexist).
    let core = engine
        .core
        .read_at(degenbot_substrate::state_lock::LockSite::Solver);
    let type_tags: Vec<&str> = path
        .pools
        .iter()
        .map(|r| hop_type_tag(r.hop_type))
        .collect();
    snapshot.path_type = type_tags.join("-");
    for (position, pool_ref) in path.pools.iter().enumerate() {
        // A twin-verified family reads its real state; a family with no
        // authoritative quote answers the typed `Unsupported` verdict itself. A
        // twin-verified family whose pool is absent from the snapshot is the SAME
        // verdict — nothing was verified — with a diff naming the missing pool,
        // so the absence stays visible without a fabricated pool record.
        let (engine_state, diff) = match build_engine_pool_state(&core, pool_ref) {
            Some(state) => (state, Vec::new()),
            None => (
                DiagnosticPoolState::unsupported(pool_ref.hop_type),
                vec![format!("missing pool_key={} in engine", pool_ref.pool_key)],
            ),
        };
        snapshot.hops.push(DiagnosticHop {
            position,
            hop_type: type_tags[position].to_string(),
            zero_for_one: pool_ref.zero_for_one,
            engine_state,
            onchain_state: None,
            diff,
            drift: false,
            field_drift: Vec::new(),
        });
    }
    // The store holds a clamp report per path; the diagnostic threads the
    // figures it carries onto the snapshot.
    let row = engine.cycle.results.get(&path_id);
    thread_solver_result_onto_snapshot(&mut snapshot, row.as_deref().map(|report| &report.result));
    Some(snapshot)
}
/// Thread the solver's `optimal_input` + `hop_outputs` (the solver's REPORTED
/// per-hop amounts — the EXPECTED basis the classifier compares captured
/// swaps against) onto the snapshot. Captured swaps replace the recompute, so
/// no recompute-population half lives here.
fn thread_solver_result_onto_snapshot(
    snapshot: &mut DiagnosticPathState,
    solve_result: Option<&::degenbot_pools::solve::SolvePathResult>,
) {
    let Some(result) = solve_result else {
        return;
    };
    snapshot.optimal_input = Some(u256_to_hex(result.optimal_input));
    snapshot.hop_outputs = result.hop_outputs.iter().map(|v| u256_to_hex(*v)).collect();
}
/// Build the per-hop [`DiagnosticPoolState`] from a locked [`BotState`] snapshot.
///
/// Returns `None` only when a twin-verified family's pool is absent from the
/// sub-engine; the caller turns that into the same typed `Unsupported` verdict
/// plus a "missing pool" diff. The families with no authoritative quote answer
/// the verdict here, so no placeholder record stands in for them.
fn build_engine_pool_state(
    core: &degenbot_substrate::BotState,
    pool_ref: &MixedPoolRef,
) -> Option<DiagnosticPoolState> {
    match pool_ref.hop_type {
        HopType::V2 => {
            let state = core.pool_slice::<degenbot_pools::V2PoolState>(pool_ref.pool_key)?;
            let identity = core.pool_slice::<degenbot_pools::V2PoolIdentity>(pool_ref.pool_key)?;
            let (reserve_in, reserve_out, gamma_numer, fee_denom) = if pool_ref.zero_for_one {
                (
                    state.reserve0.to::<U256>(),
                    state.reserve1.to::<U256>(),
                    identity.fee_token0.gamma_numer(),
                    identity.fee_token0.denominator(),
                )
            } else {
                (
                    state.reserve1.to::<U256>(),
                    state.reserve0.to::<U256>(),
                    identity.fee_token1.gamma_numer(),
                    identity.fee_token1.denominator(),
                )
            };
            Some(DiagnosticPoolState::V2 {
                address: fmt_addr(identity.address),
                reserve_in: fmt_u256(reserve_in),
                reserve_out: fmt_u256(reserve_out),
                fee_denom: format!("0x{fee_denom:x}"),
                gamma_numer: format!("0x{gamma_numer:x}"),
            })
        }
        HopType::V3 => {
            let state = core.pool_slice::<degenbot_pools::V3PoolState>(pool_ref.pool_key)?;
            let identity = core.pool_slice::<degenbot_pools::V3PoolIdentity>(pool_ref.pool_key)?;
            Some(DiagnosticPoolState::V3 {
                address: fmt_addr(identity.address),
                token0: fmt_addr(identity.token0),
                token1: fmt_addr(identity.token1),
                fee: identity.fee,
                tick_spacing: identity.tick_spacing,
                sqrt_price_x96: fmt_u256(state.sqrt_price_x96),
                tick: state.tick,
                liquidity: format!("0x{:x}", state.liquidity),
            })
        }
        HopType::V4 => {
            let state = core.pool_slice::<degenbot_pools::V4PoolState>(pool_ref.pool_key)?;
            let identity = core.pool_slice::<degenbot_pools::V4PoolIdentity>(pool_ref.pool_key)?;
            Some(DiagnosticPoolState::V4 {
                pool_manager: fmt_addr(identity.pool_manager),
                pool_id: format!("0x{}", alloy::hex::encode(identity.pool_id)),
                currency0: identity.pool_key.currency0.to_checksum(None),
                currency1: identity.pool_key.currency1.to_checksum(None),
                fee: identity.pool_key.fee,
                tick_spacing: identity.pool_key.tick_spacing,
                hook_flags: ::degenbot_pools::derive_hook_flags(identity.pool_key.hooks),
                hooks: identity.pool_key.hooks.to_checksum(None),
                sqrt_price_x96: fmt_u256(state.sqrt_price_x96),
                tick: state.tick,
                liquidity: format!("0x{:x}", state.liquidity),
            })
        }
        HopType::SolidlyStable
        | HopType::BalancerWeighted
        | HopType::BalancerStable
        | HopType::CurveStableswap => Some(DiagnosticPoolState::unsupported(pool_ref.hop_type)),
    }
}
#[expect(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#[cfg(test)]
mod tests {
    use crate::arb_engine::lifecycle::{last_processed_block, register_path};
    use crate::arb_engine::path_registry::PathRegistration;
    use crate::arb_engine::solve_cycle::ClampStatus;
    use crate::arb_engine::test_harness::{metered, run_test_cycle};
    use crate::arb_engine::{ArbitrageEngine, DiagnosticPathState};
    use ::degenbot_pools::solve::{HopType, MixedPoolRef, PoolHop};
    use alloy::primitives::{aliases::U112, Address, U256};
    use degenbot_pools::PoolTickCoverage;
    use degenbot_pools::RegisterV3PoolParams as V3Params;
    use degenbot_pools::{RegisterV4PoolParams as V4Params, V4PoolKey};
    use hashbrown::HashMap;
    fn usdc(amount: u64) -> U112 {
        (U256::from(amount) * U256::from(10u64).pow(U256::from(6))).to::<U112>()
    }
    fn weth(amount: u64) -> U112 {
        (U256::from(amount) * U256::from(10u64).pow(U256::from(18))).to::<U112>()
    }
    #[test]
    #[expect(clippy::too_many_lines)]
    fn diagnostic_path_state_captures_mixed_hops() {
        let mut engine = ArbitrageEngine::new();
        // V2 pool
        let v2_fwd = engine.register_v2_pool(
            Address::from([0x11u8; 20]),
            usdc(1_500_000),
            weth(800),
            997,
            1000,
        );
        // V3 pool
        let mut tick_data = HashMap::new();
        tick_data.insert(
            60,
            degenbot_pools::TickInfo {
                liquidity_gross: alloy::primitives::U128::from(300),
                liquidity_net: 150i128,
                block: 0,
            },
        );
        let v3_key = engine.register_v3_pool(&V3Params {
            address: Address::from([0x22u8; 20]),
            token0: Address::from([0u8; 20]),
            token1: Address::from([1u8; 20]),
            fee: 3000,
            tick_spacing: 60,
            factory: Address::ZERO,
            sqrt_price_x96: U256::from(79_228_162_514_264_337_593_543_950_336_u128),
            liquidity: 1_000_000,
            tick: 0,
            tick_data,
            update_block: 0,
            coverage: PoolTickCoverage::Tracked,
            fetcher: None,
            ..Default::default()
        });
        // V4 pool
        let mut v4_tick_data = HashMap::new();
        v4_tick_data.insert(
            10,
            degenbot_pools::TickInfo {
                liquidity_gross: alloy::primitives::U128::from(400),
                liquidity_net: 200i128,
                block: 0,
            },
        );
        let v4_fwd = engine
            .register_v4_pool(&V4Params {
                pool_manager: Address::from([0x33u8; 20]),
                pool_id: [0x44u8; 32],
                pool_key: V4PoolKey {
                    currency0: Address::from([2u8; 20]),
                    currency1: Address::from([3u8; 20]),
                    fee: 500,
                    tick_spacing: 10,
                    hooks: Address::ZERO,
                },
                state_view: Address::ZERO,
                protocol_fee: 0,
                sqrt_price_x96: U256::from(79_228_162_514_264_337_593_543_950_336_u128),
                liquidity: 2_000_000,
                tick: 0,
                tick_data: v4_tick_data,
                update_block: 0,
                tick_data_block: None,
                coverage: PoolTickCoverage::Tracked,
                fetcher: None,
                known_bitmap_words: Vec::new(),
            })
            .expect("V4 registration failed");
        // Mixed V2 -> V3 -> V4 -> Curve path: the three twin-verified families
        // keep their real engine state, and the Curve hop — which has no
        // byte-exact twin at the clamp seam — carries the typed unsupported
        // verdict instead of a fabricated pool record.
        let curve_key = 4_242;
        let path_id = engine
            .registry
            .commit(PathRegistration {
                signature: vec![
                    (v2_fwd, true),
                    (v3_key, false),
                    (v4_fwd, true),
                    (curve_key, true),
                ],
                pool_refs: vec![
                    MixedPoolRef {
                        hop_type: HopType::V2,
                        pool_key: v2_fwd,
                        zero_for_one: true,
                    },
                    MixedPoolRef {
                        hop_type: HopType::V3,
                        pool_key: v3_key,
                        zero_for_one: false,
                    },
                    MixedPoolRef {
                        hop_type: HopType::V4,
                        pool_key: v4_fwd,
                        zero_for_one: true,
                    },
                    MixedPoolRef {
                        hop_type: HopType::CurveStableswap,
                        pool_key: curve_key,
                        zero_for_one: true,
                    },
                ],
            })
            .expect("commit");
        let snapshot = super::diagnostic_path_state(&engine, path_id).expect("path should exist");
        assert_eq!(snapshot.path_id, path_id);
        assert_eq!(snapshot.path_type, "V2-V3-V4-Crv");
        assert_eq!(snapshot.hops.len(), 4);
        // V2 hop
        assert!(matches!(
            snapshot.hops[0].engine_state,
            super::DiagnosticPoolState::V2 { .. }
        ));
        // V3 hop
        if let super::DiagnosticPoolState::V3 { fee, .. } = snapshot.hops[1].engine_state {
            assert_eq!(fee, 3000);
        } else {
            panic!("expected V3 state");
        }
        // V4 hop
        if let super::DiagnosticPoolState::V4 { fee, .. } = snapshot.hops[2].engine_state {
            assert_eq!(fee, 500);
        } else {
            panic!("expected V4 state");
        }
        // The unsupported hop is a typed verdict, not a substituted V2 record.
        assert!(
            matches!(
                &snapshot.hops[3].engine_state,
                super::DiagnosticPoolState::Unsupported {
                    family: HopType::CurveStableswap,
                    reason: ClampStatus::Unverified
                }
            ),
            "the Curve hop must report its typed unsupported verdict, got {:?}",
            snapshot.hops[3].engine_state
        );
        // Round-trip through JSON should succeed, verdict intact.
        let json = serde_json::to_string(&snapshot).expect("snapshot should serialize");
        assert!(
            json.contains(r#""pool_family":"Unsupported""#),
            "the verdict names its own tag: {json}"
        );
        let parsed: DiagnosticPathState =
            serde_json::from_str(&json).expect("snapshot should deserialize");
        assert!(
            matches!(
                &parsed.hops[3].engine_state,
                super::DiagnosticPoolState::Unsupported {
                    family: HopType::CurveStableswap,
                    reason: ClampStatus::Unverified
                }
            ),
            "the verdict survives the JSON round-trip, got {:?}",
            parsed.hops[3].engine_state
        );
    }
    #[test]
    fn diagnostic_path_state_returns_none_for_unknown_path() {
        let engine = ArbitrageEngine::new();
        assert!(super::diagnostic_path_state(&engine, 1234).is_none());
    }
    /// the snapshot's `engine_processed_block` (the engine's
    /// last-applied block at snapshot time) MUST be present so the analyzer
    /// can distinguish post-publish snapshot timing artifacts (engine advanced
    /// past the published `solve_block`) from real publish-time state lags.
    /// a solve cycle advances `last_processed_block` to `block`
    /// (`EngineStages::run_solve_cycle`); the snapshot's
    /// `engine_processed_block == last_processed_block()`.
    #[test]
    fn diagnostic_path_state_includes_engine_processed_block() {
        let mut engine = ArbitrageEngine::new();
        let v2_fwd = engine.register_v2_pool(
            Address::from([0x11u8; 20]),
            usdc(1_500_000),
            weth(800),
            997,
            1000,
        );
        let v2_sec = engine.register_v2_pool(
            Address::from([0x13u8; 20]),
            usdc(1_600_000),
            weth(850),
            997,
            1000,
        );
        let path_id = register_path(
            &mut engine,
            vec![
                PoolHop {
                    pool_id: v2_fwd,
                    zero_for_one: true,
                },
                PoolHop {
                    pool_id: v2_sec,
                    zero_for_one: true,
                },
            ],
        )
        .unwrap();
        // No solve_dirty yet → both `solve_block` and
        // `engine_processed_block` are `None`.
        let snap = super::diagnostic_path_state(&engine, path_id).expect("path exists");
        assert_eq!(snap.engine_processed_block, last_processed_block(&engine,));
        assert_eq!(snap.engine_processed_block, None);
        // Drive a cycle at 123 → last_processed_block = Some(123).
        run_test_cycle(&mut engine, 123, &metered(), &[]);
        let snap = super::diagnostic_path_state(&engine, path_id).expect("path exists");
        assert_eq!(
            snap.engine_processed_block,
            last_processed_block(&engine,),
            "engine_processed_block must mirror last_processed_block"
        );
        assert_eq!(snap.engine_processed_block, Some(123));
        // Advance: a cycle at 124 → last_processed_block = Some(124).
        run_test_cycle(&mut engine, 124, &metered(), &[]);
        let snap = super::diagnostic_path_state(&engine, path_id).expect("path exists");
        assert_eq!(snap.engine_processed_block, Some(124));
        // JSON round-trip preserves the field.
        let json = serde_json::to_string(&snap).expect("serializes");
        let parsed: DiagnosticPathState = serde_json::from_str(&json).expect("deserializes");
        assert_eq!(parsed.engine_processed_block, Some(124));
    }
    // -----------------------------------------------------------------
    // Structured typed drift fields — pure field-diff utilities
    // -----------------------------------------------------------------
    /// A V2 hop whose engine `reserve_in` / `reserve_out` both diverge from the
    /// on-chain snapshot yields TWO `FieldDiff` entries (`reserve_in`,
    /// `reserve_out`), `drift == true`, and the derived `diff` strings preserve
    /// the legacy `"<field>: engine=<v>, onchain=<v>"` shape exactly.
    #[test]
    fn field_diff_v2_divergent_reserves_sets_drift_and_field_drift() {
        let engine_state = super::DiagnosticPoolState::V2 {
            address: "0x0000000000000000000000000000000000001111".to_string(),
            reserve_in: "0x01".to_string(),
            reserve_out: "0x02".to_string(),
            fee_denom: "0x03e8".to_string(),
            gamma_numer: "0x03e5".to_string(),
        };
        let onchain_state = super::DiagnosticPoolState::V2 {
            address: "0x0000000000000000000000000000000000001111".to_string(),
            reserve_in: "0xff".to_string(),
            reserve_out: "0xee".to_string(),
            fee_denom: "0x03e8".to_string(),
            gamma_numer: "0x03e5".to_string(),
        };
        let diffs = super::compute_field_diffs(&engine_state, &onchain_state);
        assert_eq!(diffs.len(), 2, "both reserves diverge → two field diffs");
        assert_eq!(diffs[0].field, "reserve_in");
        assert_eq!(diffs[0].engine, "0x01");
        assert_eq!(diffs[0].onchain, "0xff");
        assert_eq!(diffs[1].field, "reserve_out");
        assert_eq!(diffs[1].engine, "0x02");
        assert_eq!(diffs[1].onchain, "0xee");
        // drift is exactly "field_drift is non-empty".
        let drift = !diffs.is_empty();
        assert!(drift);
        // Derived diff strings match the legacy format byte-for-byte.
        assert_eq!(
            diffs[0].to_diff_string(),
            "reserve_in: engine=0x01, onchain=0xff"
        );
        assert_eq!(
            diffs[1].to_diff_string(),
            "reserve_out: engine=0x02, onchain=0xee"
        );
    }
    /// A V2 hop whose reserves match the on-chain snapshot yields NO field
    /// diffs and `drift == false` (the matching-hop case).
    #[test]
    fn field_diff_v2_matching_reserves_no_drift() {
        let engine_state = super::DiagnosticPoolState::V2 {
            address: "0x0000000000000000000000000000000000001111".to_string(),
            reserve_in: "0x01".to_string(),
            reserve_out: "0x02".to_string(),
            fee_denom: "0x03e8".to_string(),
            gamma_numer: "0x03e5".to_string(),
        };
        let onchain_state = super::DiagnosticPoolState::V2 {
            address: "0x0000000000000000000000000000000000001111".to_string(),
            reserve_in: "0x01".to_string(),
            reserve_out: "0x02".to_string(),
            fee_denom: "0x03e8".to_string(),
            gamma_numer: "0x03e5".to_string(),
        };
        let diffs = super::compute_field_diffs(&engine_state, &onchain_state);
        assert!(diffs.is_empty(), "matching state → no field diffs");
    }
    /// `diagnostic_path_state` threads the solver's `optimal_input` +
    /// `hop_outputs` onto the snapshot when the path has recorded solve
    /// results. Drives `thread_solver_result_onto_snapshot` directly with a
    /// synthetic `SolvePathResult`.
    #[test]
    fn thread_solver_result_populates_snapshot_fields() {
        let reserve_in = U256::from(1_000_000_000_000_u64);
        let amount_in = U256::from(1_000_000_000_u64);
        let mut snapshot = super::DiagnosticPathState::new(7, Some(42));
        snapshot.hops.push(super::DiagnosticHop {
            position: 0,
            hop_type: "V2".to_string(),
            zero_for_one: true,
            engine_state: super::DiagnosticPoolState::V2 {
                address: String::new(),
                reserve_in: format!("0x{reserve_in:x}"),
                reserve_out: "0x02".to_string(),
                fee_denom: "0x3e8".to_string(),
                gamma_numer: "0x3e5".to_string(),
            },
            onchain_state: None,
            diff: Vec::new(),
            drift: false,
            field_drift: Vec::new(),
        });
        let hop_outputs = vec![U256::from(123_u64)];
        let solve_result = ::degenbot_pools::solve::SolvePathResult {
            optimal_input: amount_in,
            profit: U256::from(1_u64),
            hop_outputs: hop_outputs.clone(),
            consumed_inputs: vec![amount_in],
            state_nonces: vec![],
            solver_pool_states: vec![],
            ..Default::default()
        };
        super::thread_solver_result_onto_snapshot(&mut snapshot, Some(&solve_result));
        assert_eq!(
            snapshot.optimal_input.as_deref(),
            Some(format!("0x{amount_in:x}").as_str())
        );
        assert_eq!(
            snapshot.hop_outputs,
            hop_outputs
                .iter()
                .map(|v| format!("0x{v:x}"))
                .collect::<Vec<_>>()
        );
    }

    /// Every family without a byte-exact twin answers with the ONE typed verdict
    /// — `Unsupported { family, reason: Unverified }` — never a `None` and never
    /// a fabricated pool record standing in for state the engine does not read.
    #[test]
    fn diagnostic_path_state_names_every_unsupported_family_as_a_typed_verdict() {
        const UNREGISTERED: u64 = 4_242;
        let mut engine = ArbitrageEngine::new();
        for (index, family) in [
            HopType::SolidlyStable,
            HopType::BalancerWeighted,
            HopType::BalancerStable,
            HopType::CurveStableswap,
        ]
        .into_iter()
        .enumerate()
        {
            let pool_key = UNREGISTERED + u64::try_from(index).expect("small index");
            let path_id = engine
                .registry
                .commit(PathRegistration {
                    signature: vec![(pool_key, true)],
                    pool_refs: vec![MixedPoolRef {
                        hop_type: family,
                        pool_key,
                        zero_for_one: true,
                    }],
                })
                .expect("commit");
            let snapshot =
                super::diagnostic_path_state(&engine, path_id).expect("path should exist");
            let hop = &snapshot.hops[0];
            assert!(
                matches!(
                    &hop.engine_state,
                    super::DiagnosticPoolState::Unsupported {
                        family: reported,
                        reason: ClampStatus::Unverified
                    } if *reported == family
                ),
                "family {family:?} must report its own unsupported verdict, got {:?}",
                hop.engine_state
            );
            assert!(
                hop.diff.is_empty(),
                "an unsupported family is a verdict, not a missing-pool placeholder: {:?}",
                hop.diff
            );
            assert_eq!(hop.hop_type, super::hop_type_tag(family));
            assert_eq!(hop.engine_state.family_tag(), super::hop_type_tag(family));
        }
    }

    /// A twin-verified family whose pool is absent from the engine snapshot is
    /// the SAME typed verdict — nothing was verified — and the diff names the
    /// pool that is missing. No zeroed pool record is fabricated in its place.
    #[test]
    fn diagnostic_path_state_reports_a_missing_pool_as_a_typed_verdict() {
        const MISSING: u64 = 4_242;
        let mut engine = ArbitrageEngine::new();
        let path_id = engine
            .registry
            .commit(PathRegistration {
                signature: vec![(MISSING, true)],
                pool_refs: vec![MixedPoolRef {
                    hop_type: HopType::V3,
                    pool_key: MISSING,
                    zero_for_one: true,
                }],
            })
            .expect("commit");
        let snapshot = super::diagnostic_path_state(&engine, path_id).expect("path should exist");
        let hop = &snapshot.hops[0];
        assert!(
            matches!(
                &hop.engine_state,
                super::DiagnosticPoolState::Unsupported {
                    family: HopType::V3,
                    reason: ClampStatus::Unverified
                }
            ),
            "a missing pool is an unverified hop, not a fabricated pool record: {:?}",
            hop.engine_state
        );
        assert_eq!(
            hop.diff,
            vec![format!("missing pool_key={MISSING} in engine")]
        );
    }
}
