// Dev-only harness: offline replay + profiler for captured *mixed*
// V2+concentrated liquidity solver fixtures. Pedantic lints production code denies are relaxed.
#![expect(
    clippy::cast_lossless,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    clippy::map_unwrap_or,
    clippy::print_stderr,
    clippy::print_stdout,
    clippy::too_many_lines,
    clippy::type_complexity,
    clippy::unnecessary_cast
)]

//! Offline heavy mixed V2+concentrated liquidity path replay harness with N-repeat stable timing.
//! Mirrors `concentrated_liquidity_solve_replay` for paths that dispatch to
//! `solve_piecewise` (V2→V3→V3, V2→V3→V4, …).
//!
//! Usage:
//!   `cargo run -p degenbot-solver-lab --features capture-fixtures --bin mixed_solve_replay -- [<capture.jsonl>]`
//!   `DR_REPLAY_ITERS=25`   // more reps for tighter p95 (default 9)
//!
//! Re-reads a `heavy_mixed_solve_captures.jsonl`-FORMAT capture produced by
//! the live hook
//! (`arb_engine::solver_capture` `DEGENBOT_SOLVER_CAPTURE=1`), rebuilds
//! `IntHopState` per V2 hop + `IntV3TickRangeSequence` per concentrated liquidity hop from the
//! captured fields, and re-runs `solve_piecewise` — the exact
//! decomposed call `mixed::solve_mixed_path_int` makes — OFFLINE, with no
//! bot / RPC / DB. Each path is solved N times; the median / p95 / min wall
//! time is the stable A/B signal. Per-run nondeterminism is flagged (the solver
//! is pure math).
//!
//! # Bottleneck-localization note
//!
//! The capture records `measured.time_us` for the FULL `solve_path_with_min`
//! call (profit-envelope gate + resolve + the decomposed solver). This harness
//! re-runs only the decomposed solver entry
//! (`solve_piecewise`; the prepared hops are derived once per path, so
//! the rep loop measures the solve). If the replay time ≪ `measured.time_us`,
//! the bottleneck is NOT the
//! active-set walk — it lives in the profit-envelope gate or the resolve phase
//! (which run before the decomposed solver). The walk-stats line
//! (`pieces/sims/steps/refine`) then confirms: zeros mean the walk never ran
//! (gate skipped), which localizes the cost to the gate.
//!
//! Two-sided golden gate: exits 1 (so CI blocks merge) if a non-null golden is
//! under-shot past `PROFIT_EPS` or over-shot past `OVER_SHOOT_TOLERANCE_WEI`,
//! or if reps disagree.

use std::sync::Arc;

use alloy::primitives::U256;
use degenbot_math::v2::IntHopState;
use degenbot_pools::solve::concentrated_liquidity::{
    solve_piecewise, MixedHopView, PreparedConcentratedLiquidityHop, WalkStats,
};
use degenbot_pools::state::int_v3_hop::IntV3TickRangeSequence;
use degenbot_solver_lab::capture_rows::{capture_arg, range, str_field, u256};
use serde_json::Value;

const PROFIT_EPS: u128 = 100_000;
const OVER_SHOOT_TOLERANCE_WEI: u128 = 8;

/// Parse the captured per-hop discriminant into the decomposed-solver inputs.
/// Returns `(v2_hops, concentrated_liquidity_sequences, hop_order)`.
fn parse_path(
    doc: &Value,
) -> Result<
    (
        Vec<Option<IntHopState>>,
        Vec<Option<IntV3TickRangeSequence>>,
        Vec<bool>,
    ),
    String,
> {
    let hops = doc.get("hops").and_then(Value::as_array).ok_or("hops")?;
    let hop_order: Vec<bool> = doc
        .get("hop_order")
        .and_then(Value::as_array)
        .ok_or("hop_order")?
        .iter()
        .map(|b| b.as_bool().unwrap_or(false))
        .collect();
    if hop_order.len() != hops.len() {
        return Err(format!(
            "hop_order len {} != hops len {}",
            hop_order.len(),
            hops.len()
        ));
    }
    let mut v2_hops = Vec::with_capacity(hops.len());
    let mut concentrated_liquidity_seqs = Vec::with_capacity(hops.len());
    for hop in hops {
        let kind = hop.get("kind").and_then(Value::as_str).ok_or("kind")?;
        match kind {
            "V2" => {
                // Captured gamma/fee as decimal strings (U256 in the live
                // struct); IntHopState::new takes u64 (V2 fees always fit).
                let g = str_field(hop, "gamma_numer")?
                    .parse::<u64>()
                    .map_err(|e| e.to_string())?;
                let d = str_field(hop, "fee_denom")?
                    .parse::<u64>()
                    .map_err(|e| e.to_string())?;
                v2_hops.push(Some(IntHopState::new(
                    u256(&str_field(hop, "reserve_in")?)?,
                    u256(&str_field(hop, "reserve_out")?)?,
                    g,
                    d,
                )));
                concentrated_liquidity_seqs.push(None);
            }
            "concentrated_liquidity" => {
                let ranges = hop
                    .get("ranges")
                    .and_then(Value::as_array)
                    .ok_or("ranges")?
                    .iter()
                    .map(range)
                    .collect::<Result<Vec<_>, _>>()?;
                v2_hops.push(None);
                concentrated_liquidity_seqs.push(IntV3TickRangeSequence::new(ranges).ok());
            }
            other => return Err(format!("unknown hop kind {other}")),
        }
    }
    Ok((v2_hops, concentrated_liquidity_seqs, hop_order))
}

fn pct(sorted: &[u128], p: f64) -> u128 {
    if sorted.is_empty() {
        return 0;
    }
    let idx = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

/// One path's golden gate verdict.
///
/// A capture's `golden` is the two-sided assertion the replay exists to check.
/// An ABSENT golden (`null`) leaves the run reporting timing only. A PRESENT
/// golden must carry a readable profit: `u256` refuses the empty body ruint
/// reads as zero, and a malformed golden folded into that zero becomes a
/// zero-profit assertion every live solve passes — a green gate over a broken
/// fixture.
#[derive(Debug, Clone, PartialEq, Eq)]
enum GoldenVerdict {
    /// The capture carries no golden; `solved` is whether the live solve found
    /// a solution at all.
    NoGolden { solved: bool },
    /// The golden matched the live profit inside the two-sided tolerance.
    Matched,
    /// The golden blocks the run, carrying the reason the row prints.
    Failed(String),
}

impl GoldenVerdict {
    /// The status column this row prints.
    fn status(&self) -> String {
        match self {
            Self::NoGolden { solved: false } => "ok(no-profit)".to_string(),
            Self::NoGolden { solved: true } => "ok(no-golden)".to_string(),
            Self::Matched => "ok".to_string(),
            Self::Failed(reason) => reason.clone(),
        }
    }
}

/// A present golden's profit assertion.
///
/// # Errors
///
/// Returns the reason when the golden carries no `profit` string, or when the
/// string does not read in `capture_rows::u256`'s domain — ruint's `FromStr`
/// (`0x`/`0X` hex, `0o`/`0O` octal, `0b`/`0B` binary, else decimal), around that
/// door's historical outer trim. An empty body is included: ruint would read it
/// as zero.
fn golden_profit(golden: &Value) -> Result<U256, String> {
    let text = golden
        .get("profit")
        .and_then(Value::as_str)
        .ok_or_else(|| "golden carries no profit string".to_string())?;
    u256(text).map_err(|e| format!("golden profit {text:?}: {e}"))
}

/// Score one path's live profit against its capture's golden.
fn golden_verdict(golden: &Value, r_profit: Option<U256>, divergent_reps: bool) -> GoldenVerdict {
    if golden.is_null() {
        return GoldenVerdict::NoGolden {
            solved: r_profit.is_some(),
        };
    }
    let g_profit = match golden_profit(golden) {
        Ok(profit) => profit,
        Err(problem) => return GoldenVerdict::Failed(format!("FAIL {problem}")),
    };
    let r_profit = r_profit.unwrap_or(U256::ZERO);
    let delta_wei: i128 = if r_profit >= g_profit {
        (r_profit - g_profit).try_into().unwrap_or(i128::MAX)
    } else {
        -((g_profit - r_profit).try_into().unwrap_or(i128::MAX))
    };
    if delta_wei < -(PROFIT_EPS as i128) {
        let neg = -delta_wei;
        GoldenVerdict::Failed(format!("FAIL under {neg}"))
    } else if delta_wei > OVER_SHOOT_TOLERANCE_WEI as i128 {
        GoldenVerdict::Failed(format!("FAIL over +{delta_wei}"))
    } else if divergent_reps {
        GoldenVerdict::Failed("FAIL nondeterministic".to_string())
    } else {
        GoldenVerdict::Matched
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let path = capture_arg(&args, "heavy_mixed_solve_captures.jsonl");
    let iters: usize = std::env::var("DR_REPLAY_ITERS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(9)
        .max(1);
    let content = degenbot_pools::solve::fixtures::read_fixture(&path);

    let mut n_paths = 0u64;
    let mut n_golden_ok = 0u64;
    let mut n_golden_null = 0u64;
    let mut n_divergent = 0u64;
    let mut heaviest: (u128, u64) = (0, 0); // (median_us, path_id)
    let mut fail = false;

    println!("mixed_solve_replay: {iters} reps/path, fixture={path}");
    println!(
        "{:>10} {:>6} {:>4} {:>10} {:>10} {:>10} {:>10} {:>14} {:>24}",
        "path_id",
        "n_hops",
        "ord",
        "min_us",
        "med_us",
        "p95_us",
        "live_us",
        "walk(p/s/st/r)",
        "status"
    );

    for doc in degenbot_pools::solve::fixtures::rows(&content) {
        let pid: u64 = doc.get("path_id").and_then(Value::as_u64).unwrap_or(0);
        let n_hops = doc.get("n_hops").and_then(Value::as_u64).unwrap_or(0);
        let live_us: u128 = doc
            .get("measured")
            .and_then(|m| m.get("time_us"))
            .and_then(Value::as_u64)
            .unwrap_or(0) as u128;
        let order_str: String = doc
            .get("hop_order")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .map(|b| {
                        if b.as_bool().unwrap_or(false) {
                            'V'
                        } else {
                            'C'
                        }
                    })
                    .collect::<String>()
            })
            .unwrap_or_else(|| "?".into());

        let (v2_hops, concentrated_liquidity_seqs, hop_order) = match parse_path(&doc) {
            Ok(x) => x,
            Err(e) => {
                eprintln!("path {pid}: skip ({e})");
                continue;
            }
        };

        // One borrowed hop view per position (the projection's shape), built
        // once per path so the rep loop measures the solve, not derivation.
        let concentrated_liquidity_prepared: Vec<Option<PreparedConcentratedLiquidityHop>> =
            concentrated_liquidity_seqs
                .iter()
                .map(|o| {
                    o.as_ref()
                        .map(|s| PreparedConcentratedLiquidityHop::derive(Arc::new(s.clone())))
                })
                .collect();
        let views: Option<Vec<MixedHopView<'_>>> = hop_order
            .iter()
            .enumerate()
            .map(|(i, &is_v2)| {
                if is_v2 {
                    v2_hops[i].as_ref().map(MixedHopView::V2)
                } else {
                    concentrated_liquidity_prepared[i]
                        .as_ref()
                        .map(MixedHopView::ConcentratedLiquidity)
                }
            })
            .collect();
        let Some(views) = views else {
            eprintln!("path {pid}: skip (empty hop slot)");
            continue;
        };

        // Warm + time N reps. Each rep's WalkOutcome carries its own
        // attributable stats (we report the final rep's walk breakdown).
        let mut times_us: Vec<u128> = Vec::with_capacity(iters);
        let mut last_ws: WalkStats = WalkStats::default();
        let mut last_result: Option<degenbot_pools::solve::concentrated_liquidity::WalkSolution> =
            None;
        let mut divergent_reps = false;
        for _ in 0..iters {
            let t0 = std::time::Instant::now();
            let out = solve_piecewise(
                &views,
                None,
                None,
                &degenbot_pools::solve::runtime::SolveRuntimeConfig::default(),
                None,
            );
            let us = t0.elapsed().as_micros() as u128;
            times_us.push(us);
            last_ws = out.stats;
            let r = out.result;
            if let Some(prev) = last_result.as_ref() {
                if prev.profit != r.as_ref().map_or(U256::ZERO, |solution| solution.profit) {
                    divergent_reps = true;
                }
            }
            last_result = r;
        }
        times_us.sort_unstable();
        let min_us = *times_us.first().unwrap_or(&0);
        let med_us = pct(&times_us, 0.5);
        let p95_us = pct(&times_us, 0.95);
        if med_us > heaviest.0 {
            heaviest = (med_us, pid);
        }
        if divergent_reps {
            n_divergent += 1;
        }

        // Two-sided golden gate (only when the live solve found profit).
        let golden = doc.get("golden").cloned().unwrap_or(Value::Null);
        let verdict = golden_verdict(
            &golden,
            last_result.as_ref().map(|solution| solution.profit),
            divergent_reps,
        );
        match &verdict {
            // No golden to assert — but still report timing + walk stats, the
            // primary goal for non-profitable heavy paths like path 7042.
            GoldenVerdict::NoGolden { .. } => n_golden_null += 1,
            GoldenVerdict::Matched => n_golden_ok += 1,
            GoldenVerdict::Failed(_) => {
                n_divergent += 1;
                fail = true;
            }
        }
        let status = verdict.status();

        n_paths += 1;
        println!(
            "{pid:>10} {n_hops:>6} {order_str:>4} {min_us:>10} {med_us:>10} {p95_us:>10} {live_us:>10} ({}/{}/{}/{}) {status:>24}",
            last_ws.pieces, last_ws.sims, last_ws.word_steps, last_ws.refine_sims,
        );
    }

    println!(
        "\npaths={n_paths} golden_ok={n_golden_ok} golden_null={n_golden_null} divergent={n_divergent} heaviest=path {hid} @ {us}us med",
        hid = heaviest.1,
        us = heaviest.0,
    );
    if fail {
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::{golden_verdict, GoldenVerdict};
    use alloy::primitives::U256;
    use serde_json::Value;

    /// A golden that IS present must carry a readable profit. `""`, `"  "`,
    /// `"0x"`, a non-digit body, a null and a missing field are each reported
    /// as a failure: ruint reads the empty body as zero, and a silent
    /// zero-profit assertion is one every live solve passes.
    #[test]
    fn a_present_golden_with_an_unreadable_profit_fails_the_run() {
        for doc in [
            serde_json::json!({ "profit": "" }),
            serde_json::json!({ "profit": "  " }),
            serde_json::json!({ "profit": "0x" }),
            serde_json::json!({ "profit": "12 34" }),
            serde_json::json!({ "profit": null }),
            serde_json::json!({}),
        ] {
            let verdict = golden_verdict(&doc, Some(U256::from(1u8)), false);
            assert!(
                matches!(verdict, GoldenVerdict::Failed(_)),
                "a present golden {doc} must fail the run, got {verdict:?}"
            );
            assert!(
                verdict.status().starts_with("FAIL"),
                "the row must print a failure, got {}",
                verdict.status()
            );
        }

        // The pinned readable case still scores both ways: an exact match
        // passes, an under-shoot past the epsilon fails.
        let doc = serde_json::json!({ "profit": "1000" });
        assert_eq!(
            golden_verdict(&doc, Some(U256::from(1000u64)), false),
            GoldenVerdict::Matched
        );
        assert_eq!(GoldenVerdict::Matched.status(), "ok");

        let golden = serde_json::json!({ "profit": "1000000" });
        assert!(
            matches!(
                golden_verdict(&golden, Some(U256::from(1u8)), false),
                GoldenVerdict::Failed(_)
            ),
            "a live profit under the golden past the epsilon fails"
        );
    }

    /// An absent golden keeps the two timing-only arms.
    #[test]
    fn an_absent_golden_reports_timing_only() {
        let null = Value::Null;
        assert_eq!(golden_verdict(&null, None, false).status(), "ok(no-profit)");
        assert_eq!(
            golden_verdict(&null, Some(U256::from(5u8)), false).status(),
            "ok(no-golden)"
        );
    }
}
