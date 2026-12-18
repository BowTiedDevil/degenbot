//! The path-composition policy, as data — the ONE evaluator of the rule set.
//!
//! Hop-count bounds, the touched-token denylist/allowlist, the duplicate-pool
//! guard, and the liquidity floor are evaluated here and nowhere else. A
//! driver adapts its own inputs into a [`PathCompositionView`] and asks
//! [`CrawlPathPolicy::evaluate`]: the Python `PathPolicy` crosses the FFI
//! (`degenbot._ffi.PathCompositionView`), and a Rust composition gate builds
//! the same view from its own hop facts.
//!
//! Rule order — hop-count (min then max), the touched-token denylist/allowlist,
//! the duplicate-pool guard, then the liquidity floor — is part of the
//! contract: the FIRST violation is the verdict, so callers classify refusals
//! by variant.

use std::collections::BTreeSet;

use alloy::primitives::{Address, U256};
#[cfg(test)]
use degenbot_core::fee::fee_ratio;
use degenbot_pools::{PoolEntry, RegisteredPoolFamily};
use degenbot_substrate::{BotState, PoolLookup};

/// The declarative path-composition policy: `PathPolicy` as a value.
///
/// Every rule is opt-in; [`CrawlPathPolicy::default`] admits every path (the
/// Python `NoOpPathPredicate`, or an all-default `PathPolicy`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CrawlPathPolicy {
    /// Hop-count bounds: min first, then max (`PathPolicy.min_hops` /
    /// `max_hops`).
    pub hop_bounds: HopBounds,
    /// Touched-token denylist / allowlist (`PathPolicy.disallowed_tokens` /
    /// `allowed_tokens`).
    pub tokens: TokenFilter,
    /// Whether a repeated pool identity refuses the path
    /// (`PathPolicy.reject_duplicate_pools`).
    pub duplicate_pools: DuplicatePoolPolicy,
    /// `None` = the floor is off. When configured, every hop carries a
    /// typed [`LiquidityReading`]: a missing reading refuses the path rather
    /// than silently disabling the gate.
    pub liquidity_floor: Option<LiquidityFloor>,
}

/// The hop-count window, inclusive at both ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HopBounds {
    /// Python `PathPolicy.min_hops`, default 1.
    pub min: usize,
    /// Python `PathPolicy.max_hops`, default `sys.maxsize` — `None` is the
    /// same answer without the sentinel.
    pub max: Option<usize>,
}

impl Default for HopBounds {
    fn default() -> Self {
        Self { min: 1, max: None }
    }
}

/// The touched-token filter. Membership is by canonical [`Address`], so a
/// caller may spell a token in any case.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TokenFilter {
    /// Refused outright (`PathPolicy.disallowed_tokens`).
    pub deny: BTreeSet<Address>,
    /// When present, a touched token outside it is refused
    /// (`PathPolicy.allowed_tokens`).
    pub allow: Option<BTreeSet<Address>>,
}

/// Whether a pool identity may repeat in one path.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum DuplicatePoolPolicy {
    /// Python `PathPolicy.reject_duplicate_pools = True` (the default).
    #[default]
    Reject,
    /// Python `reject_duplicate_pools = False`.
    Allow,
}

/// Which registered-state liquidity proxy fills a hop's floor reading.
///
/// A view built from registered state names one of these. A driver supplying
/// its own readings names none: Python's `PathPolicy.liquidity_of` is a
/// caller's callable, so its answer crosses as the hop's reading.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LiquidityProxy {
    /// V2/Aerodrome: `reserve0 + reserve1` (the shape
    /// `test_policy_liquidity_gate_rejects_below_minimum` uses).
    ReserveSum,
    /// V3/V4: active `liquidity`.
    ActiveLiquidity,
}

/// One hop's liquidity reading under the configured floor proxy.
///
/// The three arms distinguish "the proxy answered" from "the proxy does not
/// apply to this family" and "a reading was required but none exists" — the
/// distinction `Option<U256>` conflated, letting a missing reading silently
/// disable a configured floor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LiquidityReading {
    /// The configured proxy (or driver extractor) answered a value.
    Measured(U256),
    /// The configured proxy does not apply to this hop's family, so the floor
    /// has nothing to compare there and admits the hop.
    Inapplicable,
    /// The floor required a reading and none exists (no proxy/floor requested a
    /// read, or the driver's extractor answered nothing). A configured gate
    /// must not be silently disabled: evaluation refuses this hop.
    Missing,
}

/// An active minimum-liquidity floor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LiquidityFloor {
    /// The floor; a hop whose reading is below it is refused.
    pub min: U256,
    /// Which registered-state proxy a state-built view reads per hop. `None`
    /// when the driver supplies each hop's reading itself: a registered-state
    /// view then carries [`LiquidityReading::Missing`] and the floor refuses
    /// it, because no proxy was named to measure the hop.
    pub proxy: Option<LiquidityProxy>,
}

/// One policy violation — a closed set, one variant per `PathRejectedError`
/// subtype (`degenbot/exceptions.py`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PolicyRefusal {
    /// `HopCountInsufficientError`.
    HopCountInsufficient { hops: usize, min: usize },
    /// `HopCountExceededError`.
    HopCountExceeded { hops: usize, max: usize },
    /// `TokenDenylistedError` — both Python cases (`deny` hit, or absent from
    /// `allow`) render through this one variant, distinguished by [`DenyWhy`].
    TokenDenylisted { token: Address, why: DenyWhy },
    /// `DuplicatePoolError`.
    DuplicatePool { pool: PoolIdentityTag },
    /// A foreign policy's own refusal (the bulk-verdict escape): the shell's
    /// predicate denied the path, rendered. Never produced by the data policy.
    Oracle { detail: String },
    /// `InsufficientLiquidityError`.
    InsufficientLiquidity {
        pool_id: u64,
        liquidity: U256,
        min: U256,
    },
    /// `LiquidityUnmeasuredError` — the floor is configured but this hop has
    /// no reading (a missing measurement must not silently disable the gate).
    LiquidityUnmeasured { pool_id: u64 },
}

/// Why a token was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DenyWhy {
    /// The token is on the denylist.
    Denylisted,
    /// The token is absent from a configured allowlist.
    NotAllowlisted,
}

/// The identity a duplicate check keys on — the core spelling of Python's
/// per-hop identity fields (`_hop_facts`: `address` for pair pools,
/// `v4_pool_id` for V4).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum PoolIdentityTag {
    /// V2/V3/Aerodrome/…: the checksummed pool address.
    Address(Address),
    /// V4: the pool id (the `PoolManager` is not unique per pool).
    V4([u8; 32]),
}

/// The policy answer for one candidate path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PathPolicyVerdict {
    /// The path passes every enabled rule.
    Admit,
    /// The first enabled rule the path violated.
    Deny { refusal: PolicyRefusal },
}

/// The full composition view — what one candidate path exposes to policy.
///
/// Built once per candidate from state already in core memory; [`CrawlPathPolicy::evaluate`]
/// reads nothing else.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PathCompositionView {
    /// Per hop, in hop order.
    pub hops: Vec<HopComposition>,
}

/// One hop's composition facts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HopComposition {
    /// The registered pool id the hop swaps through.
    pub pool_id: u64,
    /// The structural family (the operator surface renders the same refusal
    /// text a Python caller sees).
    pub family: RegisteredPoolFamily,
    /// The identity the duplicate-pool guard keys on.
    pub identity: PoolIdentityTag,
    /// `true` → token0→token1; `false` → token1→token0.
    pub zero_for_one: bool,
    /// The direction-filtered input token.
    pub token_in: Address,
    /// The direction-filtered output token.
    pub token_out: Address,
    /// This hop's liquidity reading: what the configured floor's proxy
    /// answered, or what a driver supplied, as a typed [`LiquidityReading`].
    pub liquidity: LiquidityReading,
}

/// The state-side facts one REGISTERED pool answers — the ONE family dispatch
/// over [`PoolEntry`] that the composition view, the verify stage's identity
/// key, and the direction resolver all read.
///
/// Every field is optional per family, and a family answers only the facts its
/// state shape has: a reserve pair has reserves and per-direction fee
/// fractions, a concentrated-liquidity pool has active liquidity, and a V4 pool
/// is keyed by `(PoolManager, pool_id)` rather than an address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RegisteredHopFacts {
    /// The structural family the pool registered under.
    pub family: RegisteredPoolFamily,
    /// The solver hop engine that owns the pool — the capability gate's input
    /// (ADR-107 D1), read from the entry so a species bit (an Aerodrome pair's
    /// `stable`, a Camelot entry's `stable_swap`) is never re-derived here.
    pub hop_type: degenbot_pools::solve::HopType,
    /// The contract-address families' address (`None` for a V4 pool).
    pub address: Option<Address>,
    /// A V4 pool's `(PoolManager, pool_id)` (`None` for the address-keyed
    /// families).
    pub v4: Option<(Address, [u8; 32])>,
    /// The pool's token0, in on-chain order.
    pub token0: Address,
    /// The pool's token1, in on-chain order.
    pub token1: Address,
    /// A reserve pair's per-direction fee fractions as `((gamma, denom)_token0,
    /// (gamma, denom)_token1)`. An Aerodrome pair carries ONE fee for both
    /// directions, so it answers `None` rather than a fabricated asymmetric
    /// pair.
    pub fee_pair: Option<((u64, u64), (u64, u64))>,
    /// The reserve-pair proxy (`reserve0 + reserve1`), when the family has
    /// reserves.
    pub reserve_sum: Option<U256>,
    /// The active-liquidity proxy, when the family is concentrated-liquidity.
    pub active_liquidity: Option<U256>,
}

/// Read one registered pool's state-side facts.
///
/// `None` when `pool_id` is not registered, or when it names a multi-token
/// family (Curve / Balancer) whose state has no `(token0, token1)` pair. The
/// crawl builds only pair hops, so the second arm is a caller invariant
/// violation — never a policy answer (a policy cannot be asked about a path
/// that does not exist).
#[must_use]
pub fn registered_hop_facts(state: &BotState, pool_id: u64) -> Option<RegisteredHopFacts> {
    let entry = state.pool_entry(pool_id)?;
    let mut facts = RegisteredHopFacts {
        family: entry.registered_family(),
        hop_type: entry.hop_type(),
        address: None,
        v4: None,
        token0: Address::ZERO,
        token1: Address::ZERO,
        fee_pair: None,
        reserve_sum: None,
        active_liquidity: None,
    };
    match entry {
        PoolEntry::V2(pool) => {
            facts.address = Some(pool.0.address);
            facts.token0 = pool.0.token0;
            facts.token1 = pool.0.token1;
            facts.fee_pair = Some((pool.0.fee_token0.as_pair(), pool.0.fee_token1.as_pair()));
            facts.reserve_sum = Some(U256::from(pool.1.reserve0) + U256::from(pool.1.reserve1));
        }
        PoolEntry::AerodromeV2(pool) => {
            facts.address = Some(pool.0.address);
            facts.token0 = pool.0.token0;
            facts.token1 = pool.0.token1;
            facts.reserve_sum = Some(U256::from(pool.1.reserve0) + U256::from(pool.1.reserve1));
        }
        PoolEntry::V3(pool) => {
            facts.address = Some(pool.0.address);
            facts.token0 = pool.0.token0;
            facts.token1 = pool.0.token1;
            facts.active_liquidity = Some(U256::from(pool.1.liquidity));
        }
        PoolEntry::V4(pool) => {
            facts.v4 = Some((pool.0.pool_manager, pool.0.pool_id));
            facts.token0 = pool.0.pool_key.currency0;
            facts.token1 = pool.0.pool_key.currency1;
            facts.active_liquidity = Some(U256::from(pool.1.liquidity));
        }
        PoolEntry::Curve(_) | PoolEntry::BalancerWeighted(_) | PoolEntry::BalancerStable(_) => {
            return None
        }
    }
    Some(facts)
}

impl RegisteredHopFacts {
    /// The identity the registration memos key on — the pre-build key the hop's
    /// own address (or V4 pool id) spells, for the ONE key space the ledger's
    /// standings, the build flights, and the capability gate share.
    #[must_use]
    pub fn pre_build_identity(
        &self,
    ) -> Option<crate::bot_core::registration_ledger::PreBuildIdentity> {
        use crate::bot_core::registration_ledger::PreBuildIdentity;
        match (self.address, self.v4) {
            (Some(address), _) => Some(PreBuildIdentity::Address(address)),
            (None, Some((pool_manager, pool_id))) => Some(PreBuildIdentity::V4 {
                pool_manager,
                pool_id,
            }),
            (None, None) => None,
        }
    }

    /// The concentrated-liquidity lookup these facts name — the key the state's
    /// reads, the verify home's claim window, and the verify-duty decision all
    /// share — or `None` when the family runs no verify lifecycle or the facts
    /// carry no identity for it.
    ///
    /// A V3 pool answers its address and a V4 pool its complete
    /// `(PoolManager, pool_id)` pair (one manager hosts many pools, so the pair
    /// is the identity). A reserve pair answers nothing: its verify-stage duty
    /// is the fee-asymmetry warning, never a lifecycle, so it has no key to
    /// share. Both V4 coordinates come from the one `v4` fact, so a caller
    /// holding these facts never reads the pool id and its manager apart.
    #[must_use]
    pub fn pool_lookup(&self) -> Option<PoolLookup> {
        match self.family {
            RegisteredPoolFamily::V3 => self.address.map(PoolLookup::Address),
            RegisteredPoolFamily::V4 => self.v4.map(|(pool_manager, pool_id)| PoolLookup::V4 {
                pool_manager,
                pool_id,
            }),
            RegisteredPoolFamily::V2
            | RegisteredPoolFamily::AerodromeV2
            | RegisteredPoolFamily::Curve
            | RegisteredPoolFamily::BalancerWeighted
            | RegisteredPoolFamily::BalancerStable => None,
        }
    }

    /// The identity the direction resolver and the operator surface render for
    /// this hop.
    #[must_use]
    pub fn identity_label(&self) -> String {
        match self.v4 {
            Some((_, pool_id)) => format!("v4:0x{}", alloy::hex::encode(pool_id)),
            None => self.address.unwrap_or(Address::ZERO).to_string(),
        }
    }

    /// The configured liquidity proxy's reading for this hop; `None` when the
    /// proxy does not apply to the family (see [`LiquidityProxy`]).
    #[must_use]
    pub const fn liquidity(&self, proxy: LiquidityProxy) -> Option<U256> {
        match proxy {
            LiquidityProxy::ReserveSum => self.reserve_sum,
            LiquidityProxy::ActiveLiquidity => self.active_liquidity,
        }
    }
}

impl HopComposition {
    /// Build one hop's composition from the registered pool it names.
    ///
    /// `pool_id` is the engine id the hop swap goes through and
    /// `zero_for_one` the hop's orientation, so `token_in`/`token_out` are the
    /// direction-filtered pair (`_hop_direction_tokens`).
    ///
    /// `None` means the state cannot answer a composition fact: `pool_id` is
    /// not registered, or it names a multi-token family (Curve / Balancer)
    /// whose state has no `(token0, token1)` pair. The crawl builds only pair
    /// hops, so the second arm is a caller invariant violation — never a
    /// policy answer (a policy cannot be asked about a path that does not
    /// exist).
    #[must_use]
    pub fn from_registered(
        state: &BotState,
        pool_id: u64,
        zero_for_one: bool,
        floor: Option<&LiquidityFloor>,
    ) -> Option<Self> {
        let facts = registered_hop_facts(state, pool_id)?;
        // A V4 pool's registration identity is its on-chain pool id (one
        // `PoolManager` hosts many pools, so the manager is not unique per
        // pool); every other family is keyed by its address.
        let identity = match facts.v4 {
            Some((_, pool_id)) => PoolIdentityTag::V4(pool_id),
            None => PoolIdentityTag::Address(facts.address?),
        };
        let (token_in, token_out) = if zero_for_one {
            (facts.token0, facts.token1)
        } else {
            (facts.token1, facts.token0)
        };
        let liquidity = match floor {
            None => LiquidityReading::Missing,
            Some(floor) => match floor.proxy {
                Some(proxy) => match facts.liquidity(proxy) {
                    Some(reading) => LiquidityReading::Measured(reading),
                    None => LiquidityReading::Inapplicable,
                },
                None => LiquidityReading::Missing,
            },
        };
        Some(Self {
            pool_id,
            family: facts.family,
            identity,
            zero_for_one,
            token_in,
            token_out,
            liquidity,
        })
    }
}

impl PathCompositionView {
    /// Build the view for one admitted-or-candidate hop signature.
    ///
    /// `hop_sig` is `(pool_id, zero_for_one)` per hop, in hop order — the same
    /// signature the ledger's memos key on, so a candidate's policy view and
    /// its memo identity are one value. `None` propagates
    /// [`HopComposition::from_registered`]'s answer (a hop the state cannot
    /// describe) and refuses a view whose hops do not chain
    /// (`token_out[i] != token_in[i+1]`), since a disconnected view has no
    /// meaningful touched-token fold.
    #[must_use]
    pub fn from_registered(
        state: &BotState,
        hop_sig: &[(u64, bool)],
        floor: Option<&LiquidityFloor>,
    ) -> Option<Self> {
        let hops = hop_sig
            .iter()
            .map(|&(pool_id, zero_for_one)| {
                HopComposition::from_registered(state, pool_id, zero_for_one, floor)
            })
            .collect::<Option<Vec<_>>>()?;
        if hops
            .windows(2)
            .any(|pair| pair[0].token_out != pair[1].token_in)
        {
            return None;
        }
        Some(Self { hops })
    }
}

/// The ordered, de-duplicated token addresses a path touches.
///
/// Captures every hop's `token_in` and `token_out` (first occurrence winning),
/// which for a chained path is the first hop's input plus every hop's output —
/// Python's `touched_tokens`. A driver-built view whose hops
/// do not chain still exposes both sides of every hop, so a gap token can never
/// escape the token filter.
#[must_use]
pub fn touched_tokens(view: &PathCompositionView) -> Vec<Address> {
    let mut touched: Vec<Address> = Vec::new();
    let mut seen: BTreeSet<Address> = BTreeSet::new();
    for hop in &view.hops {
        if seen.insert(hop.token_in) {
            touched.push(hop.token_in);
        }
        if seen.insert(hop.token_out) {
            touched.push(hop.token_out);
        }
    }
    touched
}

impl CrawlPathPolicy {
    /// Evaluate every enabled rule in Python's order; the first violation is
    /// the verdict.
    ///
    /// A hop whose [`LiquidityReading`] is [`LiquidityReading::Inapplicable`]
    /// is not compared by the floor (the configured proxy does not apply to
    /// its family); a [`LiquidityReading::Missing`] reading refuses the path —
    /// a configured floor is never silently disabled.
    #[must_use]
    pub fn evaluate(&self, view: &PathCompositionView) -> PathPolicyVerdict {
        let hop_count = view.hops.len();

        // 1. Hop-count bounds.
        if hop_count < self.hop_bounds.min {
            return deny(PolicyRefusal::HopCountInsufficient {
                hops: hop_count,
                min: self.hop_bounds.min,
            });
        }
        if let Some(max) = self.hop_bounds.max {
            if hop_count > max {
                return deny(PolicyRefusal::HopCountExceeded {
                    hops: hop_count,
                    max,
                });
            }
        }

        // 2. Token denylist / allowlist (input + intermediates + final token).
        if !self.tokens.deny.is_empty() || self.tokens.allow.is_some() {
            for token in touched_tokens(view) {
                if self.tokens.deny.contains(&token) {
                    return deny(PolicyRefusal::TokenDenylisted {
                        token,
                        why: DenyWhy::Denylisted,
                    });
                }
                if self
                    .tokens
                    .allow
                    .as_ref()
                    .is_some_and(|allow| !allow.contains(&token))
                {
                    return deny(PolicyRefusal::TokenDenylisted {
                        token,
                        why: DenyWhy::NotAllowlisted,
                    });
                }
            }
        }

        // 3. Duplicate-pool guard.
        if self.duplicate_pools == DuplicatePoolPolicy::Reject {
            let mut seen: BTreeSet<PoolIdentityTag> = BTreeSet::new();
            for hop in &view.hops {
                if !seen.insert(hop.identity) {
                    return deny(PolicyRefusal::DuplicatePool { pool: hop.identity });
                }
            }
        }

        // 4. Min-liquidity floor.
        if let Some(floor) = &self.liquidity_floor {
            for hop in &view.hops {
                match hop.liquidity {
                    LiquidityReading::Measured(liquidity) => {
                        if liquidity < floor.min {
                            return deny(PolicyRefusal::InsufficientLiquidity {
                                pool_id: hop.pool_id,
                                liquidity,
                                min: floor.min,
                            });
                        }
                    }
                    LiquidityReading::Inapplicable => {}
                    LiquidityReading::Missing => {
                        return deny(PolicyRefusal::LiquidityUnmeasured {
                            pool_id: hop.pool_id,
                        });
                    }
                }
            }
        }

        PathPolicyVerdict::Admit
    }
}

fn deny(refusal: PolicyRefusal) -> PathPolicyVerdict {
    PathPolicyVerdict::Deny { refusal }
}

// ── the bulk-verdict escape ─────────────────────────────────────────────────

/// One candidate as a foreign (shell-implemented) policy sees it.
///
/// The candidate's identity is its hop signature — the same value the ledger's
/// memos key on — beside the composition view a data policy reads. A foreign
/// policy answers a verdict per candidate; it never sees a unit's interior, a
/// receipt, or the registry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PolicyCandidate {
    /// The submission sequence, i.e. discovery order — the receipt stream's
    /// spine, so a batched answer lands on the candidate it belongs to.
    pub seq: u64,
    /// The candidate's hop signature `(pool_id, zero_for_one)` per hop.
    pub hop_sig: Vec<(u64, bool)>,
    /// The composition view the core would have evaluated as data.
    pub view: PathCompositionView,
}

/// A foreign policy the core cannot evaluate as data.
///
/// The crawl consults it only for candidates that already passed the
/// direction/memo read, and only when the configuration carries one: a policy
/// expressible as a [`CrawlPathPolicy`] is data and never crosses the seam.
/// The trait is core-side and pyo3-free; the shell installs its
/// implementation (`EngineStages::set_inline_simulator` is the precedent).
///
/// A verdict list that does not answer exactly one entry per candidate is an
/// error, never a guess: the crawl refuses to attribute a verdict to the wrong
/// path.
pub trait BatchPolicyOracle: Send + Sync + std::fmt::Debug {
    /// One verdict per candidate, in the batch's order.
    ///
    /// # Errors
    ///
    /// [`OracleError`] when the foreign policy fails or answers the wrong
    /// number of verdicts. The crawl treats it as a loud abort — the same
    /// class as a fatal verify, never a counted skip.
    fn verdicts(&self, batch: &[PolicyCandidate]) -> Result<Vec<PathPolicyVerdict>, OracleError>;
}

/// Why a foreign policy could not answer.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum OracleError {
    /// The oracle answered a different number of verdicts than it was asked
    /// for.
    #[error("the policy oracle answered {answered} verdicts for {asked} candidates")]
    LengthMismatch {
        /// Candidates the crawl asked about.
        asked: usize,
        /// Verdicts the oracle answered.
        answered: usize,
    },
    /// The foreign policy raised (a Python exception, rendered).
    #[error("the policy oracle failed: {detail}")]
    Refused {
        /// The failure, rendered by the shell.
        detail: String,
    },
}

/// Answer one candidate through a foreign oracle.
///
/// # Errors
///
/// [`OracleError`] — the oracle failed, or answered any number of verdicts
/// other than one.
pub fn oracle_verdict(
    oracle: &dyn BatchPolicyOracle,
    candidate: &PolicyCandidate,
) -> Result<PathPolicyVerdict, OracleError> {
    let mut verdicts = oracle.verdicts(std::slice::from_ref(candidate))?;
    match verdicts.len() {
        1 => Ok(verdicts.remove(0)),
        answered => Err(OracleError::LengthMismatch { asked: 1, answered }),
    }
}

#[cfg(test)]
#[expect(clippy::expect_used, reason = "tests assert on known-valid fixtures")]
mod registered_hop_facts_tests {
    //! `from_registered` reads the composition from the ONE state owner: the
    //! family dispatch, the direction-filtered pair, the identity the duplicate
    //! guard keys on, and the liquidity proxy.

    use alloy::primitives::{address, aliases::U112, Address, B256};
    use degenbot_pools::{
        PoolTickCoverage, RegisterV2PoolParams, RegisterV3PoolParams, RegisterV4PoolParams,
        V4PoolKey,
    };
    use degenbot_substrate::BotState;
    use degenbot_uniswap::dex_identity::DexVariant;

    use super::*;

    const WETH: Address = address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
    const USDC: Address = address!("A0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");
    const POOL: Address = address!("B4e16d0168e52d35CaCD2c6185b44281Ec28C9Dc");
    const V3_POOL: Address = address!("1d42064Fc4Beb5F8aAF85F4617AE8b3b5B8Bd801");
    const POOL_MANAGER: Address = address!("000000000004444c5dc75cB358380D2e3dE08A90");
    const V4_POOL_ID: [u8; 32] = [0x4f; 32];

    fn state_with_v2_pool(reserve0: u64, reserve1: u64) -> (BotState, u64) {
        let mut state = BotState::new();
        let pool_id = state
            .register_v2_pool(&RegisterV2PoolParams {
                address: POOL,
                token0: USDC,
                token1: WETH,
                reserve0: U112::from(reserve0),
                reserve1: U112::from(reserve1),
                fee_token0: fee_ratio(997, 1000),
                fee_token1: fee_ratio(997, 1000),
                factory: address!("5C69bEe701ef814a2B6a3EDD4B1652CB9cc5aA6f"),
                deployer: address!("5C69bEe701ef814a2B6a3EDD4B1652CB9cc5aA6f"),
                init_hash: B256::ZERO,
                update_block: 1,
                variant: DexVariant::UniswapV2,
                stable_swap: false,
            })
            .expect("the fixture registers");
        (state, pool_id)
    }

    fn register_v3(state: &mut BotState) -> u64 {
        state
            .register_v3_pool(&RegisterV3PoolParams {
                address: V3_POOL,
                token0: USDC,
                token1: WETH,
                fee: 500,
                tick_spacing: 10,
                sqrt_price_x96: U256::from(1u64) << 96,
                liquidity: 1_000_000,
                tick: 0,
                update_block: 1,
                coverage: PoolTickCoverage::Sparse,
                ..Default::default()
            })
            .expect("the fixture registers")
    }

    fn register_v4(state: &mut BotState) -> u64 {
        state
            .register_v4_pool(&RegisterV4PoolParams {
                pool_manager: POOL_MANAGER,
                pool_id: V4_POOL_ID,
                pool_key: V4PoolKey {
                    currency0: USDC,
                    currency1: WETH,
                    fee: 500,
                    tick_spacing: 10,
                    hooks: Address::ZERO,
                },
                sqrt_price_x96: U256::from(1u64) << 96,
                liquidity: 1_000_000,
                tick: 0,
                update_block: 1,
                coverage: PoolTickCoverage::Sparse,
                state_view: alloy::primitives::Address::ZERO,
                protocol_fee: 0,
                tick_data: hashbrown::HashMap::new(),
                tick_data_block: None,
                fetcher: None,
                known_bitmap_words: Vec::new(),
            })
            .expect("the fixture registers")
    }

    #[test]
    fn the_view_is_built_from_registered_state() {
        let (state, pool_id) = state_with_v2_pool(1_000, 2_000);
        let view = PathCompositionView::from_registered(&state, &[(pool_id, true)], None)
            .expect("a registered pool composes");
        let hop = &view.hops[0];
        assert_eq!(hop.pool_id, pool_id);
        assert_eq!(hop.family, RegisteredPoolFamily::V2);
        assert_eq!(hop.identity, PoolIdentityTag::Address(POOL));
        assert!(hop.zero_for_one);
        assert_eq!((hop.token_in, hop.token_out), (USDC, WETH));
        assert_eq!(
            hop.liquidity,
            LiquidityReading::Missing,
            "no floor configured means no reading was taken"
        );

        // The other orientation swaps the pair.
        let reversed = PathCompositionView::from_registered(&state, &[(pool_id, false)], None)
            .expect("a registered pool composes");
        assert_eq!(
            (reversed.hops[0].token_in, reversed.hops[0].token_out),
            (WETH, USDC)
        );
    }

    #[test]
    fn the_floor_reads_the_configured_proxy_only() {
        let (state, pool_id) = state_with_v2_pool(1_000, 2_000);
        let view = PathCompositionView::from_registered(
            &state,
            &[(pool_id, true)],
            Some(&LiquidityFloor {
                min: U256::from(500u64),
                proxy: Some(LiquidityProxy::ReserveSum),
            }),
        )
        .expect("a registered pool composes");
        assert_eq!(
            view.hops[0].liquidity,
            LiquidityReading::Measured(U256::from(3_000u64))
        );
        assert!(matches!(
            CrawlPathPolicy {
                liquidity_floor: Some(LiquidityFloor {
                    min: U256::from(100_000u64),
                    proxy: Some(LiquidityProxy::ReserveSum),
                }),
                ..CrawlPathPolicy::default()
            }
            .evaluate(&view),
            PathPolicyVerdict::Deny {
                refusal: PolicyRefusal::InsufficientLiquidity { pool_id: id, .. }
            } if id == pool_id
        ));

        // A concentrated-liquidity proxy does not apply to a reserve pair.
        let view = PathCompositionView::from_registered(
            &state,
            &[(pool_id, true)],
            Some(&LiquidityFloor {
                min: U256::ZERO,
                proxy: Some(LiquidityProxy::ActiveLiquidity),
            }),
        )
        .expect("a registered pool composes");
        assert_eq!(
            view.hops[0].liquidity,
            LiquidityReading::Inapplicable,
            "the active-liquidity proxy does not apply to a reserve pair"
        );
    }

    #[test]
    fn an_unregistered_pool_has_no_view() {
        let state = BotState::new();
        assert!(PathCompositionView::from_registered(&state, &[(7, true)], None).is_none());
    }

    /// The facts answer the lookup each family's verify stage claims under: a
    /// V3 pool its address, a V4 pool its whole `(PoolManager, pool_id)` pair,
    /// and a reserve pair nothing (it owns a fee warning, never a lifecycle).
    #[test]
    fn the_lookup_projection_names_the_key_each_registered_family_answers() {
        let (mut state, v2) = state_with_v2_pool(1_000, 2_000);
        let v3 = register_v3(&mut state);
        let v4 = register_v4(&mut state);

        let cases = [
            (v2, None),
            (v3, Some(PoolLookup::Address(V3_POOL))),
            (
                v4,
                Some(PoolLookup::V4 {
                    pool_manager: POOL_MANAGER,
                    pool_id: V4_POOL_ID,
                }),
            ),
        ];
        for (pool_id, expected) in cases {
            let facts = registered_hop_facts(&state, pool_id).expect("a registered pool has facts");
            assert_eq!(facts.pool_lookup(), expected, "lookup for pool {pool_id}");
        }
    }

    /// Concentrated-liquidity facts that lost their identity answer no lookup:
    /// the caller's invariant, never a fabricated key over the other fact.
    #[test]
    fn a_hop_without_its_identity_answers_no_lookup() {
        let (mut state, _) = state_with_v2_pool(1_000, 2_000);
        let v3 = register_v3(&mut state);
        let v4 = register_v4(&mut state);

        let v3_facts = registered_hop_facts(&state, v3).expect("a registered pool has facts");
        assert_eq!(v3_facts.pool_lookup(), Some(PoolLookup::Address(V3_POOL)));
        let addressless = RegisteredHopFacts {
            address: None,
            ..v3_facts
        };
        assert_eq!(addressless.pool_lookup(), None);

        let v4_facts = registered_hop_facts(&state, v4).expect("a registered pool has facts");
        let idless = RegisteredHopFacts {
            v4: None,
            ..v4_facts
        };
        assert_eq!(idless.pool_lookup(), None);
    }

    #[test]
    fn a_registered_non_chaining_route_has_no_composition_view() {
        let (mut state, v2) = state_with_v2_pool(1_000, 2_000);
        let v3 = register_v3(&mut state);

        assert!(
            PathCompositionView::from_registered(&state, &[(v2, true), (v3, true)], None).is_none(),
            "USDC->WETH then USDC->WETH does not chain"
        );
    }
}

#[cfg(test)]
mod tests {
    use alloy::primitives::{address, b256};

    use super::*;

    // The fixture set `tests/arbitrage/test_path_policy.py` builds through
    // `tests/types/test_concrete_pool_construction.py`: a V2 USDC/WETH pool, a
    // V3 UNI/WETH pool, and a V4 USDC/WETH pool.
    const WETH: Address = address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
    const USDC: Address = address!("A0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");
    /// The same token spelled as a policy may spell it — the filter compares
    /// parsed addresses, so case is not part of the token's identity.
    const USDC_LOWERCASE: Address = address!("a0b86991c6218b36c1d19d4a2e9eb0ce3606eb48");
    const UNI: Address = address!("1f9840a85d5aF5bf1D1762F925BDADdC4201F984");
    const V2_POOL: Address = address!("B4e16d0168e52d35CaCD2c6185b44281Ec28C9Dc");
    const V3_POOL: Address = address!("1d42064Fc4Beb5F8aAF85F4617AE8b3b5B8Bd801");
    const V4_POOL_ID_BYTES: [u8; 32] =
        b256!("4f88f7c99022eace4740c6898f59ce6a2e798a1e64ce54589720b7153eb224a7").0;

    // The state owner assigns pool ids; the policy only echoes them back.
    const V2_POOL_ID: u64 = 100;
    const V3_POOL_ID: u64 = 200;
    const V4_POOL_ID: u64 = 300;
    const V4_NATIVE_POOL_ID: u64 = 400;
    const V4_NATIVE_POOL_ID_BYTES: [u8; 32] = [0x5a; 32];

    /// The V2 fixture's `reserves_token0 + reserves_token1`:
    /// `2_000_000 * 10**6` USDC wei + `1000 * 10**18` WETH wei.
    fn v2_reserves_sum() -> U256 {
        U256::from(2_000_000u64) * U256::from(1_000_000u64)
            + U256::from(1000u64) * U256::from(1_000_000_000_000_000_000u64)
    }

    fn v2_hop(zero_for_one: bool) -> HopComposition {
        let (token_in, token_out) = if zero_for_one {
            (USDC, WETH)
        } else {
            (WETH, USDC)
        };
        HopComposition {
            pool_id: V2_POOL_ID,
            family: RegisteredPoolFamily::V2,
            identity: PoolIdentityTag::Address(V2_POOL),
            zero_for_one,
            token_in,
            token_out,
            liquidity: LiquidityReading::Measured(v2_reserves_sum()),
        }
    }

    fn v3_hop(zero_for_one: bool) -> HopComposition {
        let (token_in, token_out) = if zero_for_one {
            (UNI, WETH)
        } else {
            (WETH, UNI)
        };
        HopComposition {
            pool_id: V3_POOL_ID,
            family: RegisteredPoolFamily::V3,
            identity: PoolIdentityTag::Address(V3_POOL),
            zero_for_one,
            token_in,
            token_out,
            liquidity: LiquidityReading::Measured(U256::from(1_234_567_890u64)),
        }
    }

    fn v4_hop(zero_for_one: bool) -> HopComposition {
        let (token_in, token_out) = if zero_for_one {
            (USDC, WETH)
        } else {
            (WETH, USDC)
        };
        HopComposition {
            pool_id: V4_POOL_ID,
            family: RegisteredPoolFamily::V4,
            identity: PoolIdentityTag::V4(V4_POOL_ID_BYTES),
            zero_for_one,
            token_in,
            token_out,
            liquidity: LiquidityReading::Measured(U256::from(9_876_543_210u64)),
        }
    }

    /// A V4 hop whose `currency0` is that protocol's `address(0)` wire
    /// spelling — the native leg a policy input can never name (ADR-097 D1).
    fn v4_native_hop(zero_for_one: bool) -> HopComposition {
        let (token_in, token_out) = if zero_for_one {
            (Address::ZERO, WETH)
        } else {
            (WETH, Address::ZERO)
        };
        HopComposition {
            pool_id: V4_NATIVE_POOL_ID,
            family: RegisteredPoolFamily::V4,
            identity: PoolIdentityTag::V4(V4_NATIVE_POOL_ID_BYTES),
            zero_for_one,
            token_in,
            token_out,
            liquidity: LiquidityReading::Measured(U256::from(9_876_543_210u64)),
        }
    }

    fn view(hops: Vec<HopComposition>) -> PathCompositionView {
        PathCompositionView { hops }
    }

    fn deny_tokens(token: Address, why: DenyWhy) -> PathPolicyVerdict {
        PathPolicyVerdict::Deny {
            refusal: PolicyRefusal::TokenDenylisted { token, why },
        }
    }

    /// One row of the spec corpus: the policy input, the composition view the
    /// driver adapts, and the verdict (variant *and* payload).
    ///
    /// The Python suite (`tests/arbitrage/test_path_policy.py`) runs these
    /// same rules through the FFI, so one corpus answers on both sides of the
    /// seam.
    struct ParityCase {
        /// The `tests/arbitrage/test_path_policy.py` case this row states.
        python_case: &'static str,
        policy: CrawlPathPolicy,
        view: PathCompositionView,
        verdict: PathPolicyVerdict,
    }

    fn admission_cases() -> Vec<ParityCase> {
        let two_hop = vec![v2_hop(true), v3_hop(false)];

        vec![
            // A default policy (and the Python NoOp predicate, which it maps
            // to) admits any path.
            ParityCase {
                python_case: "test_policy_default_accepts_any_path",
                policy: CrawlPathPolicy::default(),
                view: view(vec![v2_hop(true)]),
                verdict: PathPolicyVerdict::Admit,
            },
            ParityCase {
                python_case: "test_noop_predicate_accepts_everything",
                policy: CrawlPathPolicy::default(),
                view: view(two_hop.clone()),
                verdict: PathPolicyVerdict::Admit,
            },
        ]
    }

    fn token_cases() -> Vec<ParityCase> {
        let two_hop = vec![v2_hop(true), v3_hop(false)];

        vec![
            // A touched intermediate token on the denylist refuses the path,
            // carrying that token.
            ParityCase {
                python_case: "test_policy_token_denylist_rejects_intermediate_token",
                policy: CrawlPathPolicy {
                    tokens: TokenFilter {
                        deny: BTreeSet::from([USDC]),
                        ..TokenFilter::default()
                    },
                    ..CrawlPathPolicy::default()
                },
                view: view(two_hop.clone()),
                verdict: deny_tokens(USDC, DenyWhy::Denylisted),
            },
            // Denylist membership normalizes the address, so a lowercase
            // entry still matches the pool's checksummed token.
            ParityCase {
                python_case: "test_policy_token_denylist_case_insensitive_via_checksum",
                policy: CrawlPathPolicy {
                    tokens: TokenFilter {
                        deny: BTreeSet::from([USDC_LOWERCASE]),
                        ..TokenFilter::default()
                    },
                    ..CrawlPathPolicy::default()
                },
                view: view(vec![v2_hop(true)]),
                verdict: deny_tokens(USDC, DenyWhy::Denylisted),
            },
            // An allowlist refuses any touched token absent from it.
            ParityCase {
                python_case: "test_policy_token_allowlist_rejects_unknown_token",
                policy: CrawlPathPolicy {
                    tokens: TokenFilter {
                        allow: Some(BTreeSet::from([WETH])),
                        ..TokenFilter::default()
                    },
                    ..CrawlPathPolicy::default()
                },
                view: view(vec![v2_hop(true)]),
                verdict: deny_tokens(USDC, DenyWhy::NotAllowlisted),
            },
            // An address allowlist excludes the native leg: its wire key is a
            // protocol sentinel no allowlist entry can name (ADR-097 D1).
            ParityCase {
                python_case: "test_policy_allowlist_excludes_the_native_leg",
                policy: CrawlPathPolicy {
                    tokens: TokenFilter {
                        allow: Some(BTreeSet::from([WETH])),
                        ..TokenFilter::default()
                    },
                    ..CrawlPathPolicy::default()
                },
                view: view(vec![v4_native_hop(true)]),
                verdict: deny_tokens(Address::ZERO, DenyWhy::NotAllowlisted),
            },
            ParityCase {
                python_case: "test_policy_token_allowlist_accepts_when_all_allowed",
                policy: CrawlPathPolicy {
                    tokens: TokenFilter {
                        allow: Some(BTreeSet::from([USDC, WETH])),
                        ..TokenFilter::default()
                    },
                    ..CrawlPathPolicy::default()
                },
                view: view(vec![v2_hop(true)]),
                verdict: PathPolicyVerdict::Admit,
            },
        ]
    }

    fn hop_count_cases() -> Vec<ParityCase> {
        let two_hop = vec![v2_hop(true), v3_hop(false)];

        vec![
            ParityCase {
                python_case: "test_policy_min_hops_rejects_too_short",
                policy: CrawlPathPolicy {
                    hop_bounds: HopBounds { min: 3, max: None },
                    ..CrawlPathPolicy::default()
                },
                view: view(two_hop.clone()),
                verdict: PathPolicyVerdict::Deny {
                    refusal: PolicyRefusal::HopCountInsufficient { hops: 2, min: 3 },
                },
            },
            ParityCase {
                python_case: "test_policy_max_hops_rejects_too_long",
                policy: CrawlPathPolicy {
                    hop_bounds: HopBounds {
                        min: 1,
                        max: Some(1),
                    },
                    ..CrawlPathPolicy::default()
                },
                view: view(two_hop.clone()),
                verdict: PathPolicyVerdict::Deny {
                    refusal: PolicyRefusal::HopCountExceeded { hops: 2, max: 1 },
                },
            },
        ]
    }

    fn duplicate_cases() -> Vec<ParityCase> {
        let two_hop = vec![v2_hop(true), v3_hop(false)];

        vec![
            // The same pool twice is a degenerate, non-executable cycle; V2/V3
            // key by address.
            ParityCase {
                python_case: "test_policy_duplicate_pool_rejects_same_pool_twice",
                policy: CrawlPathPolicy::default(),
                view: view(vec![v2_hop(true), v2_hop(false)]),
                verdict: PathPolicyVerdict::Deny {
                    refusal: PolicyRefusal::DuplicatePool {
                        pool: PoolIdentityTag::Address(V2_POOL),
                    },
                },
            },
            ParityCase {
                python_case: "test_policy_duplicate_pool_can_be_disabled",
                policy: CrawlPathPolicy {
                    duplicate_pools: DuplicatePoolPolicy::Allow,
                    ..CrawlPathPolicy::default()
                },
                view: view(vec![v2_hop(true), v2_hop(false)]),
                verdict: PathPolicyVerdict::Admit,
            },
            ParityCase {
                python_case: "test_policy_duplicate_pool_distinguishes_v2_and_v3_by_address",
                policy: CrawlPathPolicy::default(),
                view: view(two_hop.clone()),
                verdict: PathPolicyVerdict::Admit,
            },
        ]
    }

    /// The V2 fixture hop with no liquidity reading: what a driver-supplied
    /// extractor leaves behind when it answers nothing.
    fn unmeasured_v2_hop() -> HopComposition {
        HopComposition {
            liquidity: LiquidityReading::Missing,
            ..v2_hop(true)
        }
    }

    fn liquidity_cases() -> Vec<ParityCase> {
        let floor = LiquidityFloor {
            min: U256::from(1_000_000_000_000_000_000_000_000_000_000u128),
            proxy: Some(LiquidityProxy::ReserveSum),
        };

        vec![
            // The floor reads the configured proxy; below it refuses.
            ParityCase {
                python_case: "test_policy_liquidity_gate_rejects_below_minimum",
                policy: CrawlPathPolicy {
                    liquidity_floor: Some(floor),
                    ..CrawlPathPolicy::default()
                },
                view: view(vec![v2_hop(true)]),
                verdict: PathPolicyVerdict::Deny {
                    refusal: PolicyRefusal::InsufficientLiquidity {
                        pool_id: V2_POOL_ID,
                        liquidity: v2_reserves_sum(),
                        min: floor.min,
                    },
                },
            },
            // Python's `liquidity_of=None` sends no floor at all (explicit
            // no-extractor semantics), so no gate runs.
            ParityCase {
                python_case: "test_policy_liquidity_gate_skipped_without_extractor",
                policy: CrawlPathPolicy::default(),
                view: view(vec![unmeasured_v2_hop()]),
                verdict: PathPolicyVerdict::Admit,
            },
            // A configured floor that requires driver readings refuses a hop
            // whose reading is missing instead of silently disabling the gate.
            ParityCase {
                python_case: "test_policy_liquidity_gate_refuses_unmeasured_hop",
                policy: CrawlPathPolicy {
                    liquidity_floor: Some(LiquidityFloor {
                        min: floor.min,
                        proxy: None,
                    }),
                    ..CrawlPathPolicy::default()
                },
                view: view(vec![unmeasured_v2_hop()]),
                verdict: PathPolicyVerdict::Deny {
                    refusal: PolicyRefusal::LiquidityUnmeasured {
                        pool_id: V2_POOL_ID,
                    },
                },
            },
        ]
    }

    fn compose_cases() -> Vec<ParityCase> {
        let v2_v4 = vec![v2_hop(true), v4_hop(false)];

        vec![
            // All enabled rules run; hop-count precedes the denylist.
            ParityCase {
                python_case: "test_policy_rules_compose",
                policy: CrawlPathPolicy {
                    hop_bounds: HopBounds {
                        min: 1,
                        max: Some(1),
                    },
                    tokens: TokenFilter {
                        deny: BTreeSet::from([USDC]),
                        ..TokenFilter::default()
                    },
                    ..CrawlPathPolicy::default()
                },
                view: view(v2_v4.clone()),
                verdict: PathPolicyVerdict::Deny {
                    refusal: PolicyRefusal::HopCountExceeded { hops: 2, max: 1 },
                },
            },
            ParityCase {
                python_case: "test_policy_rules_compose",
                policy: CrawlPathPolicy {
                    tokens: TokenFilter {
                        deny: BTreeSet::from([USDC]),
                        ..TokenFilter::default()
                    },
                    ..CrawlPathPolicy::default()
                },
                view: view(v2_v4.clone()),
                verdict: deny_tokens(USDC, DenyWhy::Denylisted),
            },
        ]
    }

    fn parity_cases() -> Vec<ParityCase> {
        let mut cases = admission_cases();
        cases.extend(token_cases());
        cases.extend(hop_count_cases());
        cases.extend(duplicate_cases());
        cases.extend(liquidity_cases());
        cases.extend(compose_cases());
        cases
    }

    #[test]
    fn the_spec_corpus_answers_every_case() {
        const PYTHON_POLICY_SUITE: &str = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../../tests/arbitrage/test_path_policy.py"
        ));
        // Python-side cases the Rust view cannot represent: input adaptation
        // refuses these before the core evaluates a view.
        const DRIVER_ONLY_CASES: &[(&str, &str)] = &[
            (
                "test_policy_denylist_sentinel_input_refused_loudly",
                "Python input adaptation refuses protocol sentinels before core evaluation",
            ),
            (
                "test_policy_refuses_non_chaining_hops",
                "view construction refuses non-chaining hops (`a_registered_non_chaining_route_has_no_composition_view`)",
            ),
        ];

        let cases = parity_cases();
        let python_cases: Vec<&str> = PYTHON_POLICY_SUITE
            .lines()
            .filter_map(|line| line.strip_prefix("def "))
            .filter_map(|decl| decl.split('(').next())
            .filter(|name| {
                name.starts_with("test_policy_")
                    || *name == "test_noop_predicate_accepts_everything"
            })
            .collect();
        for name in &python_cases {
            let covered = cases.iter().any(|case| case.python_case == *name);
            let driver_only = DRIVER_ONLY_CASES.iter().any(|(case, _)| case == name);
            assert!(
                covered || driver_only,
                "test_path_policy.py evaluation case `{name}` has no parity row and no driver-only reason"
            );
        }
        for case in &cases {
            assert!(
                python_cases.contains(&case.python_case),
                "parity row names `{}`, which is not an evaluation case in test_path_policy.py",
                case.python_case
            );
        }
        for (name, _reason) in DRIVER_ONLY_CASES {
            assert!(
                python_cases.contains(name),
                "driver-only list names `{name}`, which is no longer an evaluation case in test_path_policy.py"
            );
        }

        for case in cases {
            assert_eq!(
                case.policy.evaluate(&case.view),
                case.verdict,
                "parity case {}",
                case.python_case,
            );
        }
    }

    #[test]
    fn a_disconnected_driver_view_does_not_hide_the_gap_token() {
        // Hop 0: USDC->WETH; hop 1: UNI->WETH (does not consume hop 0's WETH).
        let touched = touched_tokens(&view(vec![v2_hop(true), v3_hop(true)]));

        assert_eq!(
            touched.into_iter().collect::<BTreeSet<_>>(),
            BTreeSet::from([USDC, WETH, UNI]),
            "both sides of every hop are checked, so the gap token UNI is not omitted"
        );
    }

    #[test]
    fn touched_tokens_captures_input_intermediate_output() {
        // V2 zfo=true: USDC→WETH; V4 zfo=false: WETH→USDC. USDC is both input
        // and final output, WETH the intermediate.
        let touched = touched_tokens(&view(vec![v2_hop(true), v4_hop(false)]));

        assert_eq!(
            touched.into_iter().collect::<BTreeSet<_>>(),
            BTreeSet::from([USDC, WETH])
        );
    }

    #[test]
    fn touched_tokens_preserves_order_uniqueness() {
        assert_eq!(touched_tokens(&view(vec![v2_hop(true)])), vec![USDC, WETH]);
    }

    #[test]
    fn touched_tokens_keys_the_v4_native_leg_as_the_wire_currency() {
        assert_eq!(
            touched_tokens(&view(vec![v4_native_hop(true)])),
            vec![Address::ZERO, WETH]
        );
    }

    #[test]
    fn first_violation_follows_python_rule_order() {
        // The duplicate guard (rule 3) is violated on the same view, but the
        // token rule (rule 2) runs first and is the verdict.
        let policy = CrawlPathPolicy {
            tokens: TokenFilter {
                deny: BTreeSet::from([USDC]),
                ..TokenFilter::default()
            },
            ..CrawlPathPolicy::default()
        };

        assert_eq!(
            policy.evaluate(&view(vec![v2_hop(true), v2_hop(false)])),
            deny_tokens(USDC, DenyWhy::Denylisted),
        );
    }

    #[test]
    fn liquidity_floor_gates_measured_hops_refuses_missing_and_skips_inapplicable() {
        let policy = CrawlPathPolicy {
            liquidity_floor: Some(LiquidityFloor {
                min: U256::from(500u64),
                proxy: Some(LiquidityProxy::ReserveSum),
            }),
            ..CrawlPathPolicy::default()
        };

        // The proxy does not apply to this hop: the floor has nothing to compare.
        let mut inapplicable = v2_hop(true);
        inapplicable.liquidity = LiquidityReading::Inapplicable;
        assert_eq!(
            policy.evaluate(&view(vec![inapplicable])),
            PathPolicyVerdict::Admit
        );

        // A missing reading cannot silently pass a configured floor.
        let mut unmeasured = v2_hop(true);
        unmeasured.liquidity = LiquidityReading::Missing;
        assert_eq!(
            policy.evaluate(&view(vec![unmeasured])),
            PathPolicyVerdict::Deny {
                refusal: PolicyRefusal::LiquidityUnmeasured {
                    pool_id: V2_POOL_ID,
                },
            }
        );

        let mut below = v2_hop(true);
        below.liquidity = LiquidityReading::Measured(U256::from(499u64));
        assert_eq!(
            policy.evaluate(&view(vec![below])),
            PathPolicyVerdict::Deny {
                refusal: PolicyRefusal::InsufficientLiquidity {
                    pool_id: V2_POOL_ID,
                    liquidity: U256::from(499u64),
                    min: U256::from(500u64),
                },
            },
        );
    }
}
