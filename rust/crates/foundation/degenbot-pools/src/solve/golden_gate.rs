//! The two-sided golden replay gate: the single owner of the
//! concentrated-liquidity golden-gate correctness contract.
//!
//! One implementation of the rules every consumer of a capture replay
//! shares: the owning integration tests
//! (`tests/concentrated_liquidity_golden_replay.rs`) that gate the committed
//! corpora, and the solver-lab replay's measurement/readout pass, whose
//! over-shoot-only golden regeneration classifies through the same verdict.
//! No consumer carries its own copy of the tolerances or the comparison.
//!
//! The contract mirrors the solver's "never under-shoot the fine-grid
//! oracle" guarantee at a diagnostic epsilon:
//!
//! - under-shoot of the exact-wei golden profit is bounded by a relative
//!   tolerance (see [`under_shoot_tolerance`]);
//! - over-shoot beyond [`OVER_SHOOT_TOLERANCE_WEI`] is a hard failure — the
//!   golden is the recorded exact result, so a solver exceeding it is either
//!   phantom profit (claiming profit that does not exist) or a stale golden
//!   needing regeneration. Never silent.
//! - the solve is pure integer math, so repeated runs must agree;
//! - a null golden marks a gate-skipped capture: production answered
//!   "nothing" for this pool state (the envelope bound fell below the
//!   floor), so the row is reconciled out of the gate and reported as
//!   telemetry, never failed against the gateless replay.
//!
//! Feature-gated beside the fixture machinery it evaluates (ADR-084 D3): the
//! C-build dependency stays out of every default dependency tree, and the
//! test lanes that own the corpora enable the feature explicitly.

// Misuse here is fatal by design: a malformed recorded golden is fixture
// corruption, so the parse panics with the field name instead of silently
// dropping a row out of a correctness gate (matches the fixture reader's
// convention).
#![expect(clippy::panic)]

use alloy::primitives::U256;
use serde_json::Value;

/// Relative under-shoot tolerance: a replay may under-shoot by at most
/// `golden_profit / UNDER_SHOOT_RELATIVE_DENOM` (1e-12 relative), so a small
/// golden is held to the same relative precision as a large one.
pub(crate) const UNDER_SHOOT_RELATIVE_DENOM: u128 = 1_000_000_000_000;

/// Legacy absolute wei figure kept for solver-lab report labels; the gate
/// itself classifies under-shoot by the relative tolerance above.
pub const PROFIT_EPS: u128 = 100_000;

/// Any over-shoot beyond this few-wei rounding tolerance is a hard failure.
pub const OVER_SHOOT_TOLERANCE_WEI: u128 = 8;

/// The maximum allowed under-shoot for a golden profit.
#[must_use]
pub fn under_shoot_tolerance(golden_profit: U256) -> U256 {
    golden_profit / U256::from(UNDER_SHOOT_RELATIVE_DENOM)
}

/// A replayed solution in gate terms: the solver's chosen input and the
/// per-hop outputs it reports.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplaySolution {
    pub optimal_input: U256,
    pub hop_outputs: Vec<U256>,
}

/// The signed net profit of a replay: a non-negative gain or a real loss,
/// kept distinct so a losing replay cannot read as break-even.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplayProfit {
    /// Final output at or above the input.
    Gain(U256),
    /// Final output below the input.
    Loss(U256),
}

impl ReplaySolution {
    /// The replayed net profit: final hop output minus input, preserving the
    /// sign instead of saturating a loss to zero.
    #[must_use]
    pub fn profit(&self) -> ReplayProfit {
        let final_output = self.hop_outputs.last().copied().unwrap_or(U256::ZERO);
        if final_output >= self.optimal_input {
            ReplayProfit::Gain(final_output - self.optimal_input)
        } else {
            ReplayProfit::Loss(self.optimal_input - final_output)
        }
    }
}

/// The recorded golden for one capture row, reduced to what the gate
/// compares: the recorded optimal input and the golden net profit (final hop
/// output minus that input, saturating at zero).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GoldenOutcome {
    pub optimal_input: U256,
    pub profit: U256,
}

/// The gate's verdict for one capture row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GateVerdict {
    /// Null golden: gate-skipped capture, reconciled out of the gate
    /// (non-failing; callers surface the ungated replay profit as
    /// false-skip telemetry).
    GateSkipped,
    /// Both profit directions within tolerance.
    Within {
        under: U256,
        over: U256,
        input_delta: U256,
    },
    /// Under-shoot past [`under_shoot_tolerance`]: the search lost profit vs
    /// the recorded optimum. Hard failure.
    UnderShoot {
        under: U256,
        over: U256,
        input_delta: U256,
    },
    /// Over-shoot past [`OVER_SHOOT_TOLERANCE_WEI`] — under-shoot is zero
    /// whenever this fires, so it is the only regeneration-eligible shape.
    /// Hard failure: phantom profit or a stale golden.
    OverShoot {
        under: U256,
        over: U256,
        input_delta: U256,
    },
    /// The replay produced no solution but a golden is recorded. Hard
    /// failure.
    MissingResult,
    /// The replay lost money against its own input. Hard failure, distinct
    /// from an under-shoot against the golden.
    NegativeProfit {
        /// The magnitude of the replay's loss.
        loss: U256,
    },
}

impl GateVerdict {
    /// Whether this verdict fails the gate.
    #[must_use]
    pub fn is_gate_failure(&self) -> bool {
        matches!(
            self,
            Self::UnderShoot { .. }
                | Self::OverShoot { .. }
                | Self::MissingResult
                | Self::NegativeProfit { .. }
        )
    }

    /// The compared deltas (`under`, `over`, `input_delta`) when a replay
    /// result was compared against a recorded golden; `None` for the verdicts
    /// that never compare (gate-skipped, missing result).
    #[must_use]
    pub fn deltas(&self) -> Option<(&U256, &U256, &U256)> {
        match self {
            Self::Within {
                under,
                over,
                input_delta,
            }
            | Self::UnderShoot {
                under,
                over,
                input_delta,
            }
            | Self::OverShoot {
                under,
                over,
                input_delta,
            } => Some((under, over, input_delta)),
            Self::GateSkipped | Self::MissingResult | Self::NegativeProfit { .. } => None,
        }
    }
}

/// Parse a capture row's `golden` field into the gate's terms.
///
/// `None` when the field is absent or JSON null — a gate-skipped capture.
///
/// # Panics
///
/// Panics when a present golden is malformed (a missing field, a string outside
/// ruint's `FromStr` domain — including a padded one, which this door never
/// trimmed — or a non-array `hop_outputs`): fixture corruption is unrecoverable
/// for a correctness gate.
#[must_use]
pub fn parse_golden(golden: Option<&Value>) -> Option<GoldenOutcome> {
    let v = golden?;
    if v.is_null() {
        return None;
    }
    // The strict reader owns ruint's `FromStr` domain — the old bare `.parse()`
    // this door had: 0x hex, 0o octal, 0b binary, else decimal, and NO outer
    // trim, so a padded spelling panics exactly as it did. It also owns the
    // digit-free rule: ruint reads a bare `""` as zero and skips `_`
    // separators, so a bare `.parse()` would pin a zero-profit golden — the one
    // golden every solve passes.
    let optimal_text = v
        .get("optimal_input")
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("golden optimal_input is missing or not a string"));
    let optimal_input: U256 = degenbot_core::hex_utils::parse_prefixed_quantity(optimal_text)
        .unwrap_or_else(|e| panic!("golden optimal_input does not parse as U256 ({e})"));
    let hop_outputs: Vec<U256> = v
        .get("hop_outputs")
        .and_then(Value::as_array)
        .unwrap_or_else(|| panic!("golden hop_outputs is missing or not an array"))
        .iter()
        .map(|x| {
            let s = x
                .as_str()
                .unwrap_or_else(|| panic!("golden hop_outputs entry is not a string"));
            degenbot_core::hex_utils::parse_prefixed_quantity::<U256>(s).unwrap_or_else(|e| {
                panic!("golden hop_outputs entry {s:?} does not parse as U256 ({e})")
            })
        })
        .collect();
    let final_output = hop_outputs
        .last()
        .copied()
        .unwrap_or_else(|| panic!("golden hop_outputs must not be empty"));
    if final_output < optimal_input {
        panic!(
            "golden final hop output {final_output} is below optimal_input {optimal_input} (negative profit)"
        );
    }
    let profit = final_output - optimal_input;
    if profit.is_zero() {
        panic!("golden profit must be positive, not a zero golden");
    }
    Some(GoldenOutcome {
        optimal_input,
        profit,
    })
}

/// Whether the ungated replay found profit the gate declined to solve — the
/// null-golden reconciliation volume callers surface as false-skip
/// telemetry.
#[must_use]
pub fn replay_profitable(replay: &ReplaySolution) -> bool {
    !replay.optimal_input.is_zero()
        && matches!(replay.profit(), ReplayProfit::Gain(gain) if !gain.is_zero())
}

/// Compare the replayed profit against the recorded golden in both
/// directions. The under-shoot and over-shoot deltas are mutually exclusive
/// by construction (one side is always zero), so an
/// [`GateVerdict::OverShoot`] verdict always carries `under == 0` and is the
/// only shape regeneration may refresh.
#[must_use]
pub fn classify(golden: Option<&GoldenOutcome>, replay: Option<&ReplaySolution>) -> GateVerdict {
    let Some(g) = golden else {
        return GateVerdict::GateSkipped;
    };
    let Some(r) = replay else {
        return GateVerdict::MissingResult;
    };
    let replay_profit = match r.profit() {
        ReplayProfit::Gain(profit) => profit,
        ReplayProfit::Loss(loss) => return GateVerdict::NegativeProfit { loss },
    };
    let under = g.profit.saturating_sub(replay_profit);
    let over = replay_profit.saturating_sub(g.profit);
    let input_delta = if r.optimal_input >= g.optimal_input {
        r.optimal_input - g.optimal_input
    } else {
        g.optimal_input - r.optimal_input
    };
    if under > under_shoot_tolerance(g.profit) {
        GateVerdict::UnderShoot {
            under,
            over,
            input_delta,
        }
    } else if over > U256::from(OVER_SHOOT_TOLERANCE_WEI) {
        GateVerdict::OverShoot {
            under,
            over,
            input_delta,
        }
    } else {
        GateVerdict::Within {
            under,
            over,
            input_delta,
        }
    }
}

/// The solve is pure integer math: every repetition must agree, and a rep
/// that yields nothing while another solves is disagreement. An empty slice
/// is vacuously consistent.
#[must_use]
pub fn results_consistent(reps: &[Option<ReplaySolution>]) -> bool {
    let Some(first) = reps.first() else {
        return true;
    };
    reps.iter().all(|r| r == first)
}

#[cfg(test)]
#[expect(clippy::expect_used)]
mod tests {
    use super::{classify, parse_golden, GateVerdict, GoldenOutcome, ReplayProfit, ReplaySolution};
    use alloy::primitives::U256;
    use serde_json::{json, Value};

    #[test]
    fn negative_replay_profit_is_distinct_from_break_even() {
        let golden = GoldenOutcome {
            optimal_input: U256::from(1_000u64),
            profit: U256::from(1_000_000u64),
        };
        let losing = ReplaySolution {
            optimal_input: U256::from(1_000u64),
            hop_outputs: vec![U256::from(900u64)],
        };
        assert_eq!(losing.profit(), ReplayProfit::Loss(U256::from(100u64)));
        assert_eq!(
            classify(Some(&golden), Some(&losing)),
            GateVerdict::NegativeProfit {
                loss: U256::from(100u64)
            }
        );
        let break_even = ReplaySolution {
            optimal_input: U256::from(1_000u64),
            hop_outputs: vec![U256::from(1_000u64)],
        };
        assert_eq!(break_even.profit(), ReplayProfit::Gain(U256::ZERO));
        assert!(matches!(
            classify(Some(&golden), Some(&break_even)),
            GateVerdict::UnderShoot { .. }
        ));
    }

    /// The digit-free family at the golden door. The module's contract is
    /// panic-on-malformed, so a digit-free body PANICS instead of pinning a
    /// zero-profit golden: ruint reads `""` as zero and skips `_` separators,
    /// and a zero golden is one every solve passes.
    #[test]
    fn the_golden_door_refuses_empty_bodies_in_every_spelling() {
        for doc in [
            json!({ "optimal_input": "", "hop_outputs": ["1"] }),
            json!({ "optimal_input": "  ", "hop_outputs": ["1"] }),
            json!({ "optimal_input": "0x", "hop_outputs": ["1"] }),
            json!({ "optimal_input": "_", "hop_outputs": ["1"] }),
            json!({ "optimal_input": "1", "hop_outputs": [""] }),
            json!({ "optimal_input": "1", "hop_outputs": ["0x"] }),
            json!({ "optimal_input": "1", "hop_outputs": ["__"] }),
        ] {
            let caught =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| parse_golden(Some(&doc))));
            assert!(
                caught.is_err(),
                "a malformed golden {doc} must panic, not pin zero profit"
            );
        }

        // A padding-free spelling in ruint's `FromStr` domain — the old bare
        // `.parse()` this door had, which never trimmed — reads; a PADDED one
        // panics exactly as it did (and so did the empty body above).
        let hexed = json!({ "optimal_input": "0x28", "hop_outputs": ["0x64", "0x8c"] });
        let golden = parse_golden(Some(&hexed)).expect("a hex golden parses");
        assert_eq!(golden.optimal_input, U256::from(40u64));
        assert_eq!(golden.profit, U256::from(100u64));
        // The octal and binary spellings of the same domain must read too — a
        // future re-narrowing to decimal-only would fail here: 0o50 == 0x28 == 40
        // and 0o144 == 0x64 == 100.
        for (input, output) in [("0o50", "0o144"), ("0b101000", "0b1100100")] {
            let doc = json!({ "optimal_input": input, "hop_outputs": [output] });
            let caught =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| parse_golden(Some(&doc))));
            let golden = caught
                .expect("an octal/binary golden reads, not panics")
                .expect("a readable golden");
            assert_eq!(golden.optimal_input, U256::from(40u64), "{input:?}");
            assert_eq!(golden.profit, U256::from(60u64), "{output:?}");
        }

        for padded in [" 40 ", "40 ", " 0x28 "] {
            let doc = json!({ "optimal_input": padded, "hop_outputs": ["140"] });
            let caught =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| parse_golden(Some(&doc))));
            assert!(
                caught.is_err(),
                "padded golden input {padded:?} must panic, not pin profit"
            );
        }

        // Empty/losing/zero-profit goldens are fixture corruption, not zero.
        for doc in [
            json!({ "optimal_input": "40", "hop_outputs": [] }),
            json!({ "optimal_input": "140", "hop_outputs": ["100"] }),
            json!({ "optimal_input": "40", "hop_outputs": ["40"] }),
        ] {
            let caught =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| parse_golden(Some(&doc))));
            assert!(caught.is_err(), "malformed/zero golden {doc} must panic");
        }

        // The pinned readable case, and the two gate-skipped shapes.
        let doc = json!({ "optimal_input": "40", "hop_outputs": ["100", "140"] });
        let golden = parse_golden(Some(&doc)).expect("a readable golden parses");
        assert_eq!(golden.optimal_input, U256::from(40u64));
        assert_eq!(golden.profit, U256::from(100u64));
        assert!(parse_golden(None).is_none());
        assert!(parse_golden(Some(&Value::Null)).is_none());
    }
}
