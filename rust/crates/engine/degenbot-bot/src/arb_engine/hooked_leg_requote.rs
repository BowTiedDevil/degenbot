//! The hooked-leg black-box re-quote seam (ADR-090 H3).
//!
//! Hop projection admits amount-modifying hooked V4 pools (ADR-090 §1): the
//! search tier ranks them by the standard concentrated-liquidity walk, and
//! [`resolve_hops`](degenbot_substrate::resolve::resolve_hops) unions
//! `Caveats::HOOKED_POOL` onto every path through one. That caveat is the
//! signal this seam consumes: before a finalist is admitted, each hooked leg
//! is priced again — black-box — by executing the chain's own V4 `Quoter` at
//! the solve's anchor (ADR-090 §2, the H1 primitive
//! `degenbot_simulation::V4BlackBoxQuoter`).
//!
//! # Why a seam instead of a call
//!
//! `degenbot-bot` owns the solve pipeline but must not depend on
//! `degenbot-simulation` (the dependency runs the other way: the simulation
//! crate reads `BotState`). So the tier arrives as an installed capability,
//! exactly like [`InlineSimulator`](super::inline_sim::InlineSimulator): the
//! composition root (the `PyO3` shell today) builds the quoter over an
//! anchor-pinned scratch EVM and installs it; a composition root without one
//! simply never re-quotes, and every hooked leg stays approximate.
//!
//! # Search fail-soft, execution fail-closed (ADR-090 §4)
//!
//! An unavailable tier leaves the leg
//! [`Approximate`](HookedLegStage::Approximate): search keeps the white-box
//! figure and the path keeps `Caveats::HOOKED_POOL`. That approximation is
//! not executable. Only an exact, sender-honest quote for every hooked leg
//! admits the candidate to verification and delivery; a chain refusal
//! rejects it outright.
//!
//! # The quote carries the leg's GAS too
//!
//! A re-quote answers with both halves of what a black-box frame measured: the
//! leg's exact output ([`HookedLegQuote::amount_out`]) and the gas that frame
//! burned ([`HookedLegQuote::gas`]) — the `PoolManager` swap AND the hook. The
//! clamp commits the first onto the result's amounts; the admission floor
//! charges the second, because the floor's V4 row is hookless and cannot see
//! the hook at all (`HopGasProfile::Measured`). A refused re-quote carries no
//! gas, so the floor keeps the hookless row and the honest under-prediction.
//!
//! # The leg's re-quote also MEASURES its charge
//!
//! When the leg's pool carries its charge in its HOOK — keyed at the
//! `DYNAMIC_FEE_FLAG` sentinel, or keyed at zero with an amount-modifying hook
//! ([`degenbot_pools::charge_is_hook_carried`]) — the tier's answer carries the
//! charge it measured beside the exact output: the quote's output against a
//! twin frame of the SAME walk with the hook neutered
//! ([`HookedLegQuote::hook_fee`]). [`finalize_hooked_legs_and_clamp`] records
//! that reading under a fresh guard ([`commit_hook_fees`]) into the search
//! tier's per-direction record, so the NEXT cycle's white-box walk ranks the
//! pool at the charge it actually takes instead of at fee 0 — or, when the
//! chain refuses the direction, does not rank it at all. The record is for
//! RANKING; THIS re-quote stays the exactness backstop (ADR-090 §2 unchanged).
//!
//! # The order has ONE home
//!
//! The sequence a hooked candidate's charges and amounts depend on is
//! [`finalize_hooked_legs_and_clamp`]'s body and nowhere else's: read the facts
//! under ONE short core read, DROP that lease, re-quote, record the measured
//! charges, then clamp. Both production entries (the merge-site door and the
//! solve worker's clamp) call it, so "the charges are recorded BEFORE the clamp
//! commits the amounts" is a property of one function rather than a comment
//! every call site restates.
//!
//! The clamp holds up its half of the order by type: it refuses a plan that
//! carries a hook-carried reading without the recording receipt
//! ([`HookedLegPlan::charge_recording_block`]). A call site that re-orders the
//! steps therefore gets a refusal, never a silently stale search tier.
//!
//! # The door is the type, and the type says exactly this much
//!
//! A re-quote is handed exactly one seam-authored value — a [`LegQuoteRequest`]:
//! the anchor to price at and the leg to price, borrowed for the length of the
//! call. There is no state handle in the request to reach the lock with, no
//! accessor that widens it into one, and no constructor outside this module
//! that could put one there (both facts are `compile_fail`-pinned below).
//!
//! The hazard this seam's old prose rule existed for — a re-quote re-entering
//! [`BotState`] while the clamp holds its lease and self-deadlocking — cannot
//! occur at the call site: the finalization door drops its core lease before
//! the re-quote opens ([`finalize_hooked_legs_and_clamp`]), and the tier prices
//! against its own anchor-pinned scratch EVM and the node.
//!
//! What the type system does NOT enforce, stated plainly: an installed tier's
//! own fields are the composition root's, and safe Rust cannot forbid a `dyn`
//! implementation from holding state it was handed at install time. A selfless
//! method is not dyn-compatible (the install is `Arc<dyn HookedLegReQuote>`),
//! and any self-bearing door lets an implementation read its own fields — so
//! the remaining trust sits at the composition root that installs the tier.
//! The seam neither provides nor widens any path to engine state; the rule is
//! enforced where it can be (the request, and the lease) and named where it
//! cannot (the installer's own hands).

use alloy::primitives::{Address, U256};
use degenbot_core::diag;
use degenbot_pools::solve::{MixedPoolRef, SolvePathResult};
use degenbot_pools::{has_amount_modifying_hook, V4PoolKey};
use degenbot_substrate::state_lock::{LockSite, StateLock};
use degenbot_substrate::BotState;

use super::solve_cycle::{clamp_result_with_state, ClampReport};

/// The block a re-quote prices at — the solve's anchor.
///
/// The scratch EVM an implementation builds from this anchor IS the anchor:
/// its layered DB pins the block, and the frame's `number`/`timestamp`/
/// `basefee` come from here. Values are never cached across anchors (ADR-090
/// §3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HookedLegAnchor {
    /// The solve block every pool state in the candidate reflects.
    pub block: u64,
    /// That block's timestamp.
    pub timestamp: u64,
    /// That block's base fee (wei). The quote frame is a call-shaped replay
    /// whose fee cap only has to clear this.
    pub base_fee: u128,
}

impl HookedLegAnchor {
    /// The anchor a cycle's finalist re-quote prices at: the solve block plus
    /// the block env the cycle already carries.
    #[must_use]
    pub fn at(block: u64, metadata: &degenbot_substrate::BlockMetadata) -> Self {
        Self {
            block,
            timestamp: metadata.timestamp,
            // fact-fallback: a pre-London parent carries no base fee, and zero is the fee it charged
            base_fee: u128::from(metadata.base_fee_per_gas.unwrap_or(0)),
        }
    }
}

/// One amount-modifying hooked V4 leg to price black-box.
///
/// Everything the Quoter needs: the `PoolManager` singleton holding the pool,
/// the pool's immutable key (its id is `keccak256(abi.encode(key))`), the
/// direction, and the exact input the clamp committed to this hop.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HookedLeg {
    /// The `PoolManager` singleton holding this pool.
    pub pool_manager: Address,
    /// The pool's immutable key (currencies, fee, tick spacing, hook address).
    pub pool_key: V4PoolKey,
    /// `true` when currency0 is the input.
    pub zero_for_one: bool,
    /// This hop's committed input (wei), in the input currency's units.
    pub amount_in: U256,
    /// The engine's registered pool id — the key the measured charge is
    /// recorded under (the record IS the search tier's fee input for this
    /// pool's directions).
    pub pool_id: u64,
}

/// One black-box re-quote's answer: the leg's exact output plus the gas its
/// quote frame burned.
///
/// Both halves come off the same frame (the deployed V4 `Quoter` over the
/// anchor), so they describe the same execution — the `PoolManager` swap, the
/// pool's tick walk, and the hook's own `beforeSwap`/`afterSwap` work.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HookedLegQuote {
    /// The leg's output amount in the output currency's base units — exact by
    /// construction (the chain's own answer).
    pub amount_out: U256,
    /// The charge this leg takes, when the leg's pool carries its charge in
    /// its hook and the tier could measure it (the quote's output against the
    /// same walk with the hook neutered). `None` — a static-fee or hookless
    /// pool, a twin the frame could not run, or a walk with nothing to take a
    /// ratio against — claims no pool fact.
    pub hook_fee: Option<degenbot_pools::HookFeeReading>,
    /// The gas the quote frame burned (`V4BlackBoxQuote::gas_used`) — the same
    /// quantity `docs/gas-estimation.md` fits the floor's V4 row on, so the
    /// admission floor can charge it IN PLACE OF that row.
    ///
    /// The quoter's `gasEstimate` word is deliberately not this: it scales
    /// with the frame's gas limit and is diagnostic only.
    pub gas: u64,
}

/// One re-quote's request: the anchor to price at and the leg to price — and
/// nothing else.
///
/// This value IS the tier's whole access to the engine. Both fields are private
/// and the sole mint is [`HookedLegPlan::requote`]'s, so a tier cannot build one
/// around a state handle, cannot widen it into a [`BotState`] read, and cannot
/// keep it past the answer: the leg is borrowed from the caller's facts for the
/// length of one call, and there is no door on the request that reaches engine
/// state.
///
/// The violating implementation the seam's rule used to describe — one that
/// reaches for [`BotState`] — has nothing here to reach with, and cannot even
/// author a request to try it on:
///
/// ```compile_fail
/// use degenbot_bot::arb_engine::LegQuoteRequest;
///
/// fn violates(request: &LegQuoteRequest<'_>) {
///     // No accessor widens the request into engine state ...
///     let _: &degenbot_substrate::BotState = request.state();
/// }
/// ```
///
/// ```compile_fail
/// use degenbot_bot::arb_engine::{HookedLeg, HookedLegAnchor, LegQuoteRequest};
///
/// fn violates(anchor: HookedLegAnchor, leg: &HookedLeg) {
///     // ... and the fields are private to the re-quote seam: the request is
///     // minted by the plan, never by the tier.
///     let _ = LegQuoteRequest { anchor, leg };
/// }
/// ```
#[derive(Clone, Copy, Debug)]
pub struct LegQuoteRequest<'a> {
    anchor: HookedLegAnchor,
    leg: &'a HookedLeg,
}

impl<'a> LegQuoteRequest<'a> {
    /// Mint the request for one leg at one anchor. Module-private: the plan's
    /// re-quote loop is the only door, so a request can never be authored
    /// around a value the engine did not hand out.
    fn new(anchor: HookedLegAnchor, leg: &'a HookedLeg) -> Self {
        Self { anchor, leg }
    }

    /// The solve anchor this re-quote prices at.
    #[must_use]
    pub fn anchor(&self) -> HookedLegAnchor {
        self.anchor
    }

    /// The leg to price.
    #[must_use]
    pub fn leg(&self) -> &'a HookedLeg {
        self.leg
    }
}

/// The installed black-box leg quoter (ADR-090 H1's primitive behind the
/// bot's dependency inversion).
///
/// [`HookedLegAnswer::Unavailable`] is the fail-soft answer: no exact figure is
/// available at this anchor, so the leg stays approximate and nothing is
/// recorded.
pub trait HookedLegReQuote: Send + Sync {
    /// The answer for `request` — the exact output and the quote frame's gas
    /// when the chain priced the leg, or the direction's refusal when the chain
    /// refused it.
    ///
    /// The request is the ONLY engine value a tier is handed ([`LegQuoteRequest`]):
    /// the clamp's core lease is dropped before this door opens, and the request
    /// carries no way back to it — a re-quote prices against the tier's own
    /// anchor-pinned scratch EVM and the node.
    ///
    /// [`HookedLegAnswer::Unavailable`] is the "no fact at all" arm: no tier at
    /// this point, a manager the quoter does not hold, a frame that never ran.
    /// It must NOT be reported as [`HookedLegAnswer::Refused`] — a refusal is a
    /// FACT about the pool (recorded, and excluded from search in that
    /// direction), while an unavailable tier says nothing about the pool.
    fn requote_leg(&self, request: LegQuoteRequest<'_>) -> HookedLegAnswer;
}

/// What one re-quote answered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HookedLegAnswer {
    /// The chain priced the leg.
    Exact(HookedLegQuote),
    /// The chain REFUSES this leg in this direction: the quote frame reverted
    /// in the hook or the `PoolManager`. No output exists, so the leg can never
    /// be a hop — the strongest admission fact the tier can learn (44% of the
    /// census's pool-direction walks).
    Refused,
    /// The tier has no answer. No fact about the pool: the leg stays
    /// approximate and nothing is recorded.
    Unavailable,
}

/// How one hooked leg staged at the finalist re-quote.
///
/// The ADR-037 vocabulary in `StagedSwapOutcome` terms: `Exact` is the
/// "computed" arm (a real number), `Approximate` is the "hooked pool" arm
/// (the standard-math figure the caveat already flags).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HookedLegStage {
    /// The chain's own answer at the anchor — exact by construction, with the
    /// quote frame's measured gas riding along.
    Exact(HookedLegQuote),
    /// The chain refused the leg. The current candidate is rejected and the
    /// refusal is recorded so the direction leaves the search tier.
    Refused,
    /// The white-box approximation remains search-only; the candidate is not
    /// executable until every hooked leg has an exact re-quote.
    Approximate,
}

/// The PATH's amount-modifying hooked V4 hops, and the leg each can be priced
/// from.
///
/// EVERY hooked hop of the path is here, including one whose committed input is
/// missing (the pool/committed-input misalignment): such a hop has no leg to
/// price, and dropping it silently would let the plan claim to have priced the
/// path — the inversion that lets a hooked leg the anchor never saw lift the
/// caveat.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HookedLegFacts {
    /// `(hop, leg)` for every hooked hop that can be priced, in path order.
    priced: Vec<(usize, HookedLeg)>,
    /// The hooked hops with no committed input, in path order.
    unpriced: Vec<usize>,
}

impl HookedLegFacts {
    /// `(hop, leg)` for every hooked hop that can be priced, in path order.
    #[must_use]
    pub fn priced(&self) -> &[(usize, HookedLeg)] {
        &self.priced
    }

    /// The hooked hops of the path with no committed input, in path order.
    #[must_use]
    pub fn unpriced(&self) -> &[usize] {
        &self.unpriced
    }

    /// How many hooked hops the PATH carries.
    #[must_use]
    pub fn len(&self) -> usize {
        self.priced.len() + self.unpriced.len()
    }

    /// Whether the path carries no amount-modifying hooked V4 hop at all.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// A priced-leg list IS its facts: the scan's caller drops nothing, so the
/// unpriced set is empty by construction.
impl From<Vec<(usize, HookedLeg)>> for HookedLegFacts {
    fn from(priced: Vec<(usize, HookedLeg)>) -> Self {
        Self {
            priced,
            unpriced: Vec::new(),
        }
    }
}

/// The re-quote verdict for one candidate's hooked legs.
///
/// Empty when the path has no amount-modifying hooked V4 leg — the common
/// case, and the reason a non-hooked candidate pays nothing for this tier.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HookedLegPlan {
    /// `(hop index, stage)` for every hooked leg, in path order.
    stages: Vec<(usize, HookedLegStage)>,
    /// The legs themselves, in the same order — the commit's identity source
    /// (the pool id a measured charge is recorded under, and the pool key whose
    /// charge decides whether the fact applies at all).
    legs: Vec<(usize, HookedLeg)>,
    /// The block this plan's measured charges were RECORDED at, when they were
    /// — the clamp's sequencing input. Only
    /// [`commit_plan_hook_fees`] stamps it, and the clamp refuses a plan that
    /// carries a hook-carried reading without it.
    recorded_at: Option<u64>,
}

impl HookedLegPlan {
    /// The empty plan — no hooked leg to re-quote.
    #[must_use]
    pub const fn empty() -> Self {
        Self {
            stages: Vec::new(),
            legs: Vec::new(),
            recorded_at: None,
        }
    }

    /// Record every leg in `facts` as [`HookedLegStage::Approximate`] — the
    /// fail-soft plan for a call site with no anchor env to quote at.
    #[must_use]
    pub fn approximate(facts: impl Into<HookedLegFacts>) -> Self {
        let facts = facts.into();
        let mut stages: Vec<(usize, HookedLegStage)> = facts
            .unpriced
            .iter()
            .map(|hop| (*hop, HookedLegStage::Approximate))
            .chain(
                facts
                    .priced
                    .iter()
                    .map(|(hop, _leg)| (*hop, HookedLegStage::Approximate)),
            )
            .collect();
        stages.sort_by_key(|(hop, _stage)| *hop);
        Self {
            stages,
            legs: facts.priced,
            recorded_at: None,
        }
    }

    /// Price every leg in `facts` with `tier` at `anchor`.
    ///
    /// `tier: None` (not installed) or an
    /// [`Unavailable`](HookedLegAnswer::Unavailable) answer leaves that leg
    /// [`HookedLegStage::Approximate`]; a chain refusal stages
    /// [`HookedLegStage::Refused`] (no output, but a recordable pool fact).
    #[must_use]
    pub fn requote(
        facts: impl Into<HookedLegFacts>,
        anchor: HookedLegAnchor,
        tier: Option<&dyn HookedLegReQuote>,
    ) -> Self {
        let facts = facts.into();
        let mut stages = Vec::with_capacity(facts.len());
        for (hop, leg) in &facts.priced {
            let request = LegQuoteRequest::new(anchor, leg);
            let stage = match tier.map(|tier| tier.requote_leg(request)) {
                Some(HookedLegAnswer::Exact(exact)) => HookedLegStage::Exact(exact),
                Some(HookedLegAnswer::Refused) => HookedLegStage::Refused,
                Some(HookedLegAnswer::Unavailable) | None => HookedLegStage::Approximate,
            };
            stages.push((*hop, stage));
        }
        // A hooked hop with no committed input keeps the caveat: it is a leg of
        // the PATH the anchor never priced, so it stages approximate and the
        // path is not executable on the remaining legs' word.
        for hop in &facts.unpriced {
            stages.push((*hop, HookedLegStage::Approximate));
        }
        stages.sort_by_key(|(hop, _stage)| *hop);
        Self {
            stages,
            legs: facts.priced,
            recorded_at: None,
        }
    }

    /// The legs the plan re-quoted, in path order.
    #[must_use]
    pub fn legs(&self) -> &[(usize, HookedLeg)] {
        &self.legs
    }

    /// The charge reading staged for `hop`, if any: `Some(reading)` for an
    /// exact quote that carried one and for a refused re-quote; `None` when the
    /// leg was not re-quoted, the tier answered
    /// [`Unavailable`](HookedLegAnswer::Unavailable), or the quote measured no
    /// hook-carried charge. Whether a pool's charge is hook-carried is the
    /// caller's filter ([`commit_hook_fees`], [`Self::requires_charge_commit`]),
    /// not this method's.
    #[must_use]
    pub fn fee_reading(&self, hop: usize) -> Option<degenbot_pools::HookFeeReading> {
        self.stages.iter().find_map(|&(i, stage)| match stage {
            HookedLegStage::Exact(quote) if i == hop => quote.hook_fee,
            HookedLegStage::Refused if i == hop => Some(degenbot_pools::HookFeeReading::Refused),
            _ => None,
        })
    }

    /// Every `(hop, leg, reading)` the plan measured — the commit's facts.
    #[must_use]
    pub fn fee_readings(&self) -> Vec<(usize, &HookedLeg, degenbot_pools::HookFeeReading)> {
        self.legs
            .iter()
            .filter_map(|(hop, leg)| self.fee_reading(*hop).map(|reading| (*hop, leg, reading)))
            .collect()
    }

    /// The exact output staged for `hop`, if that leg was re-quoted.
    #[must_use]
    pub fn exact_out(&self, hop: usize) -> Option<U256> {
        self.stages.iter().find_map(|&(i, stage)| match stage {
            HookedLegStage::Exact(quote) if i == hop => Some(quote.amount_out),
            _ => None,
        })
    }

    /// The measured quote-frame gas staged for `hop` — `None` for a leg that
    /// was not re-quoted (or is not a hooked leg), which is the clamp's and the
    /// floor's "the approximation stands" signal.
    #[must_use]
    pub fn measured_gas(&self, hop: usize) -> Option<u64> {
        self.stages.iter().find_map(|&(i, stage)| match stage {
            HookedLegStage::Exact(quote) if i == hop => Some(quote.gas),
            _ => None,
        })
    }

    /// The stage recorded for `hop` (`None` = not a hooked leg).
    #[must_use]
    pub fn stage(&self, hop: usize) -> Option<HookedLegStage> {
        self.stages
            .iter()
            .find_map(|&(i, stage)| (i == hop).then_some(stage))
    }

    /// Whether the path carries any hooked leg at all.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.stages.is_empty()
    }

    /// How many hooked legs the PATH has — every one the scan found, including
    /// a hop whose committed input was missing (staged approximate).
    #[must_use]
    pub fn hooked_legs(&self) -> usize {
        self.stages.len()
    }

    /// How many of them were re-quoted exact at the anchor.
    #[must_use]
    pub fn exact_legs(&self) -> usize {
        self.stages
            .iter()
            .filter(|(_, stage)| matches!(stage, HookedLegStage::Exact(_)))
            .count()
    }

    /// ADR-090 §4: the caveat lifts off the quote only when EVERY hooked leg the
    /// PATH carries was re-quoted exact at the anchor. One approximate leg (tier
    /// unavailable, a refusal, a hook the frame cannot execute, or a hop whose
    /// committed input was missing) keeps the whole path flagged — the settle
    /// risk of a mixed path is the sum of its legs' trust. The count is the
    /// path's, never the plan's: the plan cannot license a caveat lift over a
    /// hop it never saw.
    #[must_use]
    pub fn lifts_caveat(&self) -> bool {
        !self.stages.is_empty() && self.exact_legs() == self.stages.len()
    }

    /// The block this plan's measured charges were recorded at — the clamp's
    /// sequencing input. `None` is a plan whose charges were measured and never
    /// recorded, which the clamp refuses when
    /// [`Self::requires_charge_commit`] holds.
    #[must_use]
    pub fn charge_recording_block(&self) -> Option<u64> {
        self.recorded_at
    }

    /// Whether this plan carries a reading the search tier MUST be told before
    /// the clamp commits amounts: a leg whose pool carries its charge in its
    /// hook ([`degenbot_pools::charge_is_hook_carried`]) and whose re-quote
    /// measured or refused it. A static-fee or hookless leg needs no record —
    /// its key IS its charge — so a plan of those legs clamps without one.
    #[must_use]
    pub fn requires_charge_commit(&self) -> bool {
        self.legs.iter().any(|(hop, leg)| {
            degenbot_pools::charge_is_hook_carried(&leg.pool_key)
                && self.fee_reading(*hop).is_some()
        })
    }

    /// Stamp the receipt: this plan's charges are in the record at `at_block`.
    /// Module-private — [`commit_plan_hook_fees`] is the only thing that
    /// recorded them, so it is the only thing that can say so.
    #[must_use]
    fn recorded(mut self, at_block: u64) -> Self {
        self.recorded_at = Some(at_block);
        self
    }
}

/// The amount-modifying hooked V4 legs of one candidate, with the input each
/// hop was committed to ("the facts", read under the caller's short core
/// guard).
///
/// Split from [`HookedLegPlan::requote`] because the re-quote itself makes
/// provider calls: the caller drops the state guard between the two so no
/// RPC ever rides a `BotState` read lock.
#[must_use]
pub fn hooked_leg_facts(
    core: &BotState,
    pools: &[MixedPoolRef],
    consumed_inputs: &[U256],
) -> HookedLegFacts {
    let mut facts = HookedLegFacts::default();
    for (hop, pool_ref) in pools.iter().enumerate() {
        if pool_ref.hop_type != degenbot_pools::solve::HopType::V4 {
            continue;
        }
        let Some(identity) = core.pool_slice::<degenbot_pools::V4PoolIdentity>(pool_ref.pool_key)
        else {
            // The hop IS the path's; only its identity is missing from the
            // registry, so whether it carries an amount-modifying hook cannot
            // be read. It can never be proven exact, and dropping it here would
            // leave a plan whose every surviving leg is exact — the identical
            // inversion the missing-input arm above refuses.
            facts.unpriced.push(hop);
            continue;
        };
        if !has_amount_modifying_hook(identity.pool_key.hooks) {
            continue;
        }
        let Some(&amount_in) = consumed_inputs.get(hop) else {
            // The hop IS the path's; only its committed input is missing (the
            // pool/committed-input misalignment). Dropping it here would leave
            // a plan whose every surviving leg is exact, so the caveat would
            // lift over a hooked leg the anchor never priced.
            facts.unpriced.push(hop);
            continue;
        };
        facts.priced.push((
            hop,
            HookedLeg {
                pool_manager: identity.pool_manager,
                pool_key: identity.pool_key.clone(),
                zero_for_one: pool_ref.zero_for_one,
                amount_in,
                pool_id: pool_ref.pool_key,
            },
        ));
    }
    facts
}

/// Commit every charge the plan measured into the search tier's
/// per-direction record, stamped with the anchor block it was measured at.
///
/// Returns how many pools' records the write changed. A leg whose pool carries
/// its charge in its KEY (a static fee, hookless or not) records nothing: the
/// record governs only [`degenbot_pools::charge_is_hook_carried`] pools, so a
/// re-quote of every other leg touches no state and takes no write guard.
pub fn commit_hook_fees(core: &mut BotState, plan: &HookedLegPlan, at_block: u64) -> usize {
    let mut written = 0;
    for (_hop, leg, reading) in plan.fee_readings() {
        if !degenbot_pools::charge_is_hook_carried(&leg.pool_key) {
            continue;
        }
        if core.record_hook_fee(leg.pool_id, leg.zero_for_one, reading, at_block) {
            written += 1;
            diag!(
                domain = solver,
                pool_id = leg.pool_id,
                zero_for_one = leg.zero_for_one,
                ?reading,
                block_number = at_block,
                "hook-carried charge recorded — the search tier ranks this direction at it"
            );
        }
    }
    written
}

/// The charge commit: record every measured charge the plan carries, then hand
/// the SAME plan back carrying the receipt that it happened.
///
/// Takes the plan BY VALUE on purpose — the value a caller clamps with is the
/// value this door returned, so "recorded, then clamped" is the only order the
/// borrow checker lets a call site express, and the clamp refuses a plan whose
/// hook-carried reading has no receipt.
///
/// The re-quote runs with the read guard DROPPED (the tier prices against its
/// own scratch EVM), so this is a fresh write acquisition after it — never a
/// re-entrant one — and a plan with no charge-carrying reading (the common case)
/// takes no write at all.
pub fn commit_plan_hook_fees(
    core: &std::sync::Arc<StateLock<BotState>>,
    plan: HookedLegPlan,
    at_block: u64,
) -> HookedLegPlan {
    if !plan.fee_readings().is_empty() {
        let mut guard = core.write_at(LockSite::Solver);
        commit_hook_fees(&mut guard, &plan, at_block);
    }
    plan.recorded(at_block)
}

/// How the finalization door prices a candidate's legs: at the solve's anchor
/// through the installed tier, or with no anchor env at all.
#[derive(Clone, Copy)]
pub(crate) enum HookedLegStance<'a> {
    /// Price at this anchor. `None` is "no tier installed": every leg stages
    /// approximate and nothing is recorded.
    AtAnchor(HookedLegAnchor, Option<&'a dyn HookedLegReQuote>),
    /// No anchor env (a cold start with no block metadata): stage approximate
    /// and record nothing — an honest quote needs the block it prices at.
    NoAnchor,
}

impl HookedLegStance<'_> {
    /// The plan this stance stages from `facts`.
    #[must_use]
    pub(crate) fn price(self, facts: HookedLegFacts) -> HookedLegPlan {
        match self {
            Self::AtAnchor(anchor, tier) => HookedLegPlan::requote(facts, anchor, tier),
            Self::NoAnchor => HookedLegPlan::approximate(facts),
        }
    }

    /// The block a measured charge is stamped at, or `None` when the stance has
    /// no anchor to record at.
    #[must_use]
    pub(crate) fn block(self) -> Option<u64> {
        match self {
            Self::AtAnchor(anchor, _) => Some(anchor.block),
            Self::NoAnchor => None,
        }
    }
}

/// THE hooked-leg finalization door — the ONE owner of the order a hooked
/// candidate's charges and amounts depend on.
///
/// The body IS the protocol, in this order:
///
/// 1. read the path's hooked-leg facts under ONE short core read;
/// 2. DROP that lease — the re-quote makes provider calls at the anchor, and no
///    `BotState` lease may ride them (the one-door rule);
/// 3. re-quote every leg through the installed tier;
/// 4. record the measured charges at the anchor block and take the plan's
///    recording receipt;
/// 5. re-acquire the core read and clamp, handing the clamp the receipted plan.
///
/// Both production entries call it — the merge-site door
/// ([`super::solve_cycle::SolveCycle::clamp_concentrated_liquidity_hop_capacity`])
/// and the solve worker's clamp ([`super::lane_walk::clamp_result_in_worker`]) —
/// so a third call site cannot clamp first and record later: it would have to
/// re-implement this body, and the clamp refuses a plan with no receipt.
///
/// `None` is the clamp's refusal (a structural misalignment, an unpriceable
/// hooked leg, or a charge measured but never recorded): the candidate has no
/// executable figures, so nothing merges and the delivery window expires it.
pub(crate) fn finalize_hooked_legs_and_clamp(
    core: &std::sync::Arc<StateLock<BotState>>,
    path_id: u64,
    pools: &[MixedPoolRef],
    margin: U256,
    stance: HookedLegStance<'_>,
    result: SolvePathResult,
) -> Option<ClampReport> {
    let plan = {
        let guard = core.read_at(LockSite::Solver);
        let facts = hooked_leg_facts(&guard, pools, &result.consumed_inputs);
        drop(guard);
        stance.price(facts)
    };
    // The charges are recorded BEFORE the clamp commits the amounts: the plan
    // comes back receipted, and the clamp refuses a charge-carrying plan without
    // that receipt.
    let plan = match stance.block() {
        Some(block) => commit_plan_hook_fees(core, plan, block),
        None => plan,
    };
    let guard = core.read_at(LockSite::Solver);
    clamp_result_with_state(&guard, path_id, pools, margin, &plan, result)
}

#[cfg(test)]
#[expect(clippy::expect_used)] // tests assert the plan/refusal invariants
mod tests {
    use super::*;
    use alloy::primitives::address;

    fn anchor() -> HookedLegAnchor {
        HookedLegAnchor {
            block: 26_320_000,
            timestamp: 1_700_000_000,
            base_fee: 7,
        }
    }

    fn leg(amount_in: u64) -> HookedLeg {
        HookedLeg {
            pool_manager: address!("000000000004444c5dc75cB358380D2e3dE08A90"),
            pool_key: V4PoolKey {
                currency0: address!("A0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48"),
                currency1: address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2"),
                fee: 3_000,
                tick_spacing: 60,
                hooks: address!("322dcEc4958C14e021A9F1cD49DF11b9457968cC"),
            },
            zero_for_one: true,
            amount_in: U256::from(amount_in),
            pool_id: 7,
        }
    }

    /// A tier that answers `amount_in + 7` — a figure the white-box walk
    /// cannot produce, so the arm is visible.
    struct StubTier {
        answer: bool,
        calls: std::sync::atomic::AtomicUsize,
    }

    const STUB_GAS: u64 = 184_500;

    impl HookedLegReQuote for StubTier {
        fn requote_leg(&self, request: LegQuoteRequest<'_>) -> HookedLegAnswer {
            self.calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if self.answer {
                HookedLegAnswer::Exact(HookedLegQuote {
                    amount_out: request.leg().amount_in + U256::from(7u64),
                    gas: STUB_GAS,
                    // The leg's pool carries its charge in its KEY (fee 3,000),
                    // so the tier measures no hook-carried charge.
                    hook_fee: None,
                })
            } else {
                HookedLegAnswer::Unavailable
            }
        }
    }

    /// The re-quote door hands the tier ONE borrowed request and nothing else —
    /// the seam's whole engine surface. A tier that wanted the clamp's
    /// `BotState` lease has nothing in the request to reach it with. This
    /// coercion pins this implementation's exact signature; the no-state
    /// seam-wide pin is the `compile_fail` doctests on `LegQuoteRequest`.
    #[test]
    fn the_requote_door_hands_the_tier_one_read_only_request() {
        struct WindowTier;
        impl HookedLegReQuote for WindowTier {
            fn requote_leg(&self, request: LegQuoteRequest<'_>) -> HookedLegAnswer {
                let anchor: HookedLegAnchor = request.anchor();
                let leg: &HookedLeg = request.leg();
                HookedLegAnswer::Exact(HookedLegQuote {
                    amount_out: leg.amount_in + U256::from(anchor.base_fee),
                    gas: STUB_GAS,
                    hook_fee: None,
                })
            }
        }
        // The type fact, enforced by rustc: this coercion names the door.
        let door: for<'a> fn(&WindowTier, LegQuoteRequest<'a>) -> HookedLegAnswer =
            WindowTier::requote_leg;
        let priced = leg(10);
        assert_eq!(
            door(&WindowTier, LegQuoteRequest::new(anchor(), &priced)),
            HookedLegAnswer::Exact(HookedLegQuote {
                amount_out: U256::from(17u64),
                gas: STUB_GAS,
                hook_fee: None,
            }),
            "the request is the tier's whole access to the engine"
        );
    }

    /// TIER PRESENT: the leg stages Exact with the black-box figure.
    #[test]
    fn a_present_tier_stages_the_exact_figure() {
        let tier = StubTier {
            answer: true,
            calls: std::sync::atomic::AtomicUsize::new(0),
        };
        let plan = HookedLegPlan::requote(vec![(1, leg(1_000))], anchor(), Some(&tier));
        assert_eq!(
            plan.stage(1),
            Some(HookedLegStage::Exact(HookedLegQuote {
                amount_out: U256::from(1_007u64),
                gas: STUB_GAS,
                hook_fee: None,
            }))
        );
        assert_eq!(plan.exact_out(1), Some(U256::from(1_007u64)));
        assert_eq!(
            plan.measured_gas(1),
            Some(STUB_GAS),
            "the quote frame's gas rides the staged figure"
        );
        assert_eq!(
            plan.measured_gas(0),
            None,
            "a hop that is not a hooked leg carries no measured gas"
        );
        assert_eq!(plan.hooked_legs(), 1);
        assert_eq!(plan.exact_legs(), 1);
        assert!(plan.lifts_caveat(), "every hooked leg was priced exact");
        assert_eq!(tier.calls.load(std::sync::atomic::Ordering::Relaxed), 1);
    }

    /// TIER ABSENT: the leg stages Approximate and the caveat stays. No gas is
    /// claimed either — the floor has nothing measured to charge.
    #[test]
    fn an_absent_tier_leaves_the_leg_approximate() {
        let plan = HookedLegPlan::requote(vec![(0, leg(1_000))], anchor(), None);
        assert_eq!(plan.stage(0), Some(HookedLegStage::Approximate));
        assert_eq!(plan.exact_out(0), None);
        assert_eq!(plan.measured_gas(0), None);
        assert!(!plan.lifts_caveat(), "an approximate leg keeps the caveat");
    }

    /// A REFUSING tier (no scratch / foreign manager / halted frame) is
    /// fail-soft: Approximate, never an error.
    #[test]
    fn a_refusing_tier_leaves_the_leg_approximate() {
        let tier = StubTier {
            answer: false,
            calls: std::sync::atomic::AtomicUsize::new(0),
        };
        let plan = HookedLegPlan::requote(vec![(0, leg(9)), (2, leg(11))], anchor(), Some(&tier));
        assert_eq!(plan.stage(0), Some(HookedLegStage::Approximate));
        assert_eq!(plan.stage(2), Some(HookedLegStage::Approximate));
        assert_eq!(plan.measured_gas(0), None, "a refusal claims no gas");
        assert_eq!(plan.measured_gas(2), None);
        assert_eq!(plan.hooked_legs(), 2);
        assert_eq!(plan.exact_legs(), 0);
        assert!(!plan.lifts_caveat());
        assert_eq!(tier.calls.load(std::sync::atomic::Ordering::Relaxed), 2);
    }

    /// A mixed plan (one exact, one approximate) keeps the caveat: the quote
    /// is only exact when every hooked leg was priced at the anchor.
    #[test]
    fn a_mixed_plan_keeps_the_caveat() {
        struct OneShot {
            seen: std::sync::atomic::AtomicUsize,
        }
        impl HookedLegReQuote for OneShot {
            fn requote_leg(&self, request: LegQuoteRequest<'_>) -> HookedLegAnswer {
                let n = self.seen.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if n == 0 {
                    HookedLegAnswer::Exact(HookedLegQuote {
                        amount_out: request.leg().amount_in,
                        gas: STUB_GAS,
                        hook_fee: None,
                    })
                } else {
                    HookedLegAnswer::Unavailable
                }
            }
        }
        let tier = OneShot {
            seen: std::sync::atomic::AtomicUsize::new(0),
        };
        let plan = HookedLegPlan::requote(vec![(0, leg(5)), (1, leg(6))], anchor(), Some(&tier));
        assert_eq!(plan.exact_legs(), 1);
        assert!(!plan.lifts_caveat());
        assert_eq!(plan.measured_gas(0), Some(STUB_GAS), "the exact leg");
        assert_eq!(plan.measured_gas(1), None, "the refused leg");
    }

    /// The scan records EVERY hooked hop of the path: a hop whose committed
    /// input or identity is missing is UNPRICED, not dropped — a dropped hop
    /// would leave a plan whose surviving legs are all exact, and the caveat
    /// would lift over a hooked leg the anchor never priced.
    #[test]
    fn a_hooked_hop_without_a_committed_input_is_recorded_not_dropped() {
        use ::degenbot_pools::solve::{HopType, MixedPoolRef};
        use degenbot_pools::{PoolTickCoverage, RegisterV4PoolParams, V4PoolKey};
        use degenbot_substrate::BotState;

        let mut hooks = [0u8; 20];
        hooks[19] = 0x80;
        let mut core = BotState::new();
        let v4_id = core
            .register_v4_pool(&RegisterV4PoolParams {
                pool_manager: address!("000000000004444c5dc75cB358380D2e3dE08A90"),
                pool_id: [0xabu8; 32],
                pool_key: V4PoolKey {
                    currency0: address!("A0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48"),
                    currency1: address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2"),
                    fee: 3_000,
                    tick_spacing: 60,
                    hooks: Address::new(hooks),
                },
                state_view: Address::ZERO,
                protocol_fee: 0,
                sqrt_price_x96: U256::from(1u128) << 96,
                liquidity: 1_000_000,
                tick: 0,
                tick_data: hashbrown::HashMap::new(),
                update_block: 0,
                tick_data_block: None,
                coverage: PoolTickCoverage::Tracked,
                fetcher: None,
                known_bitmap_words: Vec::new(),
            })
            .expect("test setup: hooked V4 registration");
        let pools = [MixedPoolRef {
            hop_type: HopType::V4,
            pool_key: v4_id,
            zero_for_one: true,
        }];

        let priced = hooked_leg_facts(&core, &pools, &[U256::from(1_000u64)]);
        assert_eq!(priced.len(), 1);
        assert_eq!(priced.priced().len(), 1, "the hop priced");
        assert_eq!(priced.unpriced(), &[] as &[usize], "every hop priced");

        // The misaligned case: the hop is the path's, its committed input is
        // missing.
        let dropped = hooked_leg_facts(&core, &pools, &[]);
        assert_eq!(dropped.len(), 1, "the hop is still a hop of the path");
        assert!(dropped.priced().is_empty(), "nothing to price");
        assert_eq!(dropped.unpriced(), &[0], "the dropped hop is recorded");
    }

    /// An identity-missing hooked hop refuses exactly like a missing input: on a
    /// MIXED path (one exact leg, one hop with no registry identity) the caveat
    /// stays and the clamp refuses — the surviving exact leg never lifts it.
    #[test]
    fn an_identity_missing_hooked_hop_keeps_the_caveat_and_refuses_the_candidate() {
        use ::degenbot_pools::solve::{HopGasProfile, HopType, MixedPoolRef, SolvePathResult};
        use degenbot_pools::{Caveats, PoolTickCoverage, RegisterV4PoolParams, V4PoolKey};
        use degenbot_substrate::BotState;

        let mut hooks = [0u8; 20];
        hooks[19] = 0x80;
        let mut core = BotState::new();
        let v4_id = core
            .register_v4_pool(&RegisterV4PoolParams {
                pool_manager: address!("000000000004444c5dc75cB358380D2e3dE08A90"),
                pool_id: [0xabu8; 32],
                pool_key: V4PoolKey {
                    currency0: address!("A0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48"),
                    currency1: address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2"),
                    fee: 3_000,
                    tick_spacing: 60,
                    hooks: Address::new(hooks),
                },
                state_view: Address::ZERO,
                protocol_fee: 0,
                sqrt_price_x96: U256::from(1u128) << 96,
                liquidity: 1_000_000,
                tick: 0,
                tick_data: hashbrown::HashMap::new(),
                update_block: 0,
                tick_data_block: None,
                coverage: PoolTickCoverage::Tracked,
                fetcher: None,
                known_bitmap_words: Vec::new(),
            })
            .expect("test setup: hooked V4 registration");
        // Hop 0 is the registered hooked pool; hop 1 is a V4 hop whose identity
        // the registry does not hold.
        let pools = [
            MixedPoolRef {
                hop_type: HopType::V4,
                pool_key: v4_id,
                zero_for_one: true,
            },
            MixedPoolRef {
                hop_type: HopType::V4,
                pool_key: u64::MAX,
                zero_for_one: true,
            },
        ];

        let facts = hooked_leg_facts(&core, &pools, &[U256::from(1_000u64), U256::from(500u64)]);
        assert_eq!(facts.len(), 2, "both hops of the path are counted");
        assert_eq!(facts.priced().len(), 1, "the registered hop priced");
        assert_eq!(
            facts.unpriced(),
            &[1],
            "the identity-missing hop is recorded, not dropped"
        );

        let tier = StubTier {
            answer: true,
            calls: std::sync::atomic::AtomicUsize::new(0),
        };
        let plan = HookedLegPlan::requote(facts, anchor(), Some(&tier));
        assert_eq!(plan.hooked_legs(), 2, "both hops of the path are counted");
        assert_eq!(plan.exact_legs(), 1, "only the priced hop answered exact");
        assert!(
            !plan.lifts_caveat(),
            "the identity-missing hop keeps the caveat"
        );

        let caveated = SolvePathResult {
            optimal_input: U256::from(1_000u64),
            profit: U256::from(10u64),
            hop_outputs: vec![U256::ONE, U256::ONE],
            consumed_inputs: vec![U256::from(1_000u64), U256::from(500u64)],
            caveats: Caveats::HOOKED_POOL,
            gas_hops: vec![
                HopGasProfile::V4 { census: None },
                HopGasProfile::V4 { census: None },
            ],
            ..Default::default()
        };
        assert!(
            crate::arb_engine::solve_cycle::clamp_result_with_state(
                &core,
                7,
                &pools,
                U256::from(1u64),
                &plan,
                caveated,
            )
            .is_none(),
            "the identity-missing hop refuses the candidate"
        );
    }

    /// One priced and one DROPPED hooked leg: the caveat stays (the plan counts
    /// the path's hops) and the clamp REFUSES the candidate — the inversion the
    /// hooked-leg refusal arm exists to prevent.
    #[test]
    fn a_dropped_hooked_hop_keeps_the_caveat_and_refuses_the_candidate() {
        use ::degenbot_pools::solve::{HopGasProfile, HopType, MixedPoolRef, SolvePathResult};
        use degenbot_pools::Caveats;
        use degenbot_substrate::BotState;

        let tier = StubTier {
            answer: true,
            calls: std::sync::atomic::AtomicUsize::new(0),
        };
        let facts = HookedLegFacts {
            priced: vec![(0, leg(1_000))],
            unpriced: vec![1],
        };
        let plan = HookedLegPlan::requote(facts, anchor(), Some(&tier));
        assert_eq!(plan.hooked_legs(), 2, "both hops of the path are counted");
        assert_eq!(plan.exact_legs(), 1, "only the priced hop answered exact");
        assert!(
            !plan.lifts_caveat(),
            "the dropped hop keeps the caveat: the plan cannot license a lift over a hop it never priced"
        );
        assert_eq!(
            plan.stage(1),
            Some(HookedLegStage::Approximate),
            "the dropped hop stages approximate"
        );

        // The clamp arm refuses on that same plan: no report, so nothing merges.
        let pools = [
            MixedPoolRef {
                hop_type: HopType::V4,
                pool_key: 1,
                zero_for_one: true,
            },
            MixedPoolRef {
                hop_type: HopType::V4,
                pool_key: 2,
                zero_for_one: true,
            },
        ];
        let caveated = SolvePathResult {
            optimal_input: U256::from(1_000u64),
            profit: U256::from(10u64),
            hop_outputs: vec![U256::ONE, U256::ONE],
            consumed_inputs: vec![U256::from(1_000u64), U256::from(500u64)],
            caveats: Caveats::HOOKED_POOL,
            gas_hops: vec![
                HopGasProfile::V4 { census: None },
                HopGasProfile::V4 { census: None },
            ],
            ..Default::default()
        };
        assert!(
            crate::arb_engine::solve_cycle::clamp_result_with_state(
                &BotState::new(),
                7,
                &pools,
                U256::from(1u64),
                &plan,
                caveated,
            )
            .is_none(),
            "a hooked leg the anchor never priced refuses the candidate"
        );
    }

    /// A candidate carrying BOTH defects (the caveat up, the lengths
    /// misaligned) counts its refusal: the misalignment arm is checked before
    /// the caveat arm precisely so a structural refusal can never slip past the
    /// counter.
    #[test]
    fn a_misaligned_caveated_candidate_counts_its_refusal() {
        use ::degenbot_pools::solve::{HopType, MixedPoolRef, SolvePathResult};
        use degenbot_pools::Caveats;
        use degenbot_substrate::BotState;

        let _ = crate::census::test_probe::take();
        let pools = [MixedPoolRef {
            hop_type: HopType::V4,
            pool_key: 1,
            zero_for_one: true,
        }];
        let plan = HookedLegPlan::approximate(HookedLegFacts {
            priced: Vec::new(),
            unpriced: vec![0],
        });
        assert!(!plan.lifts_caveat(), "the unpriced hop holds the caveat");

        let caveated = SolvePathResult {
            optimal_input: U256::from(1_000u64),
            profit: U256::from(10u64),
            hop_outputs: vec![U256::ONE, U256::ONE],
            consumed_inputs: vec![U256::from(1_000u64), U256::from(500u64)],
            caveats: Caveats::HOOKED_POOL,
            ..Default::default()
        };
        assert!(
            crate::arb_engine::solve_cycle::clamp_result_with_state(
                &BotState::new(),
                7,
                &pools,
                U256::from(1u64),
                &plan,
                caveated,
            )
            .is_none(),
            "one pool against two committed inputs refuses"
        );
        let counted = crate::census::test_probe::take()
            .into_iter()
            .filter(|event| matches!(event, crate::census::CensusEvent::SolverClampMisaligned))
            .count();
        assert_eq!(
            counted, 1,
            "every misalignment refusal increments the counter, caveat or not"
        );
    }

    /// An empty plan never lifts the caveat and answers nothing.
    #[test]
    fn the_empty_plan_is_inert() {
        let plan = HookedLegPlan::empty();
        assert!(plan.is_empty());
        assert_eq!(plan.hooked_legs(), 0);
        assert!(!plan.lifts_caveat());
        assert_eq!(plan.exact_out(0), None);
        assert_eq!(plan.measured_gas(0), None);
    }

    /// THE DOOR, end to end: one call reads the facts, drops the lease,
    /// re-quotes, records the measured charge at the anchor, and clamps the
    /// amounts the tier answered — with the record already in the search tier's
    /// per-direction slot when the amounts are committed.
    #[test]
    fn the_finalization_door_records_the_charge_before_it_clamps() {
        use crate::arb_engine::ArbitrageEngine;
        use ::degenbot_pools::solve::{HopGasProfile, HopType, MixedPoolRef, SolvePathResult};
        use degenbot_pools::{
            Caveats, HookFeeReading, HookFeeRecord, PoolTickCoverage, RegisterV4PoolParams,
        };

        const MEASURED_PIPS: i32 = 14_922;
        const MEASURED_GAS: u64 = 213_000;

        struct Measuring;
        impl HookedLegReQuote for Measuring {
            fn requote_leg(&self, request: LegQuoteRequest<'_>) -> HookedLegAnswer {
                HookedLegAnswer::Exact(HookedLegQuote {
                    amount_out: request.leg().amount_in + U256::from(7u64),
                    gas: MEASURED_GAS,
                    hook_fee: Some(HookFeeReading::Measured {
                        pips: MEASURED_PIPS,
                    }),
                })
            }
        }

        // The census's population shape: fee 0 with an amount-modifying hook.
        let mut hooks = [0u8; 20];
        hooks[19] = 0x80;
        let engine = ArbitrageEngine::new();
        let pool_id = engine
            .register_v4_pool(&RegisterV4PoolParams {
                pool_manager: address!("000000000004444c5dc75cB358380D2e3dE08A90"),
                pool_id: [0xabu8; 32],
                pool_key: V4PoolKey {
                    currency0: address!("A0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48"),
                    currency1: address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2"),
                    fee: 0,
                    tick_spacing: 60,
                    hooks: Address::new(hooks),
                },
                sqrt_price_x96: U256::from(1u128) << 96,
                liquidity: 1_000_000,
                tick: 0,
                coverage: PoolTickCoverage::Tracked,
                state_view: alloy::primitives::Address::ZERO,
                protocol_fee: 0,
                tick_data: hashbrown::HashMap::new(),
                update_block: 0,
                tick_data_block: None,
                fetcher: None,
                known_bitmap_words: Vec::new(),
            })
            .expect("test setup: hooked V4 registration");
        let pools = [MixedPoolRef {
            hop_type: HopType::V4,
            pool_key: pool_id,
            zero_for_one: true,
        }];
        let committed_input = U256::from(1_000u64);
        let result = SolvePathResult {
            optimal_input: committed_input,
            profit: U256::from(10u64),
            hop_outputs: vec![committed_input],
            consumed_inputs: vec![committed_input],
            caveats: Caveats::HOOKED_POOL,
            gas_hops: vec![HopGasProfile::V4 { census: None }],
            ..Default::default()
        };
        let anchor = HookedLegAnchor::at(100, &degenbot_substrate::BlockMetadata::default());

        let report = finalize_hooked_legs_and_clamp(
            engine.core(),
            0,
            &pools,
            U256::from(1u64),
            HookedLegStance::AtAnchor(anchor, Some(&Measuring)),
            result,
        )
        .expect("the door commits a leg the tier priced exact");
        assert_eq!(
            report.result.hop_outputs[0],
            committed_input + U256::from(7u64),
            "the clamp committed the exact re-quote's figure"
        );
        assert!(
            !report.result.caveats.contains(Caveats::HOOKED_POOL),
            "every hooked leg was priced exact at the anchor"
        );
        assert_eq!(
            engine
                .core()
                .read_at(LockSite::Solver)
                .recorded_hook_fee(pool_id, true),
            Some(HookFeeRecord::Measured {
                pips: MEASURED_PIPS,
                at_block: anchor.block,
            }),
            "the measured charge reached the search tier's record at the anchor — \
             the amounts were committed after it"
        );
    }
}
