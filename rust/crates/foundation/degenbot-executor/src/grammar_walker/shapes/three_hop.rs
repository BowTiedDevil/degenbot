//! 3-hop mega-block (block 4: no Offstream).

use super::super::{fits_i128, mechanics, HopFacts, RepayMechanism, SeedDelivery, TerminalForm};
use crate::composers::{resolve_axes, ComposerInputs, CurrencyBridge, NATIVE_CURRENCY_ADDRESS};
use crate::encoders::{AddressTable, SENTINEL_NATIVE, SENTINEL_SELF, SENTINEL_WETH};
use crate::grammar_ledger::{FundingSource, Prot};
use crate::grammar_plan::{Plan, PlanStep};
use crate::grammar_shape::{
    native_capture_declines, v4_bridge_steps, v4_scaffold_table, v4_terminal_capture_steps,
    ProfitCapture, TerminalTakeRule,
};

#[expect(clippy::too_many_lines, clippy::needless_return)]
pub(crate) fn derive(
    facts: &[HopFacts],
    inputs: &ComposerInputs<'_>,
) -> Option<(Plan, AddressTable)> {
    return if facts.len() == 3 && facts.iter().all(|f| matches!(f.prot, Prot::V2 | Prot::V3)) {
        // ── The 7 V2/V3-only 3-hop families (v3v3v3, v3v3v2, v3v2v3,
        // v3v2v2, v2v2v3, v2v3v3, v2v3v2) are derived by the rule-driven
        // walker (`rule_walk_v2v3`) — R1 (enclosure root) + R2
        // (repay-graph nest) + R3 (leaf + WETH-seed placement) + the
        // V2-flash upgrade — instead of 7 hand-written arms. Byte-identity
        // is pinned by `command_stream_bytepin` + the `degenbot-simulation` evm2
        // matrix; the per-family golden-ordered AddressTable staging lives
        // in `stage_pools`.
        return rule_walk_v2v3(facts, inputs);
    } else {
        if facts.len() != 3 {
            return None;
        }
        if facts[0].prot == Prot::V4
            && facts
                .iter()
                .all(|f| matches!(f.prot, Prot::V2 | Prot::V3 | Prot::V4))
        {
            return rule_walk_v4_led(facts, inputs);
        } else if facts[0].prot != Prot::V4
            && (facts[1].prot == Prot::V4 || facts[2].prot == Prot::V4)
            && !(facts[0].prot == Prot::V3 && facts[1].prot == Prot::V4)
        {
            return rule_walk_v2v3_v4_mixed(facts, inputs);
        } else if facts[0].prot == Prot::V3
            && facts[1].prot == Prot::V4
            && matches!(facts[2].prot, Prot::V2 | Prot::V4)
        {
            // ── v3v4{v2,v4} — one arm on the terminal-form axis.
            // Same leading V3 flash + V4 mid unlock; the trailing hop reads
            // `facts[2].terminal_form`.
            let (fa, fb, fc) = (&facts[0], &facts[1], &facts[2]);
            let terminal_form = fc.terminal_form?;
            let optimal_input = inputs.optimal_input;
            let out_a = inputs.hop_outputs[0];
            let out_b = inputs.hop_outputs[1];
            let out_c = inputs.hop_outputs[2];
            if inputs.hop_outputs.contains(&0) {
                return None;
            }
            if !fits_i128(optimal_input) {
                return None;
            }
            let b_swap_in = *inputs.consumed_inputs.get(1)?;
            if !fits_i128(b_swap_in) {
                return None;
            }
            let c_swap_in = match terminal_form {
                TerminalForm::UnlockInternal => {
                    let c = *inputs.consumed_inputs.get(2)?;
                    if !fits_i128(c) {
                        return None;
                    }
                    Some(c)
                }
                TerminalForm::DirectHandoff => None,
            };
            let fwd_a = fa.out_currency;
            let forward_b_cur = fb.out_currency;
            let in_currency_b = fb.in_currency;
            let weth = inputs.weth_address;
            let mut at = v4_scaffold_table(inputs);
            let pm_idx = at.add(inputs.pool_manager_address).ok()?;
            let v3a = at.add(fa.pool_address).ok()?;
            // AddressTable staging differs per terminal form (golden-ordered):
            // v3v4v2 stages v2c + forward_b pre-forward_a; v3v4v4 stages c0_c/c1_c post-c1_b.
            let v2c = match terminal_form {
                TerminalForm::DirectHandoff => Some(at.add(fc.pool_address).ok()?),
                TerminalForm::UnlockInternal => None,
            };
            let forward_a = at.add(fwd_a).ok()?;
            let forward_b = match terminal_form {
                TerminalForm::DirectHandoff => Some(at.add(forward_b_cur).ok()?),
                TerminalForm::UnlockInternal => None,
            };
            let fee_b = fb.swap_fee;
            let ts_b = fb.tick_spacing;
            let c0_b = at.add(fb.currency0_address).ok()?;
            let c1_b = at.add(fb.currency1_address).ok()?;
            let (c0_c, c1_c) = match terminal_form {
                TerminalForm::UnlockInternal => (
                    Some(at.add(fc.currency0_address).ok()?),
                    Some(at.add(fc.currency1_address).ok()?),
                ),
                TerminalForm::DirectHandoff => (None, None),
            };

            let v4_unlock_inner_start: Vec<PlanStep> = vec![
                PlanStep::V4Settle {
                    currency_addr: fwd_a,
                    amount: b_swap_in,
                },
                PlanStep::V4Swap {
                    c0_idx: c0_b,
                    c1_idx: c1_b,
                    fee: fee_b,
                    tick_spacing: ts_b,
                    hooks_idx: at.add(fb.hook_address).ok()?,
                    zfo: fb.zfo,
                    amount: b_swap_in,
                    in_currency: in_currency_b,
                    in_amount: b_swap_in,
                    out_currency: forward_b_cur,
                    out_amount: out_b,
                },
            ];
            // Set when the terminal capture is NEGATIVE: the stream needs that
            // much entry capital it never earned. Declared at the head of the
            // Plan below (see `PlanStep::CaptureShortfall`) instead of the whole
            // family declining on the take's `checked_sub`.
            let mut capture_shortfall: Option<u128> = None;
            let v4_inner: Plan = match terminal_form {
                TerminalForm::DirectHandoff => {
                    let forward_b_idx = forward_b?;
                    let v2c_idx = v2c?;
                    let mut inner = v4_unlock_inner_start;
                    inner.push(PlanStep::V4TakeDelta {
                        currency_idx: forward_b_idx,
                        currency_addr: forward_b_cur,
                        recipient_idx: v2c_idx,
                        seeds_pool: Some(fc.pool_address),
                    });
                    inner.push(PlanStep::V4SettleAll);
                    inner
                }
                TerminalForm::UnlockInternal => {
                    let c_in = c_swap_in?;
                    let c0_idx = c0_c?;
                    let c1_idx = c1_c?;
                    let self_funded = inputs.opts.funding == FundingSource::SelfFund;
                    let mut inner = v4_unlock_inner_start;
                    inner.push(PlanStep::V4Swap {
                        c0_idx,
                        c1_idx,
                        fee: fc.swap_fee,
                        tick_spacing: fc.tick_spacing,
                        hooks_idx: at.add(fc.hook_address).ok()?,
                        zfo: fc.zfo,
                        amount: c_in,
                        in_currency: fc.in_currency,
                        in_amount: c_in,
                        out_currency: fc.out_currency,
                        out_amount: out_c,
                    });
                    if self_funded {
                        // mechanics-honesty:begin self-funded-unlock-internal
                        // The entry seed is the executor's own token balance, so
                        // it pays the leading V3 flash debt by transfer; the
                        // capture is the WHOLE terminal output (no profit
                        // subtraction: the entry was never borrowed).
                        inner.push(mechanics::erc20_transfer(
                            at.add(fa.in_currency).ok()?,
                            fa.in_currency,
                            v3a,
                            optimal_input,
                            None,
                            Some(fa.pool_address),
                        ));
                        inner.push(mechanics::v4_take_compact(
                            &mut at,
                            fc,
                            SENTINEL_SELF,
                            out_c,
                            None,
                        )?);
                        // mechanics-honesty:end self-funded-unlock-internal
                    } else {
                        inner.push(PlanStep::V4TakeCompact {
                            currency_idx: SENTINEL_WETH,
                            currency_addr: weth,
                            recipient_idx: v3a,
                            amount: optimal_input,
                            seeds_pool: None,
                            repays_flash: Some(fa.pool_address),
                        });
                        // The capture is the profit ABOVE the entry. A losing
                        // in-path-flash capture has no positive take: it is
                        // recorded as the stream's declared shortfall instead.
                        match mechanics::terminal_capture(optimal_input, out_c) {
                            mechanics::TerminalCapture::Profit(amount) => {
                                inner.push(PlanStep::V4TakeCompact {
                                    currency_idx: SENTINEL_WETH,
                                    currency_addr: weth,
                                    recipient_idx: SENTINEL_SELF,
                                    amount,
                                    seeds_pool: None,
                                    repays_flash: None,
                                });
                            }
                            mechanics::TerminalCapture::Shortfall(shortfall) => {
                                capture_shortfall = Some(shortfall);
                            }
                        }
                    }
                    inner.push(mechanics::v4_settle_all());
                    inner
                }
            };
            let unlock_step = PlanStep::V4Unlock {
                inner: v4_inner,
                pool_manager_idx: pm_idx,
            };
            let repay_step = PlanStep::Erc20Transfer {
                token_idx: SENTINEL_WETH,
                token_addr: weth,
                recipient_idx: v3a,
                amount: optimal_input,
                seeds_pool: None,
                repays_flash: Some(fa.pool_address),
            };
            let cb: Plan = match terminal_form {
                TerminalForm::DirectHandoff => {
                    let c_step =
                        mechanics::v2_swap(&mut at, fc, out_c, SENTINEL_SELF, None, false)?;
                    vec![unlock_step, c_step, repay_step]
                }
                TerminalForm::UnlockInternal => vec![unlock_step],
            };
            let mut plan: Plan = vec![
                PlanStep::V4Sync {
                    currency_idx: forward_a,
                    currency_addr: fwd_a,
                },
                mechanics::v3_flash(
                    &mut at,
                    fa,
                    out_a,
                    optimal_input,
                    false,
                    Some((pm_idx, None, false)),
                    cb,
                )?,
            ];
            if terminal_form == TerminalForm::DirectHandoff {
                plan.insert(
                    0,
                    PlanStep::SelfFund {
                        currency: weth,
                        amount: optimal_input,
                    },
                );
            }
            if terminal_form == TerminalForm::UnlockInternal {
                plan.insert(0, mechanics::self_fund(fa.in_currency, optimal_input));
            }
            mechanics::declare_capture_shortfall(&mut plan, weth, capture_shortfall);
            Some((plan, at))
        } else {
            None
        }
    };
}

// ─────────────────────────────────────────────────────────────────────
// Rule-driven walker for the 7 V2/V3-only 3-hop families.
//
// The 7 hand-written arms (`v3v3v3` … `v2v3v2`) reduce to a single
// rule-driven derivation. The rules:
//
// **R1 (enclosure root).** Every family is SelfFund-led: a `SelfFund{WETH,
// optimal}` prepends the plan. The outermost frame is the **last
// flash-capable hop in the repay chain**. A V3 hop is always flash-capable;
// a V2 hop is flash-capable iff it is the terminal hop (`i=2`) whose
// preceding hop is a V3 flash — the **V2-flash upgrade** that keeps the
// debt chain a pure flash nest (the `v2v3v2` case, where `fc` flashes to
// wrap `fb`'s V3 flash).
//
// **R2 (repay-graph nest).** Flashes nest with the **first flash in swap
// order innermost**; each outer flash's callback wraps the inner flash step
// as its sole element (reverse-swap nesting for the V3↔V3 chains). The
// folded calc chain — the non-flash V2 hops — attaches to the innermost
// flash's callback, in swap order. A calc whose output lands in the next
// hop's FLASH repays it (`recipient_repays=true`); a calc feeding a
// downstream calc seeds it. A V2 calc at hop0 whose forward repays hop1's
// flash uses the **direct handoff** (`V2SwapDirect`); every other calc uses
// `V2SwapCalc`.
//
// **R3 (leaf + WETH-seed placement).** V3-led (hop0 flashes the optimal
// WETH) repays the seed flash inside its own callback via an explicit
// `Erc20Transfer{repays_flash=fa}` at the END of the innermost callback —
// unless the nest is the pure all-flash `v3v3v3`, where `auto_repay`
// handles the WETH and no transfer is emitted. V2-led prefunds the leading
// V2 pool with `Erc20Transfer{seeds_pool=fa, repays_flash=None}` at the
// START of the innermost callback (before the calc chain).
//
// The one irreducible per-family residue is the **AddressTable staging
// order** (the preamble dumps addresses in insertion order and every
// `pool_idx` reference rides on it) — that is byte-pinned by the golden +
// evm2 suites and lives in [`stage_pools`].
/// `rule_walk_v2v3` — the rule-driven walker over the 7 families.
#[expect(clippy::too_many_lines)]
fn rule_walk_v2v3(facts: &[HopFacts], inputs: &ComposerInputs<'_>) -> Option<(Plan, AddressTable)> {
    if facts.len() != 3 {
        return None;
    }
    let prots = [facts[0].prot, facts[1].prot, facts[2].prot];
    if !prots.iter().all(|p| matches!(p, Prot::V2 | Prot::V3)) {
        return None;
    }
    let hops: [&HopFacts; 3] = [&facts[0], &facts[1], &facts[2]];
    let optimal = inputs.optimal_input;
    if inputs.hop_outputs.contains(&0) || !fits_i128(optimal) {
        return None;
    }
    let outs = [
        inputs.hop_outputs[0],
        inputs.hop_outputs[1],
        inputs.hop_outputs[2],
    ];
    let weth = inputs.weth_address;

    // ── R1: flash set. V3 always flashes; a V2 hop flashes iff it is the
    // terminal hop (i=2) in a V2-led chain (hop0 is V2) whose mid hop is a V3
    // flash — the V2-flash upgrade (the v2v3v2 case: keeps the debt chain a
    // pure flash nest so the outer V2 flash wraps the mid V3 flash). In a
    // V3-led chain (hop0 V3) the trailing V2 is a plain calc, not a flash.
    let flash = [
        hops[0].prot == Prot::V3,
        hops[1].prot == Prot::V3,
        hops[2].prot == Prot::V3
            || (hops[2].prot == Prot::V2 && hops[0].prot == Prot::V2 && hops[1].prot == Prot::V3),
    ];
    let all_flash = flash[0] && flash[1] && flash[2];

    // Borrow amounts for the flashes that actually flash. hop0 always borrows
    // the optimal WETH seed; hop1 borrows `b_in`, hop2 borrows `c_in`.
    let b_in = if flash[1] {
        let v = *inputs.consumed_inputs.get(1)?;
        if !fits_i128(v) {
            return None;
        }
        v
    } else {
        0
    };
    let c_in = if flash[2] {
        let v = *inputs.consumed_inputs.get(2)?;
        if !fits_i128(v) {
            return None;
        }
        v
    } else {
        0
    };
    let in_amounts = [optimal, b_in, c_in];

    // ── Per-family golden-ordered AddressTable staging. The staging ORDER
    // (not the set) is byte-pinned — the preamble + every pool_idx reference
    // ride on it — so each family reproduces its hand-authored staging exactly.
    let mut at = AddressTable::with_sentinels(Some(weth), Some(inputs.executor_address), None);
    let (a_idx, b_idx, c_idx) = stage_pools(&mut at, &hops)?;
    let pool_idx = [a_idx, b_idx, c_idx];

    // ── Folded calc chain: the non-flash V2 hops, in swap order. A hop0 calc
    // whose forward repays hop1's flash uses the direct handoff; every other
    // calc uses V2SwapCalc. Recipient routing: the next hop's pool (or SELF
    // for a terminal), repays=true iff that next hop is a flash.
    let mut calc_chain: Vec<PlanStep> = Vec::new();
    for i in 0..3 {
        if flash[i] {
            continue;
        }
        let (recipient_idx, recipient_pool_addr, recipient_repays) = if i < 2 {
            (
                pool_idx[i + 1],
                Some(hops[i + 1].pool_address),
                flash[i + 1],
            )
        } else {
            (SENTINEL_SELF, None, false)
        };
        if i == 0 && flash[1] {
            calc_chain.push(mechanics::v2_swap_direct(
                &mut at,
                hops[0],
                outs[0],
                hops[0].out_currency,
                recipient_idx,
                recipient_pool_addr,
                recipient_repays,
            )?);
        } else {
            calc_chain.push(mechanics::v2_swap(
                &mut at,
                hops[i],
                outs[i],
                recipient_idx,
                recipient_pool_addr,
                recipient_repays,
            )?);
        }
    }

    // ── R3: WETH seed/repay placement into the innermost flash's callback.
    let v3_led = flash[0];
    let innermost = (0..3).find(|i| flash[*i])?;
    let mut inner_cb: Vec<PlanStep> = Vec::new();
    if !v3_led {
        // V2-led: prefund the leading V2 pool BEFORE the calc chain.
        inner_cb.push(PlanStep::Erc20Transfer {
            token_idx: SENTINEL_WETH,
            token_addr: weth,
            recipient_idx: a_idx,
            amount: optimal,
            seeds_pool: Some(hops[0].pool_address),
            repays_flash: None,
        });
    }
    inner_cb.extend(calc_chain);
    if v3_led && !all_flash {
        // V3-led, non-pure: repay the seed flash AFTER the calc chain.
        inner_cb.push(PlanStep::Erc20Transfer {
            token_idx: SENTINEL_WETH,
            token_addr: weth,
            recipient_idx: a_idx,
            amount: optimal,
            seeds_pool: None,
            repays_flash: Some(hops[0].pool_address),
        });
    }
    // Pure v3v3v3: no transfer — auto_repay handles the WETH (inner_cb stays []).

    // ── R2: nest flashes in swap order (innermost first). The innermost's
    // callback holds the folded calc chain + seed transfer; each outer flash
    // wraps the prior flash step as its callback's sole element.
    let flash_idx: Vec<usize> = (0..3).filter(|i| flash[*i]).collect();
    let mut inner_step: Option<PlanStep> = None;
    for &i in &flash_idx {
        let cb = if i == innermost {
            inner_cb.clone()
        } else {
            vec![inner_step.clone()?]
        };
        let step = if hops[i].prot == Prot::V3 {
            let (recipient_idx, recipient_pool_addr, recipient_pool_repays) = if i < 2 {
                (
                    pool_idx[i + 1],
                    Some(hops[i + 1].pool_address),
                    flash[i + 1],
                )
            } else {
                (SENTINEL_SELF, None, false)
            };
            mechanics::v3_flash(
                &mut at,
                hops[i],
                outs[i],
                in_amounts[i],
                all_flash && i == 0,
                Some((recipient_idx, recipient_pool_addr, recipient_pool_repays)),
                cb,
            )?
        } else {
            // V2 flash — the only V2 flash is the terminal hop2 in v2v3v2.
            mechanics::v2_flash(
                &mut at,
                hops[i],
                outs[i],
                hops[i].in_currency,
                in_amounts[i],
                cb,
            )?
        };
        inner_step = Some(step);
    }

    let outer = inner_step?;
    Some((
        vec![
            PlanStep::SelfFund {
                currency: weth,
                amount: optimal,
            },
            outer,
        ],
        at,
    ))
}

/// Per-family golden-ordered `AddressTable` pool staging for the 7 V2/V3-only
/// 3-hop families. Returns `(a_idx, b_idx, c_idx)` — the table indices of the
/// three hop pools. The staging ORDER (not the set) is byte-pinned: the
/// preamble dumps addresses in insertion order and every `pool_idx` reference
/// rides on it, so each family reproduces its hand-authored staging exactly.
#[expect(clippy::match_same_arms)]
fn stage_pools(at: &mut AddressTable, hops: &[&HopFacts; 3]) -> Option<(u8, u8, u8)> {
    let (fa, fb, fc) = (hops[0], hops[1], hops[2]);
    match [fa.prot, fb.prot, fc.prot] {
        [Prot::V3, Prot::V3, Prot::V3] => {
            let a = at.add(fa.pool_address).ok()?;
            let b = at.add(fb.pool_address).ok()?;
            let c = at.add(fc.pool_address).ok()?;
            Some((a, b, c))
        }
        // v3v3v2 stages the terminal V2 pool first, then fa, fb.
        [Prot::V3, Prot::V3, Prot::V2] => {
            let c = at.add(fc.pool_address).ok()?;
            let a = at.add(fa.pool_address).ok()?;
            let b = at.add(fb.pool_address).ok()?;
            Some((a, b, c))
        }
        // v3v2v3 stages the mid V2 pool first, then fa, fc.
        [Prot::V3, Prot::V2, Prot::V3] => {
            let b = at.add(fb.pool_address).ok()?;
            let a = at.add(fa.pool_address).ok()?;
            let c = at.add(fc.pool_address).ok()?;
            Some((a, b, c))
        }
        // v3v2v2 stages both V2 pools before the leading V3 flash pool.
        [Prot::V3, Prot::V2, Prot::V2] => {
            let b = at.add(fb.pool_address).ok()?;
            let c = at.add(fc.pool_address).ok()?;
            let a = at.add(fa.pool_address).ok()?;
            Some((a, b, c))
        }
        // v2v2v3 + v2v3v3 stage in swap order (calcs then the flash(es)).
        [Prot::V2, Prot::V2 | Prot::V3, Prot::V3] => {
            let a = at.add(fa.pool_address).ok()?;
            let b = at.add(fb.pool_address).ok()?;
            let c = at.add(fc.pool_address).ok()?;
            Some((a, b, c))
        }
        // v2v3v2 (V2-flash upgrade): fa.out_currency is staged (index unused)
        // — a golden quirk of the hand-authored byte layout — then fa, fc, fb.
        [Prot::V2, Prot::V3, Prot::V2] => {
            let _ = at.add(fa.out_currency).ok()?;
            let a = at.add(fa.pool_address).ok()?;
            let c = at.add(fc.pool_address).ok()?;
            let b = at.add(fb.pool_address).ok()?;
            Some((a, b, c))
        }
        // The all-V2 family is owned by the all-V2 chain walker, and any V4
        // hop is owned by the V4-led / group-C walkers; reaching here is a
        // dispatch-gate defect, never a routine unsupported shape.
        [Prot::V2, Prot::V2, Prot::V2] => unreachable!(
            "stage_pools called for all-V2 three-hop shape (owned by the all-V2 walker)"
        ),
        [Prot::V4, _, _] | [_, Prot::V4, _] | [_, _, Prot::V4] => unreachable!(
            "stage_pools called for a V4-containing three-hop shape: {:?}",
            [fa.prot, fb.prot, fc.prot]
        ),
    }
}

// ─────────────────────────────────────────────────────────────────────
// Rule-driven walker for the 9 V4-led 3-hop families (hop0 == V4).
//
// The legs that DRIVE these shapes are fully derivable from the existing
// `HopFacts` — no new fact is introduced. The rules:
//
// **R1 (enclosure root).** hop0 is a V4 pool ⇒ the enclosure root is a
// `V4Unlock{inner, pm_idx}` wrapping the leg work, with the single exception
// of **v4v2v3** (hop1=V2, hop2=V3): there the terminal V3 hop's borrowed
// currency is produced by the V2 calc that must run *inside* the flash
// callback, so the flash is the **outer** frame wrapping the `V4Unlock`. This
// is the sole V4-led arm whose root is not the `V4Unlock`.
//
// **R2 (leg threading inside the unlock).** The lead `V4Swap(a)` runs first
// (its amount is `optimal` when hop1≠V4 — the self-funded WETH seed — and
// `consumed[0]` when hop1=V4, where hop0 is a plain swap, not the seeder).
// A V2 calc that follows a `V4Swap` is seeded by a `V4TakeCompact` of the
// V4 forward to the V2 pool. A V3 flash whose repay currency is the V4
// forward is delivered by a `V4TakeCompact(repays_flash=…)`. Calcs thread in
// swap order, recipient = the next hop's pool (or SELF for a terminal),
// `repays=true` iff the next hop is a flash. Flashes nest inside the unlock
// by repay-graph (v4v3v3 nests fb inside fc; v4v3v2/v4v3v4/v4v4v3 emit a
// single flash whose callback holds the take + any terminal calc).
//
// **R3 (finish + capture placement).** The unlock's finish is `V4SettleAll`
// when a downstream hop is V4 (a `V4Swap` absorbs the PM delta), else
// `V4SettleDelta(WETH)` (settling the WETH the seeded `V4Swap(a)` debited).
// Terminal profit capture (`v4_terminal_capture_steps`) fires **only** for the
// pure-V4 family (all three hops V4) — every other family delivers its
// terminal output to SELF via a flash or a V2 calc, so no PM-delta capture is
// emitted. The `use_v4_batch` + `any_gap` batch/bridge split is data-driven
// (the pure-V4 `v4v4v4` path); the batch layout is reproduced inline.
//
// The irreducible per-family residue is the `AddressTable` staging ORDER
// (the preamble dumps addresses in insertion order and every `pool_idx` /
// currency reference rides on it) — byte-pinned by `command_stream_bytepin` + the
// `degenbot-simulation` evm2 matrix. Each family reproduces its hand-authored
// staging sequence exactly (the `at.add` calls below mirror the arms 1:1;
// `mechanics::v4_swap` / `v2_swap` / `v3_flash` dedup against the
// pre-staged entries, preserving the preamble order).
/// `rule_walk_v4_led` — the rule-driven walker over the 9 V4-led families.
#[expect(clippy::too_many_lines, clippy::similar_names)]
fn rule_walk_v4_led(
    facts: &[HopFacts],
    inputs: &ComposerInputs<'_>,
) -> Option<(Plan, AddressTable)> {
    if facts.len() != 3 {
        return None;
    }
    if facts[0].prot != Prot::V4
        || !facts
            .iter()
            .all(|f| matches!(f.prot, Prot::V2 | Prot::V3 | Prot::V4))
    {
        return None;
    }
    let (fa, fb, fc) = (&facts[0], &facts[1], &facts[2]);
    let optimal_input = inputs.optimal_input;
    let out_a = inputs.hop_outputs[0];
    let out_b = inputs.hop_outputs[1];
    let out_c = inputs.hop_outputs[2];
    let weth = inputs.weth_address;
    let pm_idx_sentinel = inputs.pool_manager_address;

    match [fb.prot, fc.prot] {
        [Prot::V4, Prot::V4] => {
            if out_a == 0 || out_b == 0 || out_c == 0 {
                return None;
            }
            if !fits_i128(optimal_input) {
                return None;
            }
            let a_swap_in = *inputs.consumed_inputs.first()?;
            let b_swap_in = *inputs.consumed_inputs.get(1)?;
            let c_swap_in = *inputs.consumed_inputs.get(2)?;
            if !fits_i128(a_swap_in) || !fits_i128(b_swap_in) || !fits_i128(c_swap_in) {
                return None;
            }
            let mid_a_out = fa.out_currency;
            let in_currency_a = fa.in_currency;
            let mid_b_out = fb.out_currency;
            let mid_b_in = fb.in_currency;
            let output_c = fc.out_currency;
            let mid_c_in = fc.in_currency;
            let capture = resolve_axes(inputs.opts).1;
            if native_capture_declines(capture, output_c, weth) {
                return None;
            }
            let bridge_ab = CurrencyBridge::at_boundary(mid_a_out, mid_b_in);
            let bridge_bc = CurrencyBridge::at_boundary(mid_b_out, mid_c_in);
            let any_gap = bridge_ab.needs_bridge() || bridge_bc.needs_bridge();

            let mut at = v4_scaffold_table(inputs);
            let c0_a = at.add(fa.currency0_address).ok()?;
            let c1_a = at.add(fa.currency1_address).ok()?;
            let c0_b = at.add(fb.currency0_address).ok()?;
            let c1_b = at.add(fb.currency1_address).ok()?;
            let c0_c = at.add(fc.currency0_address).ok()?;
            let c1_c = at.add(fc.currency1_address).ok()?;
            let pm_idx = at.add(pm_idx_sentinel).ok()?;

            let fee_a = fa.swap_fee;
            let ts_a = fa.tick_spacing;
            let fee_b = fb.swap_fee;
            let ts_b = fb.tick_spacing;
            let fee_c = fc.swap_fee;
            let ts_c = fc.tick_spacing;

            let profit = out_c.saturating_sub(optimal_input);
            let terminal_idx = if output_c == weth {
                SENTINEL_WETH
            } else if output_c == NATIVE_CURRENCY_ADDRESS {
                SENTINEL_NATIVE
            } else {
                at.add(output_c).ok()?
            };

            let v4swap_a = PlanStep::V4Swap {
                c0_idx: c0_a,
                c1_idx: c1_a,
                fee: fee_a,
                tick_spacing: ts_a,
                hooks_idx: at.add(fa.hook_address).ok()?,
                zfo: fa.zfo,
                amount: a_swap_in,
                in_currency: in_currency_a,
                in_amount: a_swap_in,
                out_currency: mid_a_out,
                out_amount: out_a,
            };
            let v4swap_b = PlanStep::V4Swap {
                c0_idx: c0_b,
                c1_idx: c1_b,
                fee: fee_b,
                tick_spacing: ts_b,
                hooks_idx: at.add(fb.hook_address).ok()?,
                zfo: fb.zfo,
                amount: b_swap_in,
                in_currency: mid_b_in,
                in_amount: b_swap_in,
                out_currency: mid_b_out,
                out_amount: out_b,
            };
            let v4swap_c = PlanStep::V4Swap {
                c0_idx: c0_c,
                c1_idx: c1_c,
                fee: fee_c,
                tick_spacing: ts_c,
                hooks_idx: at.add(fc.hook_address).ok()?,
                zfo: fc.zfo,
                amount: c_swap_in,
                in_currency: mid_c_in,
                in_amount: c_swap_in,
                out_currency: output_c,
                out_amount: out_c,
            };

            let mut inner: Plan = if inputs.opts.use_v4_batch && !any_gap {
                // On a WETH terminal with erc6909 capture, open
                // the WETH tail-settle (0x43, not 0x42) so the trailing mint
                // finds the live delta.
                let open_weth = capture == ProfitCapture::Erc6909 && output_c == weth;
                let entries = vec![
                    mechanics::v4_batch_entry(
                        &mut at,
                        fa,
                        c0_a,
                        c1_a,
                        a_swap_in,
                        out_a,
                        in_currency_a,
                    )?,
                    mechanics::v4_batch_entry(&mut at, fb, c0_b, c1_b, b_swap_in, out_b, mid_b_in)?,
                    mechanics::v4_batch_entry(&mut at, fc, c0_c, c1_c, c_swap_in, out_c, mid_c_in)?,
                ];
                let mut steps = vec![mechanics::v4_batch(&mut at, fa, entries, open_weth)];
                if output_c != NATIVE_CURRENCY_ADDRESS && output_c != weth {
                    steps.push(PlanStep::V4TakeDelta {
                        currency_idx: terminal_idx,
                        currency_addr: output_c,
                        recipient_idx: SENTINEL_SELF,
                        seeds_pool: None,
                    });
                }
                steps
            } else {
                let mut steps = vec![v4swap_a];
                if bridge_ab.needs_bridge() {
                    let (bridge_steps, settle_idx, settle_currency) =
                        v4_bridge_steps(bridge_ab, weth, out_a);
                    steps.extend(bridge_steps);
                    steps.push(v4swap_b);
                    steps.push(PlanStep::V4SettleDelta {
                        currency_idx: settle_idx,
                        currency_addr: settle_currency,
                    });
                } else {
                    steps.push(v4swap_b);
                }
                if bridge_bc.needs_bridge() {
                    let (bridge_steps, settle_idx, settle_currency) =
                        v4_bridge_steps(bridge_bc, weth, out_b);
                    steps.extend(bridge_steps);
                    steps.push(v4swap_c);
                    steps.push(PlanStep::V4SettleDelta {
                        currency_idx: settle_idx,
                        currency_addr: settle_currency,
                    });
                } else {
                    steps.push(v4swap_c);
                }
                steps
            };
            inner.append(&mut v4_terminal_capture_steps(
                output_c,
                terminal_idx,
                capture,
                inputs.opts.use_v4_batch,
                TerminalTakeRule::BatchOrGap { any_gap },
                profit,
                weth,
            ));
            inner.push(PlanStep::V4SettleAll);
            let plan: Plan = vec![PlanStep::V4Unlock {
                inner,
                pool_manager_idx: pm_idx,
            }];
            Some((plan, at))
        }
        [Prot::V2, Prot::V2] => {
            if out_a == 0 || inputs.hop_outputs.contains(&0) {
                return None;
            }
            if !fits_i128(optimal_input) {
                return None;
            }
            let forward_a_cur = fa.out_currency;
            let in_currency_a = fa.in_currency;
            if in_currency_a != weth {
                return None;
            }
            let mut at = v4_scaffold_table(inputs);
            let forward_a = at.add(forward_a_cur).ok()?;
            let v4swap_a = mechanics::v4_swap(&mut at, fa, optimal_input, out_a)?;
            let v2b = at.add(fb.pool_address).ok()?;
            let v2c = at.add(fc.pool_address).ok()?;
            let pm_idx = at.add(pm_idx_sentinel).ok()?;
            let b_step = mechanics::v2_swap(&mut at, fb, out_b, v2c, Some(fc.pool_address), false)?;
            let c_step = mechanics::v2_swap(&mut at, fc, out_c, SENTINEL_SELF, None, false)?;
            let inner: Plan = vec![
                v4swap_a,
                PlanStep::V4TakeCompact {
                    currency_idx: forward_a,
                    currency_addr: forward_a_cur,
                    recipient_idx: v2b,
                    amount: out_a,
                    seeds_pool: Some(fb.pool_address),
                    repays_flash: None,
                },
                b_step,
                c_step,
                PlanStep::V4SettleDelta {
                    currency_idx: SENTINEL_WETH,
                    currency_addr: weth,
                },
            ];
            let plan: Plan = vec![PlanStep::V4Unlock {
                inner,
                pool_manager_idx: pm_idx,
            }];
            Some((plan, at))
        }
        [Prot::V2, Prot::V4] => {
            if out_a == 0 || inputs.hop_outputs.contains(&0) {
                return None;
            }
            if !fits_i128(optimal_input) {
                return None;
            }
            let c_swap_in = *inputs.consumed_inputs.get(2)?;
            if !fits_i128(c_swap_in) {
                return None;
            }
            let forward_a_cur = fa.out_currency;
            let b_forward_cur = fb.out_currency;
            let mut at = v4_scaffold_table(inputs);
            let forward_a = at.add(forward_a_cur).ok()?;
            let _ = at.add(b_forward_cur).ok()?;
            let v4swap_a = mechanics::v4_swap(&mut at, fa, optimal_input, out_a)?;
            let v4swap_c = mechanics::v4_swap(&mut at, fc, c_swap_in, out_c)?;
            let v2b = at.add(fb.pool_address).ok()?;
            let pm_idx = at.add(pm_idx_sentinel).ok()?;
            let b_step = mechanics::v2_swap(&mut at, fb, out_b, SENTINEL_SELF, None, false)?;
            let inner: Plan = vec![
                v4swap_a,
                PlanStep::V4TakeCompact {
                    currency_idx: forward_a,
                    currency_addr: forward_a_cur,
                    recipient_idx: v2b,
                    amount: out_a,
                    seeds_pool: Some(fb.pool_address),
                    repays_flash: None,
                },
                b_step,
                v4swap_c,
                PlanStep::V4SettleAll,
            ];
            let plan: Plan = vec![PlanStep::V4Unlock {
                inner,
                pool_manager_idx: pm_idx,
            }];
            Some((plan, at))
        }
        [Prot::V3, Prot::V3] => {
            if inputs.hop_outputs.contains(&0) {
                return None;
            }
            if !fits_i128(optimal_input) {
                return None;
            }
            let b_swap_in = *inputs.consumed_inputs.get(1)?;
            let c_swap_in = *inputs.consumed_inputs.get(2)?;
            if !fits_i128(b_swap_in) || !fits_i128(c_swap_in) {
                return None;
            }
            let forward_a_cur = fa.out_currency;
            let mut at = v4_scaffold_table(inputs);
            let pm_idx = at.add(pm_idx_sentinel).ok()?;
            let v3b = at.add(fb.pool_address).ok()?;
            let v3c = at.add(fc.pool_address).ok()?;
            let _ = at.add(forward_a_cur).ok()?;
            let v4swap_a = mechanics::v4_swap(&mut at, fa, optimal_input, out_a)?;
            let inner_take =
                mechanics::v4_take_compact(&mut at, fa, v3b, out_a, Some(fb.pool_address))?;
            let inner_b = mechanics::v3_flash(
                &mut at,
                fb,
                out_b,
                b_swap_in,
                false,
                Some((v3c, Some(fc.pool_address), true)),
                vec![inner_take],
            )?;
            let outer_c = mechanics::v3_flash(
                &mut at,
                fc,
                out_c,
                c_swap_in,
                false,
                Some((SENTINEL_SELF, None, false)),
                vec![inner_b],
            )?;
            let inner: Plan = vec![
                v4swap_a,
                outer_c,
                PlanStep::V4SettleDelta {
                    currency_idx: SENTINEL_WETH,
                    currency_addr: weth,
                },
            ];
            let plan: Plan = vec![PlanStep::V4Unlock {
                inner,
                pool_manager_idx: pm_idx,
            }];
            Some((plan, at))
        }
        [Prot::V3, Prot::V4] => {
            if inputs.hop_outputs.contains(&0) {
                return None;
            }
            if !fits_i128(optimal_input) {
                return None;
            }
            let b_swap_in = *inputs.consumed_inputs.get(1)?;
            let c_swap_in = *inputs.consumed_inputs.get(2)?;
            if !fits_i128(b_swap_in) || !fits_i128(c_swap_in) {
                return None;
            }
            let forward_a_cur = fa.out_currency;
            let fwd_b = fb.out_currency;
            let mut at = v4_scaffold_table(inputs);
            let pm_idx = at.add(pm_idx_sentinel).ok()?;
            let v3b = at.add(fb.pool_address).ok()?;
            let _ = at.add(forward_a_cur).ok()?;
            let forward_b = at.add(fwd_b).ok()?;
            let v4swap_a = mechanics::v4_swap(&mut at, fa, optimal_input, out_a)?;
            let v4swap_c = mechanics::v4_swap(&mut at, fc, c_swap_in, out_c)?;
            let take = mechanics::v4_take_compact(&mut at, fa, v3b, out_a, Some(fb.pool_address))?;
            let flash_b = mechanics::v3_flash(
                &mut at,
                fb,
                out_b,
                b_swap_in,
                false,
                Some((pm_idx, None, false)),
                vec![take],
            )?;
            let inner: Plan = vec![
                v4swap_a,
                PlanStep::V4Sync {
                    currency_idx: forward_b,
                    currency_addr: fwd_b,
                },
                flash_b,
                PlanStep::V4Settle {
                    currency_addr: fwd_b,
                    amount: out_b,
                },
                v4swap_c,
                PlanStep::V4SettleAll,
            ];
            let plan: Plan = vec![PlanStep::V4Unlock {
                inner,
                pool_manager_idx: pm_idx,
            }];
            Some((plan, at))
        }
        [Prot::V4, Prot::V2] => {
            if inputs.hop_outputs.contains(&0) {
                return None;
            }
            if !fits_i128(optimal_input) {
                return None;
            }
            let a_swap_in = *inputs.consumed_inputs.first()?;
            let b_swap_in = *inputs.consumed_inputs.get(1)?;
            if !fits_i128(a_swap_in) || !fits_i128(b_swap_in) {
                return None;
            }
            let forward_b_cur = fb.out_currency;
            let mut at = v4_scaffold_table(inputs);
            let forward_b = at.add(forward_b_cur).ok()?;
            let v2c = at.add(fc.pool_address).ok()?;
            let v4swap_a = mechanics::v4_swap(&mut at, fa, a_swap_in, out_a)?;
            let v4swap_b = mechanics::v4_swap(&mut at, fb, b_swap_in, out_b)?;
            let pm_idx = at.add(pm_idx_sentinel).ok()?;
            let v2step = mechanics::v2_swap(&mut at, fc, out_c, SENTINEL_SELF, None, false)?;
            let inner: Plan = vec![
                v4swap_a,
                v4swap_b,
                PlanStep::V4TakeCompact {
                    currency_idx: forward_b,
                    currency_addr: forward_b_cur,
                    recipient_idx: v2c,
                    amount: out_b,
                    seeds_pool: Some(fc.pool_address),
                    repays_flash: None,
                },
                v2step,
                PlanStep::V4SettleAll,
            ];
            let plan: Plan = vec![PlanStep::V4Unlock {
                inner,
                pool_manager_idx: pm_idx,
            }];
            Some((plan, at))
        }
        [Prot::V4, Prot::V3] => {
            // The trailing V3 flash can require an intermediate-currency
            // repayment, which a WETH-only self-fund cannot guarantee.
            if inputs.opts.funding == FundingSource::SelfFund {
                return rule_walk_v4_v4_v3_self_fund(facts, inputs);
            }
            if inputs.hop_outputs.contains(&0) {
                return None;
            }
            if !fits_i128(optimal_input) {
                return None;
            }
            let a_swap_in = *inputs.consumed_inputs.first()?;
            let b_swap_in = *inputs.consumed_inputs.get(1)?;
            let c_swap_in = *inputs.consumed_inputs.get(2)?;
            if !fits_i128(a_swap_in) || !fits_i128(b_swap_in) || !fits_i128(c_swap_in) {
                return None;
            }
            let forward_b_cur = fb.out_currency;
            let out_currency_c = fc.out_currency;
            let fee_c = fc.swap_fee;
            let mut at = v4_scaffold_table(inputs);
            let forward_b = at.add(forward_b_cur).ok()?;
            let v3c = at.add(fc.pool_address).ok()?;
            let v4swap_a = mechanics::v4_swap(&mut at, fa, a_swap_in, out_a)?;
            let v4swap_b = mechanics::v4_swap(&mut at, fb, b_swap_in, out_b)?;
            let pm_idx = at.add(pm_idx_sentinel).ok()?;
            let take = PlanStep::V4TakeCompact {
                currency_idx: forward_b,
                currency_addr: forward_b_cur,
                recipient_idx: v3c,
                amount: c_swap_in,
                seeds_pool: None,
                repays_flash: Some(fc.pool_address),
            };
            let flash_c = PlanStep::FlashSwap {
                pool_idx: v3c,
                pool_addr: fc.pool_address,
                protocol: Prot::V3,
                zfo: fc.zfo,
                fee: fee_c,
                out_currency: out_currency_c,
                out_amount: out_c,
                in_currency: forward_b_cur,
                in_amount: c_swap_in,
                recipient_idx: SENTINEL_SELF,
                recipient_pool_addr: None,
                recipient_pool_repays: false,
                auto_repay: false,
                callback: vec![take],
            };
            let inner: Plan = vec![v4swap_a, v4swap_b, flash_c, PlanStep::V4SettleAll];
            let plan: Plan = vec![PlanStep::V4Unlock {
                inner,
                pool_manager_idx: pm_idx,
            }];
            Some((plan, at))
        }
        [Prot::V2, Prot::V3] => {
            if inputs.hop_outputs.contains(&0) {
                return None;
            }
            if !fits_i128(optimal_input) {
                return None;
            }
            let c_swap_in = *inputs.consumed_inputs.get(2)?;
            if !fits_i128(c_swap_in) {
                return None;
            }
            let forward_a_cur = fa.out_currency;
            let in_currency_a = fa.in_currency;
            if in_currency_a != weth {
                return None;
            }
            let mut at = v4_scaffold_table(inputs);
            let v3c = at.add(fc.pool_address).ok()?;
            let forward_a = at.add(forward_a_cur).ok()?;
            let _ = at.add(fb.out_currency).ok()?;
            let v4swap_a = mechanics::v4_swap(&mut at, fa, optimal_input, out_a)?;
            let v2b = at.add(fb.pool_address).ok()?;
            let pm_idx = at.add(pm_idx_sentinel).ok()?;
            let b_step = mechanics::v2_swap(&mut at, fb, out_b, v3c, Some(fc.pool_address), true)?;
            let v4_inner: Plan = vec![
                v4swap_a,
                PlanStep::V4TakeCompact {
                    currency_idx: forward_a,
                    currency_addr: forward_a_cur,
                    recipient_idx: v2b,
                    amount: out_a,
                    seeds_pool: Some(fb.pool_address),
                    repays_flash: None,
                },
                b_step,
                PlanStep::V4SettleDelta {
                    currency_idx: SENTINEL_WETH,
                    currency_addr: weth,
                },
            ];
            let plan: Plan = vec![mechanics::v3_flash(
                &mut at,
                fc,
                out_c,
                c_swap_in,
                false,
                Some((SENTINEL_SELF, None, false)),
                vec![PlanStep::V4Unlock {
                    inner: v4_inner,
                    pool_manager_idx: pm_idx,
                }],
            )?];
            Some((plan, at))
        }
        [Prot::V3, Prot::V2] => {
            if inputs.hop_outputs.contains(&0) {
                return None;
            }
            if !fits_i128(optimal_input) {
                return None;
            }
            let b_swap_in = *inputs.consumed_inputs.get(1)?;
            if !fits_i128(b_swap_in) {
                return None;
            }
            let forward_a_cur = fa.out_currency;
            let fwd_b = fb.out_currency;
            let mut at = v4_scaffold_table(inputs);
            let v3b = at.add(fb.pool_address).ok()?;
            let forward_a = at.add(forward_a_cur).ok()?;
            let _ = at.add(fwd_b).ok()?;
            let v4swap_a = mechanics::v4_swap(&mut at, fa, optimal_input, out_a)?;
            let v2c = at.add(fc.pool_address).ok()?;
            let pm_idx = at.add(pm_idx_sentinel).ok()?;
            let take = PlanStep::V4TakeCompact {
                currency_idx: forward_a,
                currency_addr: forward_a_cur,
                recipient_idx: v3b,
                amount: out_a,
                seeds_pool: None,
                repays_flash: Some(fb.pool_address),
            };
            let v2step = mechanics::v2_swap(&mut at, fc, out_c, SENTINEL_SELF, None, false)?;
            let flash_b = PlanStep::FlashSwap {
                pool_idx: v3b,
                pool_addr: fb.pool_address,
                protocol: Prot::V3,
                zfo: fb.zfo,
                fee: fb.swap_fee,
                out_currency: fwd_b,
                out_amount: out_b,
                in_currency: forward_a_cur,
                in_amount: b_swap_in,
                recipient_idx: v2c,
                recipient_pool_addr: Some(fc.pool_address),
                recipient_pool_repays: false,
                auto_repay: false,
                callback: vec![take, v2step],
            };
            let inner: Plan = vec![
                v4swap_a,
                flash_b,
                PlanStep::V4SettleDelta {
                    currency_idx: SENTINEL_WETH,
                    currency_addr: weth,
                },
            ];
            let plan: Plan = vec![PlanStep::V4Unlock {
                inner,
                pool_manager_idx: pm_idx,
            }];
            Some((plan, at))
        } // A V4-led 3-hop family's (hop1,hop2) ∈ {V2,V3,V4}² is exhaustive
          // under the gate above; no other combination is reachable.
    }
}

// ─────────────────────────────────────────────────────────────────────
// Rule-driven walker for the 7 group-C 3-hop families.
//
// Covers the families whose hop0 is V2/V3 AND some hop is V4 (but not the
// v4-led block — that is `rule_walk_v4_led` — and not the
// `v3v4{v2,v4}` terminal-form merge): `v2v2v4`, `v2v4v4`, `v2v3v4`,
// `v3v2v4`, `v3v3v4`, `v2v4v2`, `v2v4v3`. The rules (ADR-031's Resolution):
//
// **R1 (enclosure root).** Two root forms:
//   • A `V4Unlock` is the root when the V4 hop is the flat terminal
//     (`hop2 == V4` and no flash separates them) — `v2v2v4`, `v2v4v4`. The
//     outer plan is `SelfFund + V4Unlock{flat inner}`.
//   • Otherwise a flash is the root and the `V4Unlock` nests inside its
//     callback (the V4 hop is a sub-enclosure folded into the flash that
//     seeds/repays it). When hop1 flashes (`v2v3v4`, `v3v3v4`) the plan is
//     `V4Sync + fa-flash[fb-flash[Unlock]]` or `V4Sync + fb-flash[a-direct,
//     Unlock]`. When hop2 flashes (`v2v4v2`, `v2v4v3`) the trailing flash
//     wraps the unlock. When the leading hop is a V3 flash and hop1 is a V2
//     flash (`v3v2v4`) the V2 flash nests inside the V3 flash (forward).
//
// **R2 (repay-graph nest + V4 delta threading).** Flashes nest by repay
// chain (reverse for the V3↔V3 nest `v3v3v4`; the single FORWARD nest is
// `v3v2v4`, driven by the new `fb.repay_mechanism = AutoFromExecutor` fact —
// the seeder flash must run outer so the leading V3 flash wraps the V2 flash
// whose repay is drawn at borrow `auto_repay=true`). The V4 delta threading
// (Sync / Settle / Take / SettleΔ / SettleAll) per currency boundary reuses
// the shared `v4_scaffold_table` + the inline ledger already factored in
// `rule_walk_v4_led`; the walker emits the boundary sequence each family's
// bytes pin (`V4Sync`, `V4Settle`, `V4TakeCompact(repays_flash=…)`,
// `V4SettleDelta`, `V4SettleAll`).
//
// **R3 (leaf + seed placement).** The optimal-WETH prefund to a leading V2
// pool is a plain `Erc20Transfer` when an earlier flash or callback supplies
// the balance. Terminal-V4 families instead take the seed from the V4 WETH
// delta inside the unlock, then take the residual profit to SELF. Profit capture via
// `v4_terminal_capture_steps` is NOT emitted here (no group-C family is the
// pure-V4 capture case; the terminal output leaves via a flash or a V2 calc).
//
// The irreducible per-family residue is the `AddressTable` staging ORDER
// (the preamble dumps addresses in insertion order and every `pool_idx` /
// currency reference rides on it) — byte-pinned by `command_stream_bytepin` + the
// `degenbot-simulation` evm2 matrix. Each family reproduces its hand-authored
// staging sequence exactly.
/// `rule_walk_v2v3_v4_mixed` — the rule-driven walker over the group-C
/// families. `facts_for` sets the two group-C facts only where a consumer arm
/// exists (`v3v2v4.repay_mechanism`, `v2v3v4.seed_delivery`); every other hop
/// carries `None`.
#[expect(clippy::too_many_lines, clippy::similar_names)]
fn rule_walk_v2v3_v4_mixed(
    facts: &[HopFacts],
    inputs: &ComposerInputs<'_>,
) -> Option<(Plan, AddressTable)> {
    if facts.len() != 3 {
        return None;
    }
    let (fa, fb, fc) = (&facts[0], &facts[1], &facts[2]);
    // Gate mirrors `derive`'s group-C arm (defense in depth).
    if !matches!(fa.prot, Prot::V2 | Prot::V3) {
        return None;
    }
    if fb.prot != Prot::V4 && fc.prot != Prot::V4 {
        return None;
    }
    if fa.prot == Prot::V3 && fb.prot == Prot::V4 {
        return None; // the v3v4 terminal-form merge owns this slice
    }
    let optimal_input = inputs.optimal_input;
    let out_a = inputs.hop_outputs[0];
    let out_b = inputs.hop_outputs[1];
    let out_c = inputs.hop_outputs[2];
    let weth = inputs.weth_address;
    let pm = inputs.pool_manager_address;

    match [fa.prot, fb.prot, fc.prot] {
        [Prot::V2, Prot::V2, Prot::V4] => {
            if inputs.opts.funding == FundingSource::SelfFund {
                return rule_walk_v2_terminal_v4_self_fund(facts, inputs);
            }
            if inputs.hop_outputs.contains(&0) || !fits_i128(optimal_input) {
                return None;
            }
            let c_swap_in = *inputs.consumed_inputs.get(2)?;
            if !fits_i128(c_swap_in) {
                return None;
            }
            let fwd_b = fb.out_currency;
            let output_c = fc.out_currency;
            let in_currency_c = fc.in_currency;
            let mut at = v4_scaffold_table(inputs);
            let pm_idx = at.add(pm).ok()?;
            let v2a = at.add(fa.pool_address).ok()?;
            let v2b = at.add(fb.pool_address).ok()?;
            let fee_c = fc.swap_fee;
            let ts_c = fc.tick_spacing;
            let c0 = at.add(fc.currency0_address).ok()?;
            let c1 = at.add(fc.currency1_address).ok()?;
            let forward_b = at.add(fwd_b).ok()?;
            let a_step = mechanics::v2_swap_direct(
                &mut at,
                fa,
                out_a,
                fa.out_currency,
                v2b,
                Some(fb.pool_address),
                false,
            )?;
            let b_step =
                mechanics::v2_swap_direct(&mut at, fb, c_swap_in, fwd_b, pm_idx, None, false)?;
            let mut inner: Plan = vec![
                PlanStep::V4Swap {
                    c0_idx: c0,
                    c1_idx: c1,
                    fee: fee_c,
                    tick_spacing: ts_c,
                    hooks_idx: at.add(fc.hook_address).ok()?,
                    zfo: fc.zfo,
                    amount: c_swap_in,
                    in_currency: in_currency_c,
                    in_amount: c_swap_in,
                    out_currency: output_c,
                    out_amount: out_c,
                },
                PlanStep::V4TakeCompact {
                    currency_idx: SENTINEL_WETH,
                    currency_addr: weth,
                    recipient_idx: v2a,
                    amount: optimal_input,
                    seeds_pool: Some(fa.pool_address),
                    repays_flash: None,
                },
                a_step,
                PlanStep::V4Sync {
                    currency_idx: forward_b,
                    currency_addr: fwd_b,
                },
                b_step,
                PlanStep::V4Settle {
                    currency_addr: fwd_b,
                    amount: c_swap_in,
                },
            ];
            let mut plan: Plan = Vec::new();
            match mechanics::terminal_capture(optimal_input, out_c) {
                mechanics::TerminalCapture::Profit(profit) => inner.push(PlanStep::V4TakeCompact {
                    currency_idx: SENTINEL_WETH,
                    currency_addr: weth,
                    recipient_idx: SENTINEL_SELF,
                    amount: profit,
                    seeds_pool: None,
                    repays_flash: None,
                }),
                mechanics::TerminalCapture::Shortfall(shortfall) => {
                    mechanics::declare_capture_shortfall(&mut plan, weth, Some(shortfall));
                }
            }
            inner.push(PlanStep::V4SettleAll);
            plan.push(PlanStep::V4Unlock {
                inner,
                pool_manager_idx: pm_idx,
            });
            Some((plan, at))
        }
        [Prot::V2, Prot::V4, Prot::V4] => {
            if inputs.opts.funding == FundingSource::SelfFund {
                return rule_walk_v2_terminal_v4_self_fund(facts, inputs);
            }
            if inputs.hop_outputs.contains(&0) || !fits_i128(optimal_input) {
                return None;
            }
            let b_swap_in = *inputs.consumed_inputs.get(1)?;
            let c_swap_in = *inputs.consumed_inputs.get(2)?;
            if !fits_i128(b_swap_in) || !fits_i128(c_swap_in) {
                return None;
            }
            let forward_a_cur = fa.out_currency;
            let forward_b_cur = fb.out_currency;
            let in_currency_b = fb.in_currency;
            let output_c = fc.out_currency;
            let in_currency_c = fc.in_currency;
            let mut at = v4_scaffold_table(inputs);
            let pm_idx = at.add(pm).ok()?;
            let forward_a = at.add(forward_a_cur).ok()?;
            let fee_b = fb.swap_fee;
            let ts_b = fb.tick_spacing;
            let fee_c = fc.swap_fee;
            let ts_c = fc.tick_spacing;
            let c0_b = at.add(fb.currency0_address).ok()?;
            let c1_b = at.add(fb.currency1_address).ok()?;
            let c0_c = at.add(fc.currency0_address).ok()?;
            let c1_c = at.add(fc.currency1_address).ok()?;
            let v2a = at.add(fa.pool_address).ok()?;
            let a_step =
                mechanics::v2_swap_direct(&mut at, fa, out_a, forward_a_cur, pm_idx, None, false)?;
            let mut inner: Plan = vec![
                PlanStep::V4Sync {
                    currency_idx: forward_a,
                    currency_addr: forward_a_cur,
                },
                PlanStep::V4Swap {
                    c0_idx: c0_b,
                    c1_idx: c1_b,
                    fee: fee_b,
                    tick_spacing: ts_b,
                    hooks_idx: at.add(fb.hook_address).ok()?,
                    zfo: fb.zfo,
                    amount: b_swap_in,
                    in_currency: in_currency_b,
                    in_amount: b_swap_in,
                    out_currency: forward_b_cur,
                    out_amount: out_b,
                },
                PlanStep::V4Swap {
                    c0_idx: c0_c,
                    c1_idx: c1_c,
                    fee: fee_c,
                    tick_spacing: ts_c,
                    hooks_idx: at.add(fc.hook_address).ok()?,
                    zfo: fc.zfo,
                    amount: c_swap_in,
                    in_currency: in_currency_c,
                    in_amount: c_swap_in,
                    out_currency: output_c,
                    out_amount: out_c,
                },
                PlanStep::V4TakeCompact {
                    currency_idx: SENTINEL_WETH,
                    currency_addr: weth,
                    recipient_idx: v2a,
                    amount: optimal_input,
                    seeds_pool: Some(fa.pool_address),
                    repays_flash: None,
                },
                a_step,
                PlanStep::V4Settle {
                    currency_addr: forward_a_cur,
                    amount: b_swap_in,
                },
            ];
            let mut plan: Plan = Vec::new();
            match mechanics::terminal_capture(optimal_input, out_c) {
                mechanics::TerminalCapture::Profit(profit) => inner.push(PlanStep::V4TakeCompact {
                    currency_idx: SENTINEL_WETH,
                    currency_addr: weth,
                    recipient_idx: SENTINEL_SELF,
                    amount: profit,
                    seeds_pool: None,
                    repays_flash: None,
                }),
                mechanics::TerminalCapture::Shortfall(shortfall) => {
                    mechanics::declare_capture_shortfall(&mut plan, weth, Some(shortfall));
                }
            }
            inner.push(PlanStep::V4SettleAll);
            plan.push(PlanStep::V4Unlock {
                inner,
                pool_manager_idx: pm_idx,
            });
            Some((plan, at))
        }
        // v2v3v4: the WETH prefund to v2a follows `inputs.opts.funding` —
        // SelfFund emits SelfFund + Erc20Transfer{seeds_pool: fa}; the
        // flash-funded arm takes the seed inside the unlock via
        // V4TakeCompact→v2a(seeds). The SelfFund arm takes the terminal V4
        // output to SELF via V4TakeCompact→SELF(out_c).
        [Prot::V2, Prot::V3, Prot::V4] => {
            if inputs.hop_outputs.contains(&0) || !fits_i128(optimal_input) {
                return None;
            }
            let b_swap_in = *inputs.consumed_inputs.get(1)?;
            let c_swap_in = *inputs.consumed_inputs.get(2)?;
            if !fits_i128(b_swap_in) || !fits_i128(c_swap_in) {
                return None;
            }
            // The V4-take seed is mandatory only for flash-funded streams.
            if inputs.opts.funding != FundingSource::SelfFund
                && fa.seed_delivery != Some(SeedDelivery::V4TakeCompact)
            {
                return None;
            }
            let fwd_b = fb.out_currency;
            let fwd_a = fa.out_currency;
            let output_c = fc.out_currency;
            let in_currency_c = fc.in_currency;
            let mut at = v4_scaffold_table(inputs);
            let pm_idx = at.add(pm).ok()?;
            let v2a = at.add(fa.pool_address).ok()?;
            let v3b = at.add(fb.pool_address).ok()?;
            let fee_c = fc.swap_fee;
            let ts_c = fc.tick_spacing;
            let c0 = at.add(fc.currency0_address).ok()?;
            let c1 = at.add(fc.currency1_address).ok()?;
            let forward_b = at.add(fwd_b).ok()?;
            // Set when the (non-self-funded) terminal capture is NEGATIVE.
            let mut capture_shortfall: Option<u128> = None;
            let mut v4_inner: Plan = vec![
                PlanStep::V4Settle {
                    currency_addr: fwd_b,
                    amount: c_swap_in,
                },
                PlanStep::V4Swap {
                    c0_idx: c0,
                    c1_idx: c1,
                    fee: fee_c,
                    tick_spacing: ts_c,
                    hooks_idx: at.add(fc.hook_address).ok()?,
                    zfo: fc.zfo,
                    amount: c_swap_in,
                    in_currency: in_currency_c,
                    in_amount: c_swap_in,
                    out_currency: output_c,
                    out_amount: out_c,
                },
            ];
            if inputs.opts.funding == FundingSource::SelfFund {
                v4_inner.push(PlanStep::V4TakeCompact {
                    currency_idx: SENTINEL_WETH,
                    currency_addr: weth,
                    recipient_idx: SENTINEL_SELF,
                    amount: out_c,
                    seeds_pool: None,
                    repays_flash: None,
                });
            } else {
                v4_inner.push(PlanStep::V4TakeCompact {
                    currency_idx: SENTINEL_WETH,
                    currency_addr: weth,
                    recipient_idx: v2a,
                    amount: optimal_input,
                    seeds_pool: Some(fa.pool_address),
                    repays_flash: None,
                });
                // A losing capture has no positive take: declare the residual at
                // the head of the Plan instead of declining the family.
                match mechanics::terminal_capture(optimal_input, out_c) {
                    mechanics::TerminalCapture::Profit(profit) => {
                        v4_inner.push(PlanStep::V4TakeCompact {
                            currency_idx: SENTINEL_WETH,
                            currency_addr: weth,
                            recipient_idx: SENTINEL_SELF,
                            amount: profit,
                            seeds_pool: None,
                            repays_flash: None,
                        });
                    }
                    mechanics::TerminalCapture::Shortfall(shortfall) => {
                        capture_shortfall = Some(shortfall);
                    }
                }
            }
            v4_inner.extend([
                PlanStep::V4Sync {
                    currency_idx: SENTINEL_WETH,
                    currency_addr: weth,
                },
                PlanStep::V4SettleAll,
            ]);
            let cb: Plan = vec![
                PlanStep::V4Unlock {
                    inner: v4_inner,
                    pool_manager_idx: pm_idx,
                },
                mechanics::v2_swap_direct(
                    &mut at,
                    fa,
                    out_a,
                    fwd_a,
                    v3b,
                    Some(fb.pool_address),
                    true,
                )?,
            ];
            let mut plan: Plan = if inputs.opts.funding == FundingSource::SelfFund {
                vec![
                    PlanStep::SelfFund {
                        currency: weth,
                        amount: optimal_input,
                    },
                    PlanStep::Erc20Transfer {
                        token_idx: SENTINEL_WETH,
                        token_addr: weth,
                        recipient_idx: v2a,
                        amount: optimal_input,
                        seeds_pool: Some(fa.pool_address),
                        repays_flash: None,
                    },
                ]
            } else {
                Vec::new()
            };
            plan.extend([
                PlanStep::V4Sync {
                    currency_idx: forward_b,
                    currency_addr: fwd_b,
                },
                mechanics::v3_flash(
                    &mut at,
                    fb,
                    out_b,
                    b_swap_in,
                    false,
                    Some((pm_idx, None, false)),
                    cb,
                )?,
            ]);
            mechanics::declare_capture_shortfall(&mut plan, weth, capture_shortfall);
            Some((plan, at))
        }
        // v3v2v4: the V2 flash draws its repay at borrow (`auto_repay=true`),
        // driven by `fb.repay_mechanism = AutoFromExecutor`; without that
        // timing sub-fact the walker cannot tell this forward nest from
        // v2v4v2's reverse.
        [Prot::V3, Prot::V2, Prot::V4] => {
            if inputs.hop_outputs.contains(&0) || !fits_i128(optimal_input) {
                return None;
            }
            let b_swap_in = *inputs.consumed_inputs.get(1)?;
            let c_swap_in = *inputs.consumed_inputs.get(2)?;
            if !fits_i128(b_swap_in) || !fits_i128(c_swap_in) {
                return None;
            }
            // The group-C fact: forward nest needs the pre-callback repay draw.
            if fb.repay_mechanism != Some(RepayMechanism::AutoFromExecutor) {
                return None;
            }
            let fwd_b = fb.out_currency;
            let in_b = fb.in_currency;
            let output_c = fc.out_currency;
            let in_currency_c = fc.in_currency;
            let mut at = v4_scaffold_table(inputs);
            let v3a = at.add(fa.pool_address).ok()?;
            let v2b = at.add(fb.pool_address).ok()?;
            let forward_b = at.add(fwd_b).ok()?;
            let fee_c = fc.swap_fee;
            let ts_c = fc.tick_spacing;
            let c0 = at.add(fc.currency0_address).ok()?;
            let c1 = at.add(fc.currency1_address).ok()?;
            let pm_idx = at.add(pm).ok()?;
            let v4_inner: Plan = vec![
                PlanStep::V4Swap {
                    c0_idx: c0,
                    c1_idx: c1,
                    fee: fee_c,
                    tick_spacing: ts_c,
                    hooks_idx: at.add(fc.hook_address).ok()?,
                    zfo: fc.zfo,
                    amount: c_swap_in,
                    in_currency: in_currency_c,
                    in_amount: c_swap_in,
                    out_currency: output_c,
                    out_amount: out_c,
                },
                PlanStep::V4TakeCompact {
                    currency_idx: SENTINEL_WETH,
                    currency_addr: weth,
                    recipient_idx: SENTINEL_SELF,
                    amount: out_c,
                    seeds_pool: None,
                    repays_flash: None,
                },
                PlanStep::V4SettleDelta {
                    currency_idx: forward_b,
                    currency_addr: fwd_b,
                },
            ];
            let v2_flash = PlanStep::FlashSwap {
                pool_idx: v2b,
                pool_addr: fb.pool_address,
                protocol: Prot::V2,
                zfo: fb.zfo,
                fee: fb.swap_fee,
                out_currency: fwd_b,
                out_amount: out_b,
                in_currency: in_b,
                in_amount: b_swap_in,
                recipient_idx: SENTINEL_SELF,
                recipient_pool_addr: None,
                recipient_pool_repays: false,
                auto_repay: true,
                callback: vec![PlanStep::V4Unlock {
                    inner: v4_inner,
                    pool_manager_idx: pm_idx,
                }],
            };
            let a_cb: Plan = vec![
                v2_flash,
                PlanStep::Erc20Transfer {
                    token_idx: SENTINEL_WETH,
                    token_addr: weth,
                    recipient_idx: v3a,
                    amount: optimal_input,
                    seeds_pool: None,
                    repays_flash: Some(fa.pool_address),
                },
            ];
            let plan: Plan = vec![
                PlanStep::SelfFund {
                    currency: weth,
                    amount: optimal_input,
                },
                mechanics::v3_flash(
                    &mut at,
                    fa,
                    out_a,
                    optimal_input,
                    false,
                    Some((v2b, None, false)),
                    a_cb,
                )?,
            ];
            Some((plan, at))
        }
        [Prot::V3, Prot::V3, Prot::V4] => {
            if inputs.opts.funding == FundingSource::SelfFund {
                return rule_walk_v3_v3_v4_self_fund(facts, inputs);
            }
            if inputs.hop_outputs.contains(&0) || !fits_i128(optimal_input) {
                return None;
            }
            let b_swap_in = *inputs.consumed_inputs.get(1)?;
            let c_swap_in = *inputs.consumed_inputs.get(2)?;
            if !fits_i128(b_swap_in) || !fits_i128(c_swap_in) {
                return None;
            }
            let fwd_b = fb.out_currency;
            let output_c = fc.out_currency;
            let in_currency_c = fc.in_currency;
            let mut at = v4_scaffold_table(inputs);
            let pm_idx = at.add(pm).ok()?;
            let v3a = at.add(fa.pool_address).ok()?;
            let v3b = at.add(fb.pool_address).ok()?;
            let forward_b = at.add(fwd_b).ok()?;
            let fee_c = fc.swap_fee;
            let ts_c = fc.tick_spacing;
            let c0 = at.add(fc.currency0_address).ok()?;
            let c1 = at.add(fc.currency1_address).ok()?;
            let v4_inner: Plan = vec![
                PlanStep::V4Settle {
                    currency_addr: fwd_b,
                    amount: c_swap_in,
                },
                PlanStep::V4Swap {
                    c0_idx: c0,
                    c1_idx: c1,
                    fee: fee_c,
                    tick_spacing: ts_c,
                    hooks_idx: at.add(fc.hook_address).ok()?,
                    zfo: fc.zfo,
                    amount: c_swap_in,
                    in_currency: in_currency_c,
                    in_amount: c_swap_in,
                    out_currency: output_c,
                    out_amount: out_c,
                },
                PlanStep::V4TakeCompact {
                    currency_idx: SENTINEL_WETH,
                    currency_addr: weth,
                    recipient_idx: v3a,
                    amount: optimal_input,
                    seeds_pool: None,
                    repays_flash: Some(fa.pool_address),
                },
                PlanStep::V4SettleAll,
            ];
            let unlock = PlanStep::V4Unlock {
                inner: v4_inner,
                pool_manager_idx: pm_idx,
            };
            let inner_a = mechanics::v3_flash(
                &mut at,
                fa,
                out_a,
                optimal_input,
                false,
                Some((v3b, Some(fb.pool_address), true)),
                vec![unlock],
            )?;
            let plan: Plan = vec![
                PlanStep::V4Sync {
                    currency_idx: forward_b,
                    currency_addr: fwd_b,
                },
                mechanics::v3_flash(
                    &mut at,
                    fb,
                    out_b,
                    b_swap_in,
                    false,
                    Some((pm_idx, None, false)),
                    vec![inner_a],
                )?,
            ];
            Some((plan, at))
        }
        [Prot::V2, Prot::V4, Prot::V2] => {
            if inputs.hop_outputs.contains(&0) || !fits_i128(optimal_input) {
                return None;
            }
            let b_swap_in = *inputs.consumed_inputs.get(1)?;
            let c_swap_in = *inputs.consumed_inputs.get(2)?;
            if !fits_i128(b_swap_in) || !fits_i128(c_swap_in) {
                return None;
            }
            let forward_a_cur = fa.out_currency;
            let forward_b_cur = fb.out_currency;
            let in_currency_b = fb.in_currency;
            let in_c = fc.in_currency;
            let mut at = v4_scaffold_table(inputs);
            let pm_idx = at.add(pm).ok()?;
            let forward_a = at.add(forward_a_cur).ok()?;
            let forward_b = at.add(forward_b_cur).ok()?;
            let v2a = at.add(fa.pool_address).ok()?;
            let v2c = at.add(fc.pool_address).ok()?;
            let fee_b = fb.swap_fee;
            let ts_b = fb.tick_spacing;
            let c0_b = at.add(fb.currency0_address).ok()?;
            let c1_b = at.add(fb.currency1_address).ok()?;
            let a_step = mechanics::v2_swap(&mut at, fa, out_a, pm_idx, None, false)?;
            let v4_inner: Plan = vec![
                PlanStep::V4Sync {
                    currency_idx: forward_a,
                    currency_addr: forward_a_cur,
                },
                a_step,
                PlanStep::V4Settle {
                    currency_addr: forward_a_cur,
                    amount: b_swap_in,
                },
                PlanStep::V4Swap {
                    c0_idx: c0_b,
                    c1_idx: c1_b,
                    fee: fee_b,
                    tick_spacing: ts_b,
                    hooks_idx: at.add(fb.hook_address).ok()?,
                    zfo: fb.zfo,
                    amount: b_swap_in,
                    in_currency: in_currency_b,
                    in_amount: b_swap_in,
                    out_currency: forward_b_cur,
                    out_amount: out_b,
                },
                PlanStep::V4TakeCompact {
                    currency_idx: forward_b,
                    currency_addr: forward_b_cur,
                    recipient_idx: v2c,
                    amount: out_b,
                    seeds_pool: None,
                    repays_flash: Some(fc.pool_address),
                },
                PlanStep::V4SettleDelta {
                    currency_idx: forward_a,
                    currency_addr: forward_a_cur,
                },
            ];
            let c_cb: Plan = vec![
                PlanStep::Erc20Transfer {
                    token_idx: SENTINEL_WETH,
                    token_addr: weth,
                    recipient_idx: v2a,
                    amount: optimal_input,
                    seeds_pool: Some(fa.pool_address),
                    repays_flash: None,
                },
                PlanStep::V4Unlock {
                    inner: v4_inner,
                    pool_manager_idx: pm_idx,
                },
            ];
            let plan: Plan = vec![
                PlanStep::SelfFund {
                    currency: weth,
                    amount: optimal_input,
                },
                mechanics::v2_flash(&mut at, fc, out_c, in_c, c_swap_in, c_cb)?,
            ];
            Some((plan, at))
        }
        [Prot::V2, Prot::V4, Prot::V3] => {
            if inputs.hop_outputs.contains(&0) || !fits_i128(optimal_input) {
                return None;
            }
            let v4_swap_in = *inputs.consumed_inputs.get(1)?;
            let c_swap_in = *inputs.consumed_inputs.get(2)?;
            if !fits_i128(v4_swap_in) || !fits_i128(c_swap_in) {
                return None;
            }
            let forward_a_cur = fa.out_currency;
            let forward_b_cur = fb.out_currency;
            let in_currency_b = fb.in_currency;
            let mut at = v4_scaffold_table(inputs);
            let pm_idx = at.add(pm).ok()?;
            let forward_a = at.add(forward_a_cur).ok()?;
            let forward_b = at.add(forward_b_cur).ok()?;
            let v2a = at.add(fa.pool_address).ok()?;
            let v3c = at.add(fc.pool_address).ok()?;
            let fee_b = fb.swap_fee;
            let ts_b = fb.tick_spacing;
            let c0_b = at.add(fb.currency0_address).ok()?;
            let c1_b = at.add(fb.currency1_address).ok()?;
            let a_step = mechanics::v2_swap(&mut at, fa, out_a, pm_idx, None, false)?;
            let v4_inner: Plan = vec![
                PlanStep::V4Sync {
                    currency_idx: forward_a,
                    currency_addr: forward_a_cur,
                },
                a_step,
                PlanStep::V4Settle {
                    currency_addr: forward_a_cur,
                    amount: v4_swap_in,
                },
                PlanStep::V4Swap {
                    c0_idx: c0_b,
                    c1_idx: c1_b,
                    fee: fee_b,
                    tick_spacing: ts_b,
                    hooks_idx: at.add(fb.hook_address).ok()?,
                    zfo: fb.zfo,
                    amount: v4_swap_in,
                    in_currency: in_currency_b,
                    in_amount: v4_swap_in,
                    out_currency: forward_b_cur,
                    out_amount: out_b,
                },
                PlanStep::V4TakeCompact {
                    currency_idx: forward_b,
                    currency_addr: forward_b_cur,
                    recipient_idx: v3c,
                    amount: c_swap_in,
                    seeds_pool: None,
                    repays_flash: Some(fc.pool_address),
                },
                PlanStep::V4SettleDelta {
                    currency_idx: forward_a,
                    currency_addr: forward_a_cur,
                },
            ];
            let c_cb: Plan = vec![
                PlanStep::Erc20Transfer {
                    token_idx: SENTINEL_WETH,
                    token_addr: weth,
                    recipient_idx: v2a,
                    amount: optimal_input,
                    seeds_pool: Some(fa.pool_address),
                    repays_flash: None,
                },
                PlanStep::V4Unlock {
                    inner: v4_inner,
                    pool_manager_idx: pm_idx,
                },
            ];
            let plan: Plan = vec![
                PlanStep::SelfFund {
                    currency: weth,
                    amount: optimal_input,
                },
                mechanics::v3_flash(
                    &mut at,
                    fc,
                    out_c,
                    c_swap_in,
                    false,
                    Some((SENTINEL_SELF, None, false)),
                    c_cb,
                )?,
            ];
            Some((plan, at))
        }
        // Every shape the group-C gate admits is handled above; the remaining
        // Prot combinations belong to another walker (all-V2/V3, V4-led, or
        // the v3v4 merge). Reaching one is a gate-dispatch defect, never a
        // routine unsupported shape.
        [Prot::V2 | Prot::V3, Prot::V2 | Prot::V3, Prot::V2 | Prot::V3] => unreachable!(
            "rule_walk_v2v3_v4_mixed reached for a V4-less three-hop shape: {:?}",
            [fa.prot, fb.prot, fc.prot]
        ),
        [Prot::V3, Prot::V4, Prot::V2 | Prot::V3 | Prot::V4] => unreachable!(
            "rule_walk_v2v3_v4_mixed reached for a v3v4 merge shape: {:?}",
            [fa.prot, fb.prot, fc.prot]
        ),
        [Prot::V4, _, _] => unreachable!(
            "rule_walk_v2v3_v4_mixed reached outside the group-C gate: {:?}",
            [fa.prot, fb.prot, fc.prot]
        ),
    }
}

/// Self-funded V2-led terminal-V4 paths pay the entry seed from held capital.
/// They never fund that seed by taking the not-yet-earned terminal V4 output.
fn rule_walk_v2_terminal_v4_self_fund(
    facts: &[HopFacts],
    inputs: &ComposerInputs<'_>,
) -> Option<(Plan, AddressTable)> {
    let (fa, fb, fc) = (&facts[0], &facts[1], &facts[2]);
    let optimal = inputs.optimal_input;
    let out_a = inputs.hop_outputs[0];
    let out_b = inputs.hop_outputs[1];
    let out_c = inputs.hop_outputs[2];
    let b_input = *inputs.consumed_inputs.get(1)?;
    let c_input = *inputs.consumed_inputs.get(2)?;
    if inputs.hop_outputs.contains(&0)
        || !fits_i128(optimal)
        || !fits_i128(b_input)
        || !fits_i128(c_input)
        || fa.out_currency != fb.in_currency
        || fc.in_currency != fb.out_currency
    {
        return None;
    }
    let mut at = v4_scaffold_table(inputs);
    let pm = at.add(inputs.pool_manager_address).ok()?;
    let v2a = at.add(fa.pool_address).ok()?;
    let forward = at.add(fb.out_currency).ok()?;
    let entry = at.add(fa.in_currency).ok()?;
    let terminal = at.add(fc.out_currency).ok()?;
    let mut inner = Vec::new();
    if fb.prot == Prot::V2 {
        let v2b = at.add(fb.pool_address).ok()?;
        inner.extend([
            mechanics::v4_sync(forward, fb.out_currency),
            mechanics::erc20_transfer(
                entry,
                fa.in_currency,
                v2a,
                optimal,
                Some(fa.pool_address),
                None,
            ),
            mechanics::v2_swap(&mut at, fa, out_a, v2b, Some(fb.pool_address), false)?,
            mechanics::v2_swap(&mut at, fb, out_b, pm, None, false)?,
            mechanics::v4_settle(fb.out_currency, c_input),
        ]);
    } else {
        let second_input = at.add(fb.in_currency).ok()?;
        inner.extend([
            mechanics::v4_sync(second_input, fb.in_currency),
            mechanics::erc20_transfer(
                entry,
                fa.in_currency,
                v2a,
                optimal,
                Some(fa.pool_address),
                None,
            ),
            mechanics::v2_swap_direct(&mut at, fa, b_input, fa.out_currency, pm, None, false)?,
            mechanics::v4_swap(&mut at, fb, b_input, inputs.hop_outputs[1])?,
            mechanics::v4_settle(fb.in_currency, b_input),
        ]);
    }
    inner.extend([
        mechanics::v4_swap(&mut at, fc, c_input, out_c)?,
        mechanics::v4_take_compact_at(terminal, fc.out_currency, SENTINEL_SELF, out_c, None, None),
        mechanics::v4_settle_all(),
    ]);
    Some((
        vec![
            mechanics::self_fund(fa.in_currency, optimal),
            mechanics::v4_unlock(inner, pm),
        ],
        at,
    ))
}

/// Self-funded V4→V4→V3 pays each V4 debt from held capital or the terminal
/// swap output. The terminal V3 auto-pays its callback delta, so no flash debt
/// or profit-dependent terminal take is needed.
fn rule_walk_v4_v4_v3_self_fund(
    facts: &[HopFacts],
    inputs: &ComposerInputs<'_>,
) -> Option<(Plan, AddressTable)> {
    let (fa, fb, fc) = (&facts[0], &facts[1], &facts[2]);
    let a_input = *inputs.consumed_inputs.first()?;
    let b_input = *inputs.consumed_inputs.get(1)?;
    let c_input = *inputs.consumed_inputs.get(2)?;
    let out_b = inputs.hop_outputs[1];
    let out_c = inputs.hop_outputs[2];
    if inputs.hop_outputs.contains(&0)
        || !fits_i128(a_input)
        || !fits_i128(b_input)
        || !fits_i128(c_input)
        || c_input > out_b
        || fa.out_currency != fb.in_currency
        || fc.in_currency != fb.out_currency
    {
        return None;
    }
    let mut at = v4_scaffold_table(inputs);
    let forward = at.add(fb.out_currency).ok()?;
    let first_input = at.add(fa.in_currency).ok()?;
    let second_input = at.add(fb.in_currency).ok()?;
    // Order-preserving stage: `v3_direct` re-resolves this pool at its step.
    let _ = at.add(fc.pool_address).ok()?;
    let pm = at.add(inputs.pool_manager_address).ok()?;
    let inner = vec![
        mechanics::v4_swap(&mut at, fa, a_input, inputs.hop_outputs[0])?,
        mechanics::v4_sync(second_input, fb.in_currency),
        mechanics::erc20_transfer(second_input, fb.in_currency, pm, b_input, None, None),
        mechanics::v4_swap(&mut at, fb, b_input, out_b)?,
        mechanics::v4_settle(fb.in_currency, b_input),
        mechanics::v4_take_compact_at(forward, fb.out_currency, SENTINEL_SELF, c_input, None, None),
        mechanics::v3_direct(&mut at, fc, c_input, out_c, SENTINEL_SELF)?,
        mechanics::v4_settle_delta(first_input, fa.in_currency),
        mechanics::v4_settle_all(),
    ];
    Some((
        vec![
            mechanics::self_fund(fa.in_currency, a_input),
            mechanics::self_fund(fb.in_currency, b_input),
            mechanics::v4_unlock(inner, pm),
        ],
        at,
    ))
}

/// Self-funded V3→V3→V4 pays both V3 callback deltas from held capital.
/// The second swap feeds PoolManager settlement directly; no nested flash
/// creates an intermediate-currency repayment or requires terminal profit.
fn rule_walk_v3_v3_v4_self_fund(
    facts: &[HopFacts],
    inputs: &ComposerInputs<'_>,
) -> Option<(Plan, AddressTable)> {
    let (fa, fb, fc) = (&facts[0], &facts[1], &facts[2]);
    let optimal = inputs.optimal_input;
    let b_input = *inputs.consumed_inputs.get(1)?;
    let c_input = *inputs.consumed_inputs.get(2)?;
    let out_a = inputs.hop_outputs[0];
    let out_b = inputs.hop_outputs[1];
    let out_c = inputs.hop_outputs[2];
    if inputs.hop_outputs.contains(&0)
        || !fits_i128(optimal)
        || !fits_i128(b_input)
        || !fits_i128(c_input)
        || b_input > out_a
        || fa.out_currency != fb.in_currency
        || fc.in_currency != fb.out_currency
    {
        return None;
    }
    let mut at = v4_scaffold_table(inputs);
    let pm = at.add(inputs.pool_manager_address).ok()?;
    // Order-preserving stages: `v3_direct` re-resolves both V3 pools at their
    // steps; the golden preamble order is fixed by these two `add` calls.
    let _ = at.add(fa.pool_address).ok()?;
    let _ = at.add(fb.pool_address).ok()?;
    let forward = at.add(fb.out_currency).ok()?;
    let terminal = at.add(fc.out_currency).ok()?;
    let inner = vec![
        mechanics::v3_direct(&mut at, fa, optimal, out_a, SENTINEL_SELF)?,
        mechanics::v3_direct(&mut at, fb, b_input, out_b, pm)?,
        mechanics::v4_swap(&mut at, fc, c_input, out_c)?,
        mechanics::v4_settle(fb.out_currency, c_input),
        mechanics::v4_take_compact_at(terminal, fc.out_currency, SENTINEL_SELF, out_c, None, None),
        mechanics::v4_settle_all(),
    ];
    Some((
        vec![
            mechanics::self_fund(fa.in_currency, optimal),
            mechanics::self_fund(fb.in_currency, b_input),
            mechanics::v4_sync(forward, fb.out_currency),
            mechanics::v4_unlock(inner, pm),
        ],
        at,
    ))
}

#[cfg(test)]
mod rule_walker_tests {
    #![expect(clippy::cast_possible_truncation, clippy::expect_used)]
    use super::super::test_support as tf;
    use super::{
        derive, rule_walk_v2v3, rule_walk_v2v3_v4_mixed, rule_walk_v4_led, FundingSource,
        SeedDelivery,
    };
    use crate::composers::{encode_cmd_3_hop, ComposerInputs, EncodeOptions};
    use crate::encoders::enc_preamble;
    use crate::grammar_ledger::Prot;
    use crate::grammar_plan::{plan_to_bytes, PlanStep};
    use crate::grammar_walker::facts_for;
    use alloy::primitives::Address;
    use degenbot_execution::{HopInfo, PathInfo};

    const WETH: Address = tf::WETH;
    const PM: Address = tf::PM;
    const EXEC: Address = tf::EXECUTOR;

    fn hop(prots: &[Prot], i: usize) -> HopInfo {
        let cycle = [tf::WETH, tf::USDC, tf::WBTC];
        let (in_t, out_t) = (cycle[i % 3], cycle[(i + 1) % 3]);
        match prots[i] {
            Prot::V2 => tf::v2(in_t, out_t, i as u8),
            Prot::V3 => tf::v3(in_t, out_t, i as u8),
            Prot::V4 => unreachable!("V4 excluded by the walker gate"),
        }
    }

    fn full_bytes(plan: &crate::grammar_plan::Plan, at: &crate::encoders::AddressTable) -> Vec<u8> {
        let mut b = enc_preamble(at);
        b.extend_from_slice(&plan_to_bytes(plan, at).expect("test plan must encode"));
        b
    }

    fn collect_v2_calc_amounts(plan: &[PlanStep], out: &mut Vec<u128>) {
        for step in plan {
            match step {
                PlanStep::V2SwapCalc { out_amount, .. } => out.push(*out_amount),
                PlanStep::FlashSwap { callback, .. } => collect_v2_calc_amounts(callback, out),
                PlanStep::V4Unlock { inner, .. } => collect_v2_calc_amounts(inner, out),
                _ => {}
            }
        }
    }

    /// A V2 calldata step credits that hop's output (`hop_outputs[hop]`), never
    /// the next hop's overfeed-clamped executable input (`consumed_inputs[hop+1]`).
    #[test]
    fn v2_calc_out_amount_is_the_hop_output_not_the_next_consumed_input() {
        let cases: [([Prot; 3], usize, bool); 3] = [
            ([Prot::V2, Prot::V4, Prot::V2], 0, false),
            ([Prot::V2, Prot::V4, Prot::V3], 0, false),
            ([Prot::V2, Prot::V2, Prot::V4], 1, true),
        ];
        let outs = [1_000_000u128, 900_000, 800_000];
        let consumed = [1_000_000u128, 777_000, 700_000];
        for (prots, hop_index, self_fund) in cases {
            let path = PathInfo::new(v4_led_hops(&prots));
            let inputs = ComposerInputs {
                executor_address: EXEC,
                pool_manager_address: PM,
                weth_address: WETH,
                optimal_input: 1_000_000,
                hop_outputs: &outs,
                consumed_inputs: &consumed,
                opts: if self_fund {
                    EncodeOptions {
                        funding: FundingSource::SelfFund,
                        ..EncodeOptions::default()
                    }
                } else {
                    EncodeOptions::default()
                },
            };
            let facts = facts_for(&path, &inputs).expect("facts exist");
            let (plan, _at) = derive(&facts, &inputs).expect("shape derives");
            let mut amounts = Vec::new();
            collect_v2_calc_amounts(&plan, &mut amounts);
            assert!(
                amounts.contains(&outs[hop_index]),
                "{prots:?}: V2SwapCalc must credit hop_outputs[{hop_index}] = {}; got {amounts:?}",
                outs[hop_index]
            );
            assert!(
                !amounts.contains(&consumed[hop_index + 1]),
                "{prots:?}: V2SwapCalc must not credit consumed_inputs[{}] = {}; got {amounts:?}",
                hop_index + 1,
                consumed[hop_index + 1]
            );
        }
    }

    /// Walker coverage pin: `rule_walk_v2v3` produces an encodable plan for
    /// every V2/V3-only 3-hop family across the amount + output grid. (`derive`
    /// routes straight into this walker, so comparing the two would be a
    /// routing tautology.)
    #[test]
    fn rule_walker_encodes_the_7_v2v3_families() {
        let families: [[Prot; 3]; 7] = [
            [Prot::V3, Prot::V3, Prot::V3],
            [Prot::V3, Prot::V3, Prot::V2],
            [Prot::V3, Prot::V2, Prot::V3],
            [Prot::V3, Prot::V2, Prot::V2],
            [Prot::V2, Prot::V2, Prot::V3],
            [Prot::V2, Prot::V3, Prot::V3],
            [Prot::V2, Prot::V3, Prot::V2],
        ];
        let configs = tf::configs();

        for fam in families {
            let hops: Vec<HopInfo> = (0..3).map(|i| hop(&fam, i)).collect();
            let path = PathInfo::new(hops);
            let label = format!("{}{}{}", fam[0] as u8, fam[1] as u8, fam[2] as u8);
            for (ci, (optimal, outs, consumed)) in configs.iter().enumerate() {
                let inputs = ComposerInputs {
                    executor_address: EXEC,
                    pool_manager_address: PM,
                    weth_address: WETH,
                    optimal_input: *optimal,
                    hop_outputs: outs.as_slice(),
                    consumed_inputs: consumed.as_slice(),
                    opts: EncodeOptions::default(),
                };
                let facts = facts_for(&path, &inputs).expect("facts exist");
                let (plan_wlk, at_wlk) =
                    rule_walk_v2v3(&facts, &inputs).expect("walker produces a plan");
                let bytes_wlk = full_bytes(&plan_wlk, &at_wlk);
                assert!(
                    !plan_wlk.is_empty() && !bytes_wlk.is_empty(),
                    "walker emitted an empty plan for family {label} config {ci}"
                );
            }
        }
    }

    /// A shape the stage gate owns elsewhere must fail loudly instead of
    /// folding into the walker's routine `None` decline.
    #[test]
    #[should_panic(expected = "all-V2 three-hop shape")]
    fn stage_pools_rejects_an_out_of_gate_shape_loudly() {
        let fam = [Prot::V2, Prot::V2, Prot::V2];
        let hops: Vec<HopInfo> = (0..3).map(|i| hop(&fam, i)).collect();
        let path = PathInfo::new(hops);
        let inputs = ComposerInputs {
            executor_address: EXEC,
            pool_manager_address: PM,
            weth_address: WETH,
            optimal_input: 1_000_000,
            hop_outputs: &[1_000_000; 3],
            consumed_inputs: &[999_000; 3],
            opts: EncodeOptions::default(),
        };
        let facts = facts_for(&path, &inputs).expect("facts exist");
        let refs = [&facts[0], &facts[1], &facts[2]];
        let mut at = crate::encoders::AddressTable::default();
        let _ = super::stage_pools(&mut at, &refs);
    }

    /// Mirror of `command_stream_bytepin`'s V4-led slice: a 3-hop WETH/USDC/WBTC cycle
    /// where each slot is independently V4-led (`hop0 == V4`).
    fn v4_led_hops(prots: &[Prot]) -> Vec<HopInfo> {
        let cycle = [tf::WETH, tf::USDC, tf::WBTC];
        (0..3)
            .map(|i| {
                let (in_t, out_t) = (cycle[i % 3], cycle[(i + 1) % 3]);
                match prots[i] {
                    Prot::V2 => tf::v2(in_t, out_t, i as u8),
                    Prot::V3 => tf::v3(in_t, out_t, i as u8),
                    Prot::V4 => tf::v4(in_t, out_t, i as u8),
                }
            })
            .collect()
    }

    /// Walker coverage pin: `rule_walk_v4_led` produces an encodable plan for
    /// the V4-led families the grid admits. (`derive` routes straight into this
    /// walker, so comparing the two would be a routing tautology.)
    #[test]
    fn rule_walker_covers_the_v4_led_group() {
        // The 9 V4-led families — hop0 is always V4; (hop1,hop2) ∈ {V2,V3,V4}².
        let families: [[Prot; 3]; 9] = [
            [Prot::V4, Prot::V4, Prot::V4],
            [Prot::V4, Prot::V2, Prot::V2],
            [Prot::V4, Prot::V2, Prot::V4],
            [Prot::V4, Prot::V3, Prot::V3],
            [Prot::V4, Prot::V3, Prot::V4],
            [Prot::V4, Prot::V4, Prot::V2],
            [Prot::V4, Prot::V4, Prot::V3],
            [Prot::V4, Prot::V2, Prot::V3],
            [Prot::V4, Prot::V3, Prot::V2],
        ];
        let configs = tf::configs();
        let opts = tf::opts();
        let mut encoded = 0usize;

        for fam in families {
            let hops = v4_led_hops(&fam);
            let path = PathInfo::new(hops);
            let label = format!("{}{}{}", fam[0] as u8, fam[1] as u8, fam[2] as u8);
            for &(olabel, opt) in &opts {
                for (ci, (optimal, outs, consumed)) in configs.iter().enumerate() {
                    let inputs = ComposerInputs {
                        executor_address: EXEC,
                        pool_manager_address: PM,
                        weth_address: WETH,
                        optimal_input: *optimal,
                        hop_outputs: outs.as_slice(),
                        consumed_inputs: consumed.as_slice(),
                        opts: opt,
                    };
                    let facts = facts_for(&path, &inputs).expect("facts exist");
                    if let Some((plan_wlk, at_wlk)) = rule_walk_v4_led(&facts, &inputs) {
                        let bytes_wlk = full_bytes(&plan_wlk, &at_wlk);
                        assert!(
                            !plan_wlk.is_empty() && !bytes_wlk.is_empty(),
                            "walker emitted an empty plan for family {label} opt {olabel} cfg {ci}"
                        );
                        encoded += 1;
                    }
                }
            }
        }
        assert!(
            encoded > 0,
            "the grid must exercise at least one encodable plan"
        );
    }

    #[test]
    fn losing_v3_v3_v4_inpathflash_is_a_typed_encode_refusal() {
        let path = PathInfo::new(v4_led_hops(&[Prot::V3, Prot::V3, Prot::V4]));
        let inputs = ComposerInputs {
            executor_address: EXEC,
            pool_manager_address: PM,
            weth_address: WETH,
            optimal_input: 1_000,
            hop_outputs: &[900, 900, 900],
            consumed_inputs: &[1_000, 900, 900],
            opts: EncodeOptions {
                initial_capital: crate::grammar_ledger::InitialCapital::Zero,
                ..Default::default()
            },
        };
        assert!(
            matches!(
                crate::grammar_shape::derive_shape_detailed(&path, &inputs),
                crate::grammar_shape::Derive::InsolventZeroCapital(_)
            ),
            "a losing WETH cycle must report the typed zero-capital deficit, not an unrelated decline"
        );
    }

    #[test]
    fn discontinuous_v3_v3_v4_is_a_typed_encode_refusal() {
        let mut hops = v4_led_hops(&[Prot::V3, Prot::V3, Prot::V4]);
        for hop in &mut hops {
            match hop {
                HopInfo::V2(h) => h.zfo = false,
                HopInfo::V3(h) => h.zfo = false,
                HopInfo::V4(h) => h.zfo = false,
            }
        }
        let inputs = ComposerInputs {
            executor_address: EXEC,
            pool_manager_address: PM,
            weth_address: WETH,
            optimal_input: 1_000,
            hop_outputs: &[900, 900, 900],
            consumed_inputs: &[1_000, 900, 900],
            opts: EncodeOptions {
                funding: FundingSource::SelfFund,
                ..Default::default()
            },
        };
        assert!(
            matches!(
                crate::grammar_shape::derive_shape_detailed(&PathInfo::new(hops), &inputs),
                crate::grammar_shape::Derive::Declined
            ),
            "a path whose hop currencies do not connect must refuse as Declined"
        );
    }

    #[test]
    fn losing_v4_v4_v4_settles_from_held_capital_not_a_declared_capture() {
        let hops = v4_led_hops(&[Prot::V4, Prot::V4, Prot::V4]);
        let path = PathInfo::new(hops);
        let inputs = ComposerInputs {
            executor_address: EXEC,
            pool_manager_address: PM,
            weth_address: WETH,
            optimal_input: 1_000,
            hop_outputs: &[1_000, 1_000, 900],
            consumed_inputs: &[1_000, 1_000, 1_000],
            opts: EncodeOptions::default(),
        };
        let facts = facts_for(&path, &inputs).expect("facts exist");
        let (plan, _at) = rule_walk_v4_led(&facts, &inputs).expect("v4v4v4 plan");
        assert!(
            !plan
                .iter()
                .any(|step| matches!(step, crate::grammar_plan::PlanStep::CaptureShortfall { .. })),
            "a pure-V4 loss settles from held capital, not a declared capture: {plan:?}"
        );
        assert!(
            matches!(
                crate::grammar_shape::derive_shape_detailed(&path, &inputs),
                crate::grammar_shape::Derive::Encoded(_)
            ),
            "the held-capital stance encodes the losing pure-V4 stream"
        );
        let zero_inputs = ComposerInputs {
            opts: EncodeOptions {
                initial_capital: crate::grammar_ledger::InitialCapital::Zero,
                ..Default::default()
            },
            ..inputs
        };
        assert!(
            matches!(
                crate::grammar_shape::derive_shape_detailed(&path, &zero_inputs),
                crate::grammar_shape::Derive::InsolventZeroCapital(_)
            ),
            "the zero-capital stance reports the typed deficit"
        );
    }

    #[test]
    fn losing_v4_v4_v4_self_funds_before_the_profit_assert() {
        let mut hops = v4_led_hops(&[Prot::V4, Prot::V4, Prot::V4]);
        for hop in &mut hops {
            match hop {
                HopInfo::V2(h) => h.zfo = false,
                HopInfo::V3(h) => h.zfo = false,
                HopInfo::V4(h) => h.zfo = false,
            }
        }
        assert!(
            encode_cmd_3_hop(
                &PathInfo::new(hops),
                1_000,
                &[900, 900, 900],
                &[1_000, 900, 900],
                EXEC,
                PM,
                WETH,
                EncodeOptions {
                    funding: FundingSource::SelfFund,
                    ..Default::default()
                },
            )
            .is_some(),
            "pure V4 must self-fund the entry swap and leave loss rejection on-chain"
        );
    }

    #[test]
    fn discontinuous_v4_v4_v3_is_a_typed_encode_refusal() {
        let mut hops = v4_led_hops(&[Prot::V4, Prot::V4, Prot::V3]);
        for hop in &mut hops {
            match hop {
                HopInfo::V2(h) => h.zfo = false,
                HopInfo::V3(h) => h.zfo = false,
                HopInfo::V4(h) => h.zfo = false,
            }
        }
        let inputs = ComposerInputs {
            executor_address: EXEC,
            pool_manager_address: PM,
            weth_address: WETH,
            optimal_input: 1_000,
            hop_outputs: &[900, 900, 900],
            consumed_inputs: &[1_000, 900, 900],
            opts: EncodeOptions {
                funding: FundingSource::SelfFund,
                ..Default::default()
            },
        };
        assert!(
            matches!(
                crate::grammar_shape::derive_shape_detailed(&PathInfo::new(hops), &inputs),
                crate::grammar_shape::Derive::Declined
            ),
            "a path whose hop currencies do not connect must refuse as Declined"
        );
    }

    #[test]
    fn losing_v2_v3_v4_self_funds_before_the_profit_assert() {
        let mut hops = v4_led_hops(&[Prot::V2, Prot::V3, Prot::V4]);
        for hop in &mut hops {
            match hop {
                HopInfo::V2(h) => h.zfo = false,
                HopInfo::V3(h) => h.zfo = false,
                HopInfo::V4(h) => h.zfo = false,
            }
        }
        let path = PathInfo::new(hops);
        let inputs = ComposerInputs {
            executor_address: EXEC,
            pool_manager_address: PM,
            weth_address: WETH,
            optimal_input: 1_000,
            hop_outputs: &[900, 900, 900],
            consumed_inputs: &[1_000, 900, 900],
            opts: EncodeOptions {
                funding: FundingSource::SelfFund,
                ..Default::default()
            },
        };
        let facts = facts_for(&path, &inputs).expect("facts exist");
        assert_eq!(
            facts[0].seed_delivery,
            Some(SeedDelivery::V4TakeCompact),
            "the regression must exercise the V4-take funding arm"
        );
        assert!(
            derive(&facts, &inputs).is_some(),
            "self-funding must produce a solvent plan and leave loss rejection on-chain"
        );
    }

    /// Walker coverage pin: `rule_walk_v2v3_v4_mixed` produces an encodable
    /// plan for the group-C families the grid admits. (`derive` routes straight
    /// into this walker, so comparing the two would be a routing tautology.)
    #[test]
    fn rule_walker_covers_the_group_c() {
        // The 7 group-C families — hop0 ∈ {V2,V3}; (hop1,hop2) span the V4-crossing
        // pairs that are neither v4-led nor the v3v4 terminal-form merge.
        let families: [[Prot; 3]; 7] = [
            [Prot::V2, Prot::V2, Prot::V4],
            [Prot::V2, Prot::V4, Prot::V4],
            [Prot::V2, Prot::V3, Prot::V4],
            [Prot::V3, Prot::V2, Prot::V4],
            [Prot::V3, Prot::V3, Prot::V4],
            [Prot::V2, Prot::V4, Prot::V2],
            [Prot::V2, Prot::V4, Prot::V3],
        ];
        let configs = tf::configs();
        let opts = tf::opts();
        let mut encoded = 0usize;

        for fam in families {
            let hops = v4_led_hops(&fam);
            let path = PathInfo::new(hops);
            let label = format!("{}{}{}", fam[0] as u8, fam[1] as u8, fam[2] as u8);
            for &(olabel, opt) in &opts {
                for (ci, (optimal, outs, consumed)) in configs.iter().enumerate() {
                    let inputs = ComposerInputs {
                        executor_address: EXEC,
                        pool_manager_address: PM,
                        weth_address: WETH,
                        optimal_input: *optimal,
                        hop_outputs: outs.as_slice(),
                        consumed_inputs: consumed.as_slice(),
                        opts: opt,
                    };
                    let facts = facts_for(&path, &inputs).expect("facts exist");
                    if let Some((plan_wlk, at_wlk)) = rule_walk_v2v3_v4_mixed(&facts, &inputs) {
                        let bytes_wlk = full_bytes(&plan_wlk, &at_wlk);
                        assert!(
                            !plan_wlk.is_empty() && !bytes_wlk.is_empty(),
                            "walker emitted an empty plan for family {label} opt {olabel} cfg {ci}"
                        );
                        encoded += 1;
                    }
                }
            }
        }
        assert!(
            encoded > 0,
            "the grid must exercise at least one encodable plan"
        );
    }
}

/// Scoped honesty gate for the self-funded funding posture (ADR-031's
/// mechanics addendum).
///
/// The scanned scope is exactly the four self-funded regions: the three named
/// rule arms plus the merged `v3v4` unlock-internal branch between the
/// `mechanics-honesty` markers. Every older arm in this module is deliberately
/// out of scope — they carry literals this gate must not police — so the
/// extraction is by name/marker, never whole-file.
#[cfg(test)]
mod mechanics_honesty {
    /// This module's own source: the gate reads the file the compiler builds,
    /// so a region can only pass by being what ships.
    const SOURCE: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/src/grammar_walker/shapes/three_hop.rs"
    ));

    /// The named self-funded rule arms, as `(label, signature needle)`. The
    /// needle is a top-level `fn`, so its body ends at the first column-0 `}`.
    const FN_REGIONS: [(&str, &str); 3] = [
        (
            "v2-terminal-v4 self-funded",
            "fn rule_walk_v2_terminal_v4_self_fund(",
        ),
        ("v4-v4-v3 self-funded", "fn rule_walk_v4_v4_v3_self_fund("),
        ("v3-v3-v4 self-funded", "fn rule_walk_v3_v3_v4_self_fund("),
    ];

    /// The marker pair delimiting the merged `v3v4` unlock-internal branch.
    const MARKED_BEGIN: &str = "// mechanics-honesty:begin self-funded-unlock-internal";
    const MARKED_END: &str = "// mechanics-honesty:end self-funded-unlock-internal";

    /// Extract a top-level `fn` body, proving the extraction is the function it
    /// names: the signature must be present and the text must reach the
    /// column-0 close.
    #[expect(clippy::panic)]
    fn fn_region(needle: &str) -> &'static str {
        let start = SOURCE
            .find(needle)
            .unwrap_or_else(|| panic!("self-funded region `{needle}` is gone"));
        let body = &SOURCE[start..];
        let mut offset = 0;
        for line in body.split_inclusive('\n') {
            offset += line.len();
            if line.trim_end() == "}" {
                let region = &body[..offset];
                assert!(
                    region.contains("Option<(Plan, AddressTable)>"),
                    "`{needle}` extracted without its signature — the gate is \
                     scanning the wrong text"
                );
                return region;
            }
        }
        panic!("`{needle}` never closes at column 0");
    }

    /// Extract the marker-delimited merged branch, proving it is the
    /// self-funded one (its mechanics calls are the anchors).
    #[expect(clippy::panic)]
    fn marked_region() -> &'static str {
        let begin = SOURCE.find(MARKED_BEGIN).unwrap_or_else(|| {
            panic!("the merged v3v4 self-funded branch lost its opening marker")
        }) + MARKED_BEGIN.len();
        let rest = &SOURCE[begin..];
        let end = rest.find(MARKED_END).unwrap_or_else(|| {
            panic!("the merged v3v4 self-funded branch lost its closing marker")
        });
        let region = &rest[..end];
        assert!(
            region.contains("mechanics::erc20_transfer")
                && region.contains("mechanics::v4_take_compact"),
            "the marker-delimited branch is not the self-funded unlock-internal tail"
        );
        region
    }

    /// The self-funded regions emit through `mechanics` primitives only: a
    /// hand-built `PlanStep` inside one of them is a per-family Plan body
    /// growing back, which no golden or validator gate can see as such.
    #[test]
    fn self_funded_regions_emit_only_through_mechanics() {
        let mut regions: Vec<(&str, &'static str)> = FN_REGIONS
            .iter()
            .map(|(label, needle)| (*label, fn_region(needle)))
            .collect();
        regions.push(("v3v4 unlock-internal self-funded", marked_region()));
        let mut offenders: Vec<String> = Vec::new();
        for (label, region) in regions {
            let literals = region.matches("PlanStep::").count();
            if literals > 0 {
                offenders.push(format!("{label}: {literals}"));
            }
        }
        assert!(
            offenders.is_empty(),
            "self-funded walker regions still hand-build PlanStep literals \
             ({}) — every step must come from a `mechanics` primitive",
            offenders.join(", ")
        );
    }
}
