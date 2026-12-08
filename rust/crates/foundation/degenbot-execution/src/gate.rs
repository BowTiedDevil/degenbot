//! The **Probe**/**Assess**/**Fee** parts of an `ExecutionAdapter` (ADR-025
//! D2) — declared *data* + value types, pyo3-free.
//!
//! Probe is declared data (which pre/post read-calls to snapshot). Assess is
//! the adapter's interpretation of the engine's typed
//! [`ExecutionObservation`]: economic success, gross profit, and diagnostics.
//! Fee is the *defaulted pricing half of Assess* — `net = gross −
//! gas × (base_fee_next + priority_fee)` is defined *in terms of* the pricing
//! policy, so it is not independently orderable. The built-in default is a
//! FIXED priority-fee floor; a foreign searcher may override it with an
//! absolute fee.
//!
//! The built-in assessment shapes ([`AssessRule::SumOfDeltas`] over declared
//! probe readings, [`AssessRule::ReturnData`] over the transaction's first
//! return word) are **defaults an adapter may ignore**. An adapter whose
//! contract reports profit another way — a bespoke event, its own receipt
//! struct, a credit-ledger read — overrides `ExecutionAdapter::assess` and
//! reuses [`ExecutionResult::price`] for the pricing half. That helper also
//! pins the terminal-status invariant, so a reverted observation prices to zero
//! gross and `passed = false` whatever the adapter decoded.

use alloy::primitives::{Address, Bytes, U256};
use thiserror::Error;

use crate::observation::{ExecutionObservation, ExecutionStatus};

/// A declared pre/post read to snapshot, before and after the opportunity's
/// transaction.
///
/// A probe is one of two **neutral executable** forms, and nothing here names a
/// protocol, token, pool manager, or adapter:
///
/// - [`ProbeSpec::Call`] — a contract call carrying its COMPLETE calldata (the
///   4-byte selector plus every ABI argument). The engine runs it as an
///   `eth_call`-shaped read to the declared callee and decodes its return data
///   as exactly one ABI word (32 bytes); any other length is an absent reading.
/// - [`ProbeSpec::NativeBalance`] — the native (ETH) balance of one declared
///   account, read from the journaled state layer directly. No call is
///   fabricated: the account *is* the thing observed.
///
/// The label is the only adapter-side vocabulary the engine sees; it exists for
/// diagnostics and for assessment evidence errors that name the probe.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ProbeSpec {
    /// A contract-call read: complete calldata to a declared callee.
    Call {
        /// A human label for diagnostics (`"CREDIT"`, `"WETH"`, `"USDC"`, …).
        label: String,
        /// The contract the read calls.
        to: Address,
        /// The complete calldata: the 4-byte selector plus its ABI arguments.
        data: Bytes,
    },
    /// A native-account balance read: the declared account's own ETH balance.
    NativeBalance {
        /// A human label for diagnostics (`"ETH"`, `"EXECUTOR_ETH"`, …).
        label: String,
        /// The account whose native balance is observed.
        account: Address,
    },
}

impl ProbeSpec {
    /// Declare a contract-call read: `data` is the complete calldata (selector
    /// plus ABI arguments), passed to the callee verbatim.
    #[must_use]
    pub fn call(label: impl Into<String>, to: Address, data: impl Into<Bytes>) -> Self {
        Self::Call {
            label: label.into(),
            to,
            data: data.into(),
        }
    }

    /// Declare a native-account balance read of `account`'s own ETH balance.
    #[must_use]
    pub fn native_balance(label: impl Into<String>, account: Address) -> Self {
        Self::NativeBalance {
            label: label.into(),
            account,
        }
    }

    /// The declared label — the diagnostic name of this probe.
    #[must_use]
    pub fn label(&self) -> &str {
        match self {
            Self::Call { label, .. } | Self::NativeBalance { label, .. } => label,
        }
    }
}

/// The declared probe list for a strategy.
pub type ProbeSpecs = Vec<ProbeSpec>;

/// A built-in assessment shape (ADR-025 D2).
///
/// These are defaults, not requirements: an adapter with its own evidence
/// shape overrides `ExecutionAdapter::assess` and never selects a rule here.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum AssessRule {
    /// `gross = Σ probe deltas` over the declared readings (`sum-of-deltas`).
    ///
    /// Every declared probe must carry a complete before/after reading; an
    /// unavailable read is [`AssessError::Evidence`], never a zero delta.
    #[default]
    SumOfDeltas,
    /// `gross = first 32-byte word of the transaction's return data`
    /// (`return-data`) — for a contract that reports its own profit figure.
    ReturnData,
}

/// Tuning knobs for the **Assess** gate: the built-in shape (if any) and the
/// minimum net profit a pass requires.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AssessOptions {
    /// The built-in assessment shape the default `assess` applies.
    pub rule: AssessRule,
    /// A minimum net-profit threshold (wei). `pass = net_profit ≥ threshold`.
    pub min_net_profit: U256,
}

impl Default for AssessOptions {
    fn default() -> Self {
        Self {
            rule: AssessRule::SumOfDeltas,
            min_net_profit: U256::ZERO,
        }
    }
}

impl AssessOptions {
    /// The built-in assessment: resolve an observation's evidence into gross
    /// profit with [`Self::rule`], then price it with `fee_policy` and the
    /// declared threshold.
    ///
    /// A reverted observation declines (`passed = false`, zero gross) while
    /// preserving the observed gas and base fee — the revert is evidence on the
    /// observation, not an assessment error. The short-circuit keeps a revert
    /// from failing on evidence the selected rule would otherwise require; the
    /// zero-gross/`passed = false` verdict itself is enforced by
    /// [`ExecutionResult::price`] for every assessment, custom ones included.
    /// Evidence the selected rule needs but the observation does not carry is
    /// [`AssessError::Evidence`].
    ///
    /// # Errors
    ///
    /// Returns [`AssessError`] when the observation lacks the evidence the
    /// selected rule requires.
    pub fn assess(
        &self,
        observation: &ExecutionObservation,
        fee_policy: &FeePolicy,
    ) -> Result<ExecutionResult, AssessError> {
        if observation.status == ExecutionStatus::Revert {
            return Ok(ExecutionResult::price(
                U256::ZERO,
                Vec::new(),
                observation,
                self.min_net_profit,
                fee_policy,
            ));
        }
        match self.rule {
            AssessRule::SumOfDeltas => {
                let deltas = observation
                    .probe_reads
                    .iter()
                    .map(|reading| {
                        reading.delta().ok_or_else(|| {
                            AssessError::evidence(format!(
                                "probe `{}` has no complete before/after reading",
                                reading.spec.label()
                            ))
                        })
                    })
                    .collect::<Result<Vec<i128>, AssessError>>()?;
                Ok(ExecutionResult::price(
                    ExecutionResult::deltas_to_gross(&deltas),
                    deltas,
                    observation,
                    self.min_net_profit,
                    fee_policy,
                ))
            }
            AssessRule::ReturnData => {
                let gross = observation.first_return_word().ok_or_else(|| {
                    AssessError::evidence(
                        "the return-data rule needs the transaction's first 32-byte return word",
                    )
                })?;
                Ok(ExecutionResult::price(
                    gross,
                    Vec::new(),
                    observation,
                    self.min_net_profit,
                    fee_policy,
                ))
            }
        }
    }
}

/// The **defaulted pricing half of Assess** (ADR-025 D2) — NOT a fifth seam.
///
/// `net = gross − gas×(base_fee_next + priority_fee)` is defined in terms of
/// the pricing policy, so pricing cannot be ordered independently of Assess. The
/// policy names exactly one pricing decision — the built-in FIXED priority-fee
/// floor ([`PRIORITY_FEE_FLOOR_WEI`], with its derivation recorded beside it) or a
/// fixed absolute priority fee the caller states. The two are distinct variants,
/// so a policy that names the floor carries no override for a caller to set and
/// have silently discarded.
///
/// There is no market-percentile pricing here. The TARGET_PROFIT_RATIO /
/// age-decay market fee is the strategy's `compute_priority_fee` (ADR-019 D4),
/// and the caller that runs it is the simulation's `price_gross`
/// (`degenbot_arbitrage::simulator`), reached only for a deployment that
/// selected `FeeSizing::MarketAware` — the built-in `CmdExecutorBinding` opts
/// its own deployment in (`cmd_executor.rs`), and a foreign deployment keeps
/// its adapter's Fee. This value type neither calls it nor stands in for it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FeePolicy {
    /// The built-in fixed priority-fee floor — the ONLY policy that selects it,
    /// so the floor is never a fallback for a policy that meant something else.
    #[default]
    BuiltinFloor,
    /// A fixed absolute priority fee (wei/gas) the caller states, replacing the
    /// floor for that caller. The figure is the fee: no flag can discard it.
    Fixed(u128),
}

/// Wei in one gwei (10^9) — the unit Ethereum quotations of base fees and
/// priority fees are stated in, and therefore the unit the built-in floor is
/// chosen in.
pub const WEI_PER_GWEI: u128 = 1_000_000_000;

/// The built-in priority-fee floor, in gwei.
///
/// This is the figure a reader chooses; `WEI_PER_GWEI` performs the unit
/// conversion into the wei/gas the pricing arithmetic consumes. The value is a
/// conservative floor rather than a market observation: the TARGET_PROFIT_RATIO
/// / age-decay computation is the strategy-side `compute_priority_fee`
/// (ADR-019 D4), which this value type does not call.
pub const PRIORITY_FEE_FLOOR_GWEI: u128 = 1;

/// The built-in priority-fee floor (wei/gas), derived as
/// `PRIORITY_FEE_FLOOR_GWEI * WEI_PER_GWEI`.
pub const PRIORITY_FEE_FLOOR_WEI: u128 = PRIORITY_FEE_FLOOR_GWEI * WEI_PER_GWEI;

impl FeePolicy {
    /// The built-in priority-fee floor (wei/gas) —
    /// `PRIORITY_FEE_FLOOR_WEI`: a fixed figure with the derivation recorded
    /// above, reaching no market data at all.
    #[must_use]
    pub const fn builtin_priority_fee() -> u128 {
        PRIORITY_FEE_FLOOR_WEI
    }

    /// Resolve the effective priority fee (wei/gas) this policy selects.
    ///
    /// The variant alone decides it: [`Self::BuiltinFloor`] reports the named
    /// constant, [`Self::Fixed`] reports the stated figure.
    #[must_use]
    pub const fn priority_fee(&self) -> u128 {
        match *self {
            Self::BuiltinFloor => Self::builtin_priority_fee(),
            Self::Fixed(fee) => fee,
        }
    }
}

/// Failure modes for Assess — the adapter could not interpret the observation.
///
/// This is *not* an economic decline: a decline is `Ok` with `passed = false`.
/// An error means the evidence an adapter's assessment requires is absent or
/// undecodable, so no verdict was reached. The engine treats it as a decline
/// carrying the reason; it never crashes the bot.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum AssessError {
    /// The observation does not carry the evidence this assessment needs.
    #[error("observation lacks required evidence: {0}")]
    Evidence(String),
    /// The evidence is present but could not be decoded.
    #[error("assessment decode failure: {0}")]
    Decode(String),
}

impl AssessError {
    /// Wrap an arbitrary message as an [`AssessError::Evidence`].
    #[must_use]
    pub fn evidence(msg: impl Into<String>) -> Self {
        Self::Evidence(msg.into())
    }

    /// Wrap an arbitrary message as an [`AssessError::Decode`].
    #[must_use]
    pub fn decode(msg: impl Into<String>) -> Self {
        Self::Decode(msg.into())
    }
}

/// The outcome of running a strategy's Assess/Fee parts over an observation —
/// the gross → net profit resolution plus the gate verdict.
///
/// This is the value type both the Rust `ExecutionAdapter` and a Python
/// consumer observe. **Amounts are integer fixed-point wei (never floats).**
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecutionResult {
    /// Gross profit (wei) before gas pricing.
    pub gross_profit: U256,
    /// Net profit (wei) after `gross − gas×(base_fee_next + priority_fee)`.
    pub net_profit: U256,
    /// Gas used by the execute call (un-inflated).
    pub gas_used: u64,
    /// The base fee of the next block (wei/gas).
    pub base_fee_next: u128,
    /// The priority fee (wei/gas) from the pricing policy.
    pub priority_fee: u128,
    /// Whether the gate passed (`net_profit ≥ min_net_profit`).
    pub passed: bool,
    /// Per-probe deltas (signed), the raw material a sum-of-deltas assessment
    /// consumed. Empty when the adapter's assessment used other evidence.
    pub deltas: Vec<i128>,
}

impl ExecutionResult {
    /// Price a gross-profit figure against the observation's gas and base fee
    /// with the fee policy — the pricing half every assessment shares,
    /// including a custom adapter-owned `assess`.
    ///
    /// # Terminal-status invariant
    ///
    /// A reverted observation prices to `gross_profit = 0`, `net_profit = 0`,
    /// and `passed = false`, whatever gross figure or evidence the caller
    /// decoded: a revert moved no value, so no payload bytes or emitted event
    /// can be profit. The observed `gas_used`, `base_fee_next`, and
    /// `priority_fee` facts are preserved for diagnostics. This lives in the
    /// shared helper — not in each assessment — so a custom `assess` cannot
    /// reintroduce an economic pass on a reverted transaction.
    ///
    /// On a successful observation, a genuine loss (gross below gas cost) is a
    /// *fail* with zero net, not a zero-profit pass: `checked_sub` keeps an
    /// underflow distinct from a true break-even (`net == 0`), which the default
    /// zero threshold passes.
    #[must_use]
    pub fn price(
        gross_profit: U256,
        deltas: Vec<i128>,
        observation: &ExecutionObservation,
        min_net_profit: U256,
        fee_policy: &FeePolicy,
    ) -> Self {
        let gas_used = observation.gas_used;
        let base_fee_next = observation.base_fee_next;
        let priority_fee = fee_policy.priority_fee();
        if !observation.succeeded() {
            return Self {
                gross_profit: U256::ZERO,
                net_profit: U256::ZERO,
                gas_used,
                base_fee_next,
                priority_fee,
                passed: false,
                deltas,
            };
        }
        let gas_cost =
            U256::from(gas_used) * (U256::from(base_fee_next) + U256::from(priority_fee));
        let (net_profit, passed) = match gross_profit.checked_sub(gas_cost) {
            Some(net) => (net, net >= min_net_profit),
            None => (U256::ZERO, false),
        };
        Self {
            gross_profit,
            net_profit,
            gas_used,
            base_fee_next,
            priority_fee,
            passed,
            deltas,
        }
    }

    /// `gross = Σ deltas` over the probe readings (after − before) — the
    /// built-in sum-of-deltas shape (ADR-025 D2). Negative deltas reduce gross;
    /// a net-negative sum floors at zero.
    #[must_use]
    pub fn deltas_to_gross(deltas: &[i128]) -> U256 {
        let sum: i128 = deltas.iter().sum();
        if sum >= 0 {
            U256::from(sum.unsigned_abs())
        } else {
            U256::ZERO
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{FeePolicy, PRIORITY_FEE_FLOOR_GWEI, PRIORITY_FEE_FLOOR_WEI, WEI_PER_GWEI};

    #[test]
    fn priority_fee_floor_is_a_named_constant_with_a_derivation() {
        let one_gwei_in_wei = 10u128.pow(9);
        assert_eq!(WEI_PER_GWEI, one_gwei_in_wei, "the gwei unit is 10^9 wei");
        assert_eq!(
            PRIORITY_FEE_FLOOR_WEI, one_gwei_in_wei,
            "the built-in floor is one gwei, stated in the wei/gas the pricing arithmetic uses"
        );
        assert_eq!(
            PRIORITY_FEE_FLOOR_WEI,
            PRIORITY_FEE_FLOOR_GWEI * WEI_PER_GWEI,
            "the wei figure is derived from the gwei figure by the unit conversion"
        );
        assert_eq!(
            FeePolicy::builtin_priority_fee(),
            PRIORITY_FEE_FLOOR_WEI,
            "the builtin accessor reports the named floor rather than a second literal"
        );
        assert_eq!(
            FeePolicy::default().priority_fee(),
            PRIORITY_FEE_FLOOR_WEI,
            "the default policy prices against the named floor"
        );
        assert_eq!(
            FeePolicy::Fixed(42).priority_fee(),
            42,
            "a stated fee is the fee, not a value a flag can discard"
        );
    }

    /// A policy names ONE pricing decision: the built-in floor, or a stated
    /// absolute fee. The floor policy carries no second, silently-ignored
    /// figure, so no caller can set an override the policy then discards.
    #[test]
    fn a_policy_that_names_the_floor_carries_no_override_to_ignore() {
        let defaulted = FeePolicy::default();
        assert_eq!(
            defaulted,
            FeePolicy::BuiltinFloor,
            "the default names the built-in floor"
        );
        assert_eq!(
            defaulted.priority_fee(),
            PRIORITY_FEE_FLOOR_WEI,
            "the floor is a constant: nothing about the block or the market moves it"
        );

        let stated = FeePolicy::Fixed(7_000_000_000);
        assert_ne!(
            stated, defaulted,
            "a stated fee is a different policy, not a knob on the floor's"
        );
        assert_eq!(
            stated.priority_fee(),
            7_000_000_000,
            "the stated fee, not the floor, is what the policy reports"
        );
        assert_ne!(stated.priority_fee(), PRIORITY_FEE_FLOOR_WEI);
    }
}
