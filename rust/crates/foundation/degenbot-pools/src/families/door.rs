//! The family-blind door contract vocabulary — the [`super::balance_vector`]
//! pattern (ADR-059 D6: what the families genuinely share lives beside them,
//! never between their projections) applied to the doors themselves. ONE
//! swap-read request, ONE read outcome, ONE observe probe pair, ONE apply
//! contract; a family's design bits ride as ADDITIVE variants of these shapes
//! (the concentrated-liquidity tree's canonical signed request and its rich
//! miss-recovery verdicts, the balance-vector pair reads' scaling-factor
//! override), never as forks of the shared shape.
//!
//! The per-family math, projections, and refusal conventions stay in the
//! family read modules — the doors merely speak this vocabulary at their
//! edges, and the substrate swap-simulation row adapts the outcome onto its
//! own typed contract. The kernels stay monomorphic and family-blind
//! (ADR-059 D6).

use alloy::primitives::{aliases::U112, I256, U256};

use crate::state::v3_state::{PoolTickCoverage, SimulateSwapError, V3SwapOutcome};

/// The ONE swap-read request vocabulary — EVERY family read variant, keyed by
/// direction (and, for the pair reads, token selection). The token0/1
/// exact-input row is the seat engine's hop universe; the pair rows are the
/// standalone-driver N-token surface; the concentrated-liquidity variant is
/// the concentrated liquidity family's canonical signed request.
#[derive(Clone, Copy, Debug)]
pub enum SwapReadRequest<'a> {
    /// Exact-input swap (on-chain `getAmountOut`); a zero request answers the
    /// `Ok(U256::ZERO)` sentinel.
    ExactIn {
        /// Direction of the swap (token0 → token1 when `true`).
        zero_for_one: bool,
        /// The input amount (native decimals).
        amount_in: U256,
    },
    /// Exact-output swap — answered only where a family carries the closed
    /// form (the reserve-pair V2 design); every other door refuses it.
    ExactOut {
        /// Direction of the swap (token0 → token1 when `true`).
        zero_for_one: bool,
        /// The requested output amount (native decimals).
        amount_out: U256,
    },
    /// Exact-input swap across an explicit token pair (the standalone-driver
    /// N-token surface). Overrides carry the caller's view of the balances —
    /// and, additively, the stable family's `MetaStable` scaling-factor rates.
    PairExactIn {
        /// Input token index.
        idx_in: usize,
        /// Output token index.
        idx_out: usize,
        /// The input amount (native decimals).
        amount_in: U256,
        /// Replacement balances (caller's view); `None` reads the slice.
        override_balances: Option<&'a [U256]>,
        /// Replacement scaling factors (caller's view); `None` reads the
        /// identity. The stable family's additive bit — a family whose
        /// scaling factors are registration-immutable refuses a `Some`
        /// rather than guess what the caller meant.
        override_scaling_factors: Option<&'a [U256]>,
    },
    /// Exact-output swap across an explicit token pair (the `GIVEN_OUT` arm).
    /// Overrides carry the caller's view of the balances and, additively, the
    /// stable family's scaling-factor rates.
    PairExactOut {
        /// Input token index.
        idx_in: usize,
        /// Output token index.
        idx_out: usize,
        /// The requested output amount (native decimals).
        amount_out: U256,
        /// Replacement balances (caller's view); `None` reads the slice.
        override_balances: Option<&'a [U256]>,
        /// Replacement scaling factors (caller's view); `None` reads the
        /// identity (see [`SwapReadRequest::PairExactIn`]).
        override_scaling_factors: Option<&'a [U256]>,
    },
    /// The concentrated-liquidity family's canonical request (ADR-037 sign
    /// convention: positive `amount_specified` = exact output, negative =
    /// exact input). The concentrated liquidity design files map it onto their engine
    /// conventions — callers never do.
    ConcentratedLiquidity {
        /// Direction of the swap (token0 → token1 when `true`).
        zero_for_one: bool,
        /// Signed canonical amount — see the variant-level convention.
        amount_specified: I256,
        /// Price-limit bound; `None` selects the shared concentrated liquidity default.
        sqrt_price_limit: Option<U256>,
    },
}

impl SwapReadRequest<'_> {
    /// Whether this is a zero exact-input request — the one zero-request
    /// verdict every family door answers with [`ReadOutcome::ZeroInput`].
    #[must_use]
    pub fn is_zero_input(&self) -> bool {
        match self {
            Self::ExactIn { amount_in, .. } | Self::PairExactIn { amount_in, .. } => {
                amount_in.is_zero()
            }
            Self::ConcentratedLiquidity {
                amount_specified, ..
            } => amount_specified.is_zero(),
            Self::ExactOut { .. } | Self::PairExactOut { .. } => false,
        }
    }

    /// A stable name for the request variant, used in a refusal that names the
    /// unsupported request kind.
    #[must_use]
    pub const fn kind_name(&self) -> &'static str {
        match self {
            Self::ExactIn { .. } => "exact-in",
            Self::ExactOut { .. } => "exact-out",
            Self::PairExactIn { .. } => "pair-exact-in",
            Self::PairExactOut { .. } => "pair-exact-out",
            Self::ConcentratedLiquidity { .. } => "concentrated-liquidity",
        }
    }
}

/// A simple-door read failure: either the arithmetic/invariant refused, or a
/// NAMED refusal (an unsupported request / missing construction input) that
/// must not collapse into [`SimulateSwapError::NotComputable`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SimpleReadError {
    NotComputable,
    Refused(SwapReadRefusal),
}

impl From<SimulateSwapError> for SimpleReadError {
    fn from(_: SimulateSwapError) -> Self {
        Self::NotComputable
    }
}

/// Why a door cannot price a request from the state slice it was handed — a
/// refusal that NAMES the missing input, never a bare "not computable".
///
/// A door refuses where the slice alone cannot answer, and the alternative
/// would be guessing a constant or pricing with another design's math. The
/// variant names what is missing, so a caller knows which extra read closes
/// the gap rather than reading a family-local doc to find out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SwapReadRefusal {
    /// The stable invariant evaluates in the `10**decimals`-scaled domain and
    /// this identity carries no decimal count for the flagged side(s). The
    /// extra read is the token registry's `decimals` for the pair's tokens —
    /// the construction-time fact a later re-registration supplies. Never a
    /// guessed scale.
    MissingTokenDecimals {
        /// Token0's decimal count is unknown.
        token0: bool,
        /// Token1's decimal count is unknown.
        token1: bool,
    },
    /// This family door does not answer that request variant; the payload
    /// names the request kind (never an arithmetic verdict).
    UnsupportedRequest(&'static str),
}

/// The ONE swap-read outcome vocabulary — the family doors' verdicts, which
/// the substrate swap-simulation row adapts onto its typed `SwapRead`
/// contract. The simple families (reserve-pair, Solidly, balance-vector)
/// answer [`ReadOutcome::Amount`] / [`ReadOutcome::NotComputable`] /
/// [`ReadOutcome::Refused`]; the concentrated-liquidity tree's richer
/// miss-recovery verdicts ride as additive variants.
#[derive(Debug, PartialEq, Eq)]
pub enum ReadOutcome {
    /// A completed simple read: the math's `U256` output.
    Amount(U256),
    /// A zero exact-input request: every family answers the same zero-request
    /// verdict, distinct from a genuine zero-output read.
    ZeroInput,
    /// Arithmetic overflow / invariant violation / non-positive amount — the
    /// simple doors' arithmetic error verdict.
    NotComputable,
    /// A refusal that names the input the slice cannot supply — the simple
    /// doors' typed refusal, distinct from an arithmetic failure.
    Refused(SwapReadRefusal),
    /// A completed concentrated liquidity read: the raw engine outcome (V3-shaped; both concentrated liquidity
    /// designs return it) + the words fetched during miss recovery, in fetch
    /// order.
    Computed {
        /// The engine swap outcome.
        outcome: V3SwapOutcome,
        /// Tick-bitmap words fetched during miss recovery.
        fetched_words: Vec<i32>,
    },
    /// The stateless Pattern-B verdict: the raw compute result, with a
    /// sparse-map miss surfaced as DATA for the caller's own fetch + retry
    /// shell.
    Stateless(Result<V3SwapOutcome, SimulateSwapError>),
    /// Miss recovery ran but the fetch itself failed for `word`.
    FetchFailed {
        /// The word whose recovery failed.
        word: i32,
    },
    /// Miss recovery was impossible or exhausted for `word` (no fetcher
    /// registered, disarmed, or the same word missed twice after a merge).
    FetchExhausted {
        /// The word whose recovery was exhausted.
        word: i32,
    },
    /// The discovery verdict: every missing word on the crossing, in
    /// first-miss order.
    MissingWords(Vec<i32>),
}

impl ReadOutcome {
    /// The simple families' door constructor: a completed read is
    /// [`ReadOutcome::Amount`], every refusal is
    /// [`ReadOutcome::NotComputable`] (the simple doors carry no sparse-map
    /// miss — their slices have no tick words to miss).
    #[must_use]
    pub fn simple(read: Result<U256, SimulateSwapError>) -> Self {
        match read {
            Ok(amount) => Self::Amount(amount),
            Err(_) => Self::NotComputable,
        }
    }

    /// The simple families' door constructor that preserves a NAMED refusal.
    pub(crate) fn from_simple(read: Result<U256, SimpleReadError>) -> Self {
        match read {
            Ok(amount) => Self::Amount(amount),
            Err(SimpleReadError::NotComputable) => Self::NotComputable,
            Err(SimpleReadError::Refused(reason)) => Self::Refused(reason),
        }
    }

    /// The simple families' verdict as the stateless dispatch's `Result`
    /// contract (the inverse of [`ReadOutcome::simple`]).
    ///
    /// A [`ReadOutcome::Refused`] folds into
    /// [`SimulateSwapError::NotComputable`]: the stateless dispatch's error
    /// vocabulary is one variant, and its callers branch on refusal-vs-zero,
    /// not on why. A caller that needs the reason matches the door's own
    /// outcome instead of collapsing it here.
    ///
    /// # Errors
    ///
    /// [`SimulateSwapError::NotComputable`] for both simple refusal verdicts.
    ///
    /// # Panics
    ///
    /// Never for a verdict a simple door produced; the concentrated-liquidity-only variants are
    /// unreachable here.
    pub fn amount(self) -> Result<U256, SimulateSwapError> {
        match self {
            Self::Amount(amount) => Ok(amount),
            Self::ZeroInput => Ok(U256::ZERO),
            Self::NotComputable | Self::Refused(_) => Err(SimulateSwapError::NotComputable),
            _ => {
                unreachable!("the simple doors answer only Amount/ZeroInput/NotComputable/Refused")
            }
        }
    }

    /// The discovery word list, `None` for every non-discovery verdict so
    /// "nothing missing" and "not a discovery read" cannot collide.
    #[must_use]
    pub fn missing_words(self) -> Option<Vec<i32>> {
        match self {
            Self::MissingWords(words) => Some(words),
            _ => None,
        }
    }
}

/// The ONE observe probe vocabulary — the family-local GET probes the
/// observe doors answer over their slices. Each family answers its own
/// probes; a probe a family doesn't carry is a caller bug, and the door
/// refuses to answer it rather than defaulting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Observe {
    /// The block of the last state mutation (the family's price clock).
    UpdateBlock,
    /// The per-mutation state nonce (the staleness gate).
    StateNonce,
    /// The token count (the balance vector's arity).
    TokenCount,
    /// Registration coverage (`Tracked` / `Sparse`) — the concentrated liquidity family's probe.
    Coverage,
    /// Whether the design's hook surface can modify swap amounts (V3: always
    /// `false` — no hook concept; V4: the amount-modifying permission bits).
    Hooked,
}

/// One observed fact, keyed by the probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Observed {
    /// The slice's price clock.
    UpdateBlock(u64),
    /// The slice's per-mutation nonce.
    StateNonce(u64),
    /// The slice's balance-vector arity.
    TokenCount(usize),
    /// The slice's registration coverage.
    Coverage(PoolTickCoverage),
    /// Whether the design's hook surface can modify swap amounts.
    Hooked(bool),
}

/// One buffered `Sync(uint112, uint112)` event — the reserve-pair slices'
/// shared event. The reserve-pair family's designs (V2, Aerodrome V2
/// volatile) and the Solidly family's designs (Aerodrome V2 stable, Camelot
/// `stable_swap`) land on the same state slices, whose apply bodies are the
/// ADR-017 D3 collapse (full-state [`crate::state::state_history::V2BlockDelta`]
/// push + reserve overwrite + clock advance) — so one event and one
/// [`FamilyApply`] impl serve both families.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SyncEvent {
    /// The new token0 reserve (on-chain `uint112`).
    pub reserve0: U112,
    /// The new token1 reserve (on-chain `uint112`).
    pub reserve1: U112,
    /// The block the update landed at (advances the price clock).
    pub block_number: u64,
}

/// The ONE apply contract: one buffered family event lands on the family's
/// state slice. The event type is the slice's associated type, so the
/// event/slice pairing is compiler-enforced for every family — a V4 event on
/// a V3 slice (or any cross-family pairing) does not compile, which is the
/// property the former per-family apply doors encoded by hand.
pub trait FamilyApply {
    /// The buffered event this slice accepts.
    type Event;
    /// One buffered event lands on the slice; the journal + clock discipline
    /// lives on the slice itself (ADR-017).
    fn apply_event(&mut self, event: Self::Event);
}

#[cfg(test)]
mod tests {
    use alloy::primitives::U256;

    use super::*;

    #[test]
    fn zero_input_and_missing_words_have_explicit_verdicts() {
        let zero_in = SwapReadRequest::ExactIn {
            zero_for_one: true,
            amount_in: U256::ZERO,
        };
        assert!(zero_in.is_zero_input());
        assert!(!SwapReadRequest::ExactOut {
            zero_for_one: true,
            amount_out: U256::ZERO,
        }
        .is_zero_input());
        assert_eq!(ReadOutcome::ZeroInput.amount(), Ok(U256::ZERO));
        assert_eq!(
            ReadOutcome::MissingWords(vec![3]).missing_words(),
            Some(vec![3])
        );
        assert_eq!(ReadOutcome::Amount(U256::ONE).missing_words(), None);
        let refused = ReadOutcome::Refused(SwapReadRefusal::UnsupportedRequest("exact-out"));
        assert_eq!(refused.missing_words(), None);
    }
}
