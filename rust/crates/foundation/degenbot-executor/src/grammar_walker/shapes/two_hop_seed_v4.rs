//! 2-hop seed→V4 shape (block 2: SelfRefund lead, NetZero tail).
//!
//! **Walk.** The six per-family literals (v2v4/v3v4 ×
//! native-out / native-in / erc20-out) are walked onto the `mechanics`
//! primitives + the single arm assembly below. v2v4 and v3v4 differ only in
//! the lead flash's protocol (V2 vs V3) and in v2v4-native-out's
//! `weth_deposit` (in-callback) standing in for the `self_fund` (plan head);
//! everything else is byte-identical across the pair. AddressTable staging
//! order stays byte-pinned (sentinels → lead pool → pm → c0 → c1 →
//! forward/tok currency) and the per-branch currency ladders are byte-pinned
//! by the goldens.

use alloy::primitives::Address;

use super::super::mechanics;
use super::super::{fits_i128, HopFacts};
use crate::composers::{ComposerInputs, NATIVE_CURRENCY_ADDRESS};
use crate::encoders::{AddressTable, SENTINEL_NATIVE, SENTINEL_SELF, SENTINEL_WETH};
use crate::grammar_ledger::Prot;
use crate::grammar_plan::Plan;

/// The funding posture of a seed→V4 arm — the six family literals
/// (v2v4/v3v4 × native-out / native-in / erc20-out, plus the WETH-tailed
/// native-in shape) collapse into four postures, and every funding/currency
/// consequence is an exhaustive method here instead of independent branch
/// ladders that could drift.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SeedPosture {
    /// V4 output is native ETH; WETH is the lead flash input. A V2 lead
    /// deposits WETH in its callback; a V3 lead self-funds the head instead.
    NativeOut,
    /// V4 input is native ETH; the lead flash borrows the non-WETH entry
    /// token and the callback withdraws WETH from the flash proceeds.
    NativeIn,
    /// V4 output is WETH; the swap's WETH output recovers the head, so no
    /// self-fund is emitted.
    WethOut,
    /// V4 output is a non-WETH ERC-20; the head self-funds the WETH flash
    /// input and the terminal capture recovers it.
    Erc20Out,
}

impl SeedPosture {
    fn classify(
        v4_in: Address,
        v4_out: Address,
        lead_in: Address,
        fwd: Address,
        weth: Address,
    ) -> Option<Self> {
        if v4_out == NATIVE_CURRENCY_ADDRESS {
            if lead_in != weth
                || fwd == NATIVE_CURRENCY_ADDRESS
                || v4_in != fwd
                || v4_in == NATIVE_CURRENCY_ADDRESS
            {
                return None;
            }
            return Some(Self::NativeOut);
        }
        if v4_in == NATIVE_CURRENCY_ADDRESS {
            if lead_in == weth || lead_in == NATIVE_CURRENCY_ADDRESS {
                return None;
            }
            return Some(Self::NativeIn);
        }
        if lead_in != weth || fwd == NATIVE_CURRENCY_ADDRESS || v4_in != fwd {
            return None;
        }
        Some(if v4_out == weth {
            Self::WethOut
        } else {
            Self::Erc20Out
        })
    }

    const fn native_in(self) -> bool {
        matches!(self, Self::NativeIn)
    }

    fn flash_in(self, lead_in: Address, weth: Address) -> Address {
        match self {
            Self::NativeIn => lead_in,
            Self::NativeOut | Self::WethOut | Self::Erc20Out => weth,
        }
    }

    fn extra_addr(self, lead_in: Address, fwd: Address) -> Address {
        if self.native_in() {
            lead_in
        } else {
            fwd
        }
    }

    const fn self_funds_head(self, lead: Prot) -> bool {
        match self {
            Self::NativeOut => matches!(lead, Prot::V3),
            Self::NativeIn | Self::Erc20Out => true,
            Self::WethOut => false,
        }
    }

    const fn deposits_weth_in_callback(self, lead: Prot) -> bool {
        matches!(self, Self::NativeOut) && matches!(lead, Prot::V2)
    }
}

pub(crate) fn derive(
    facts: &[HopFacts],
    inputs: &ComposerInputs<'_>,
) -> Option<(Plan, AddressTable)> {
    let (fa, fb) = (&facts[0], &facts[1]);
    let forward_out = inputs.hop_outputs[0];
    let v4_out_amount = inputs.hop_outputs[1];
    if forward_out == 0 || v4_out_amount == 0 {
        return None;
    }
    if !fits_i128(forward_out) || !fits_i128(v4_out_amount) {
        return None;
    }
    let v4_swap_in = *inputs.consumed_inputs.get(1)?;
    if !fits_i128(v4_swap_in) {
        return None;
    }
    seed_v4_arm(fa, fb, inputs, forward_out, v4_out_amount, v4_swap_in)
}

/// Stage the seed→V4 table in the one byte-pinned order the goldens encode:
/// sentinels → lead pool → PoolManager → V4 pair → forward/token extra.
fn stage_seed_v4_table(
    inputs: &ComposerInputs<'_>,
    fa: &HopFacts,
    fb: &HopFacts,
    extra_addr: Address,
    weth: Address,
) -> Option<(AddressTable, u8, u8, u8)> {
    let mut at = AddressTable::with_sentinels(
        Some(weth),
        Some(inputs.executor_address),
        Some(inputs.pool_manager_address),
    );
    let lead_idx = at.add(fa.pool_address).ok()?;
    let pm_idx = at.add(inputs.pool_manager_address).ok()?;
    at.add(fb.currency0_address).ok()?;
    at.add(fb.currency1_address).ok()?;
    let extra_idx = at.add(extra_addr).ok()?;
    Some((at, lead_idx, pm_idx, extra_idx))
}

fn seed_v4_arm(
    fa: &HopFacts,
    fb: &HopFacts,
    inputs: &ComposerInputs<'_>,
    forward_out: u128,
    v4_out_amount: u128,
    v4_swap_in: u128,
) -> Option<(Plan, AddressTable)> {
    let optimal = inputs.optimal_input;
    let weth = inputs.weth_address;
    let fwd = fa.out_currency;
    let (v4_in, v4_out) = (fb.in_currency, fb.out_currency);

    let posture = SeedPosture::classify(v4_in, v4_out, fa.in_currency, fwd, weth)?;
    let flash_in = posture.flash_in(fa.in_currency, weth);
    let native_in = posture.native_in();
    let extra_addr = posture.extra_addr(fa.in_currency, fwd);

    let (mut at, lead_idx, pm_idx, extra_idx) =
        stage_seed_v4_table(inputs, fa, fb, extra_addr, weth)?;
    let weth_idx = SENTINEL_WETH;

    // V4-unlock inner: the forward-feed prelude (V4Sync + transfer + settle)
    // or the native bridge, then the swap core + take + settle-all.
    let mut inner: Plan = Vec::new();
    if native_in {
        inner.push(mechanics::v4_swap(&mut at, fb, v4_swap_in, v4_out_amount)?);
        inner.push(mechanics::native_transfer(v4_swap_in));
        inner.push(mechanics::v4_settle_delta(
            SENTINEL_NATIVE,
            NATIVE_CURRENCY_ADDRESS,
        ));
    } else {
        inner.push(mechanics::v4_sync(extra_idx, fwd));
        inner.push(mechanics::erc20_transfer(
            extra_idx,
            fwd,
            pm_idx,
            forward_out,
            None,
            None,
        ));
        inner.push(mechanics::v4_settle(fwd, forward_out));
        inner.push(mechanics::v4_swap(&mut at, fb, v4_swap_in, v4_out_amount)?);
    }
    inner.push(mechanics::v4_take_compact(
        &mut at,
        fb,
        SENTINEL_SELF,
        v4_out_amount,
        None,
    )?);
    inner.push(mechanics::v4_settle_all());

    // Seed-flash callback: the WETH head (native-in), the unlock, the
    // v2v4-native-out deposit, and the flash-repayment transfer (the seed's
    // borrowed flash input back to the lead pool).
    let mut callback: Plan = Vec::new();
    if native_in {
        callback.push(mechanics::weth_withdraw(weth_idx, weth, forward_out));
    }
    callback.push(mechanics::v4_unlock(inner, pm_idx));
    if posture.deposits_weth_in_callback(fa.prot) {
        callback.push(mechanics::weth_deposit(weth_idx, weth, v4_out_amount));
    }
    let (repay_tok_idx, repay_tok) = if native_in {
        (extra_idx, fa.in_currency)
    } else {
        (weth_idx, weth)
    };
    callback.push(mechanics::erc20_transfer(
        repay_tok_idx,
        repay_tok,
        lead_idx,
        optimal,
        None,
        Some(fa.pool_address),
    ));

    // Lead flash — the recipient is out_dest-derived (executor → SELF), so
    // the walk passes no explicit routing. The lead pool is already staged by
    // `stage_seed_v4_table`; the staged constructor never re-adds it.
    let flash = if fa.prot == Prot::V3 {
        mechanics::v3_flash_at(fa, lead_idx, forward_out, optimal, false, None, callback)?
    } else {
        mechanics::v2_flash_at(
            &mut at,
            fa,
            lead_idx,
            forward_out,
            flash_in,
            optimal,
            callback,
        )?
    };

    let mut plan: Plan = Vec::new();
    if posture.self_funds_head(fa.prot) {
        plan.push(mechanics::self_fund(flash_in, optimal));
    }
    plan.push(flash);
    Some((plan, at))
}

#[cfg(test)]
mod posture_tests {
    #![expect(clippy::expect_used, reason = "test assertions fail loudly")]

    use super::{Prot, SeedPosture, NATIVE_CURRENCY_ADDRESS};
    use alloy::primitives::{address, Address};

    const WETH: Address = address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
    const TOKEN: Address = address!("A0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");
    const OTHER: Address = address!("2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599");

    #[test]
    fn seed_v4_postures_pin_the_six_family_funding_table() {
        let native_out = SeedPosture::classify(TOKEN, NATIVE_CURRENCY_ADDRESS, WETH, TOKEN, WETH)
            .expect("native-out classifies");
        assert_eq!(native_out, SeedPosture::NativeOut);
        assert!(!native_out.self_funds_head(Prot::V2));
        assert!(native_out.deposits_weth_in_callback(Prot::V2));
        assert!(native_out.self_funds_head(Prot::V3));
        assert!(!native_out.deposits_weth_in_callback(Prot::V3));
        assert!(!native_out.native_in());
        assert_eq!(native_out.flash_in(WETH, WETH), WETH);
        assert_eq!(native_out.extra_addr(WETH, TOKEN), TOKEN);

        let native_in = SeedPosture::classify(NATIVE_CURRENCY_ADDRESS, TOKEN, OTHER, OTHER, WETH)
            .expect("native-in classifies");
        assert_eq!(native_in, SeedPosture::NativeIn);
        assert!(native_in.native_in());
        assert!(native_in.self_funds_head(Prot::V2));
        assert!(native_in.self_funds_head(Prot::V3));
        assert!(!native_in.deposits_weth_in_callback(Prot::V2));
        assert_eq!(native_in.flash_in(OTHER, WETH), OTHER);
        assert_eq!(native_in.extra_addr(OTHER, OTHER), OTHER);

        let weth_out =
            SeedPosture::classify(TOKEN, WETH, WETH, TOKEN, WETH).expect("WETH-tail classifies");
        assert_eq!(weth_out, SeedPosture::WethOut);
        assert!(!weth_out.self_funds_head(Prot::V2));
        assert!(!weth_out.self_funds_head(Prot::V3));
        assert!(!weth_out.deposits_weth_in_callback(Prot::V2));

        let erc20_out =
            SeedPosture::classify(TOKEN, OTHER, WETH, TOKEN, WETH).expect("erc20-out classifies");
        assert_eq!(erc20_out, SeedPosture::Erc20Out);
        assert!(erc20_out.self_funds_head(Prot::V2));
        assert!(erc20_out.self_funds_head(Prot::V3));
        assert!(!erc20_out.deposits_weth_in_callback(Prot::V2));
    }

    #[test]
    fn seed_v4_posture_refuses_discontinuous_currency_ladders() {
        assert_eq!(
            SeedPosture::classify(TOKEN, NATIVE_CURRENCY_ADDRESS, OTHER, TOKEN, WETH),
            None,
            "native-out requires a WETH lead input"
        );
        assert_eq!(
            SeedPosture::classify(NATIVE_CURRENCY_ADDRESS, TOKEN, WETH, TOKEN, WETH),
            None,
            "native-in refuses a WETH lead input"
        );
        assert_eq!(
            SeedPosture::classify(OTHER, TOKEN, WETH, TOKEN, WETH),
            None,
            "erc20-out requires v4_in to match the forward currency"
        );
    }
}

#[cfg(test)]
mod walk_probe {
    #![expect(
        clippy::print_stdout,
        reason = "T1_CAPTURE diagnostic mode for golden-table capture"
    )]
    #![expect(clippy::expect_used, reason = "test assertions fail loudly")]

    use super::super::test_support as tf;
    use crate::grammar_ledger::Prot;
    use degenbot_execution::PathInfo;

    /// The walk region: everything before the first test module, so the probe
    /// cannot count literals inside its own fixture.
    fn walk_source() -> &'static str {
        let src = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/src/grammar_walker/shapes/two_hop_seed_v4.rs"
        ));
        let i = src
            .find("\n#[cfg(test)]")
            .expect("the test-module marker must delimit the walk region");
        let walk = &src[..i];
        assert!(
            walk.contains("fn seed_v4_arm"),
            "the walk region must include the arm assembly"
        );
        assert!(
            !walk.contains("#[cfg(test)]"),
            "the walk region must exclude the test module"
        );
        walk
    }

    /// Honesty invariant: no literal `PlanStep::` sites in the walked arms —
    /// the v2v4/v3v4 families emit through `mechanics` + the shared
    /// capture/bridge helpers, so per-family Plan bodies cannot reappear.
    ///
    /// live-invariant gate (ADR-087 D2): watches the live walked arms of `two_hop_seed_v4.rs`, which must emit through `mechanics::`; not tripwire precedent.
    #[test]
    fn two_hop_seed_v4_arms_use_mechanics_not_planstep_literals() {
        let src = walk_source();
        let count = src.matches("PlanStep::").count();
        assert_eq!(
            count, 0,
            "two_hop_seed_v4.rs still hand-builds {count} PlanStep sites; the walk must express them via mechanics:: + shared capture/bridge helpers"
        );
    }

    /// Per-file byte-identity pin: the exact current streams
    /// for every v2v4/v3v4 family × amount-set × `EncodeOptions` combo. (The
    /// erc6909×batch WETH-terminal decline is lifted on the deployed artifact —
    /// and the flipped cell is pinned by the shape/matrix tests, not this
    /// table.)
    const FAMILIES: &[(&str, &[Prot])] = &[
        ("V2_V4", &[Prot::V2, Prot::V4]),
        ("V3_V4", &[Prot::V3, Prot::V4]),
    ];

    const GOLDEN: &[&str] = &[
        "V2_V4_base_0 923364d759eb212d",
        "V2_V4_base_1 3a1b12cf9f0ec888",
        "V2_V4_base_2 34faecb7315436c5",
        "V2_V4_base_3 3de42bc24146d541",
        "V2_V4_batch_0 923364d759eb212d",
        "V2_V4_batch_1 3a1b12cf9f0ec888",
        "V2_V4_batch_2 34faecb7315436c5",
        "V2_V4_batch_3 3de42bc24146d541",
        "V2_V4_erc6909_0 923364d759eb212d",
        "V2_V4_erc6909_1 3a1b12cf9f0ec888",
        "V2_V4_erc6909_2 34faecb7315436c5",
        "V2_V4_erc6909_3 3de42bc24146d541",
        "V3_V4_base_0 91cede1cd9a55e3f",
        "V3_V4_base_1 e5f550676312ba0e",
        "V3_V4_base_2 14e64c847a39e6db",
        "V3_V4_base_3 8522cd96d6641187",
        "V3_V4_batch_0 91cede1cd9a55e3f",
        "V3_V4_batch_1 e5f550676312ba0e",
        "V3_V4_batch_2 14e64c847a39e6db",
        "V3_V4_batch_3 8522cd96d6641187",
        "V3_V4_erc6909_0 91cede1cd9a55e3f",
        "V3_V4_erc6909_1 e5f550676312ba0e",
        "V3_V4_erc6909_2 14e64c847a39e6db",
        "V3_V4_erc6909_3 8522cd96d6641187",
    ];

    #[test]
    fn two_hop_seed_v4_streams_are_pinned() {
        let mut lines = Vec::new();
        for (fam, combo) in FAMILIES {
            let path = PathInfo::new(tf::build_hops(combo));
            for (label, opt) in tf::opts() {
                for (ci, (optimal, out, consumed)) in tf::configs().iter().enumerate() {
                    lines.push(tf::entry_line(
                        fam,
                        path.clone(),
                        *optimal,
                        &out[..2],
                        &consumed[..2],
                        label,
                        ci,
                        opt,
                    ));
                }
            }
        }
        lines.sort();
        if std::env::var("T1_CAPTURE").is_ok() {
            for l in &lines {
                println!("{l}");
            }
        }
        assert_eq!(
            lines.join("\n"),
            GOLDEN.join("\n"),
            "2-hop seed-V4 streams changed — T1 pin"
        );
    }
}
