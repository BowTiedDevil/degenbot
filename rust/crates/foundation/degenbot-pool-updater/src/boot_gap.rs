//! The boot-gap contract: the small-gap promise a warm start makes, as data,
//! with ONE admission seam.
//!
//! A bot that starts while a continuous pool updater is active loads the
//! liquidity maps from the freshest committed state and closes only the blocks
//! the tip advanced between that commit and its own subscribe boundary (the
//! measured warm-start span is two blocks). The negative half of that promise
//! is what this module states: a boot whose span is NOT small is a RECOVERY
//! wearing a warm start's face, and it must say so before it spends the span.
//!
//! The seam is the seed/backfill boundary — the one place holding both the
//! committed seed `S` and the boundary `W` it would load to — and the policy is
//! one enum, so the candidate policies are one match arm apart:
//!
//! - [`BootGapPolicy::Declared`] — a declared bound, loud beyond it (the
//!   prototype's default; option (i) is the same arm with the bound set to the
//!   measured tip advance);
//! - [`BootGapPolicy::AwaitFreshness`] — the load proceeds and the strategies
//!   stay unarmed (option (iii): the arming gate, not a load-time catch-up);
//! - [`BootGapPolicy::RecoveryOverride`] — an explicit operator declaration
//!   (option (iv)): the span is accepted AND classified as recovery.
//!
//! Every refusal names the span, `S`, `W`, the family whose clock chose `S` (the
//! `min()` cause) and the inflation path, because the span alone is derivable:
//! `span = W - S`, `S = min(family clocks)`, and the two ways it grows are a
//! slow subscribe (a large `W`) and a stalled or never-started family (a small
//! `S`).

/// The declared small-gap bound, in blocks: the measured warm-start span (two
/// blocks) at four-times headroom. One constant, so a retuned bound is a policy
/// value rather than a new rule.
pub const DEFAULT_MAX_BOOT_GAP: u64 = 8;

/// The explicit operator override for a span beyond the declared bound: a
/// declaration on the boot's own command line, never silence.
pub const BOOT_GAP_OVERRIDE_FLAG: &str = "--boot-gap-override";

/// The environment-variable spelling of the same explicit override: the env
/// name of the typed `boot.gap_override` config key, read by the config loader
/// (this crate reads no environment).
pub const BOOT_GAP_OVERRIDE_ENV: &str = "DEGENBOT_BOOT_GAP_OVERRIDE";

/// The label a folded seed states as its clock's family: a snapshot load has
/// already reduced the per-family clocks, so the `min()` cause is no longer
/// separable at the resume boundary.
pub const FOLDED_SEED_FAMILY: &str = "the folded snapshot seed (min V3/V4)";

/// One family's committed clock: the block its map state was last committed at,
/// named by the family the seed read it from (`uniswap_v3`, `uniswap_v4`, or the
/// folded `min(V3, V4)` seed a snapshot load already reduced).
///
/// `None` is a family that has committed no block at all — the load starts it at
/// block 1, which is the widest span there is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FamilyClock {
    /// The family (`exchanges.name` slug, or the folded seed's own label).
    pub family: String,
    /// The committed block, `None` when this family has committed none.
    pub committed: Option<u64>,
}

impl FamilyClock {
    /// One family's clock at `committed`.
    #[must_use]
    pub fn new(family: impl Into<String>, committed: Option<u64>) -> Self {
        Self {
            family: family.into(),
            committed,
        }
    }
}

/// The clock set a boot-gap admission reads: one entry per family the load's
/// span depends on.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BootClocks {
    families: Vec<FamilyClock>,
}

/// The fold an admission derives from a clock set: the seed the `min()` chose,
/// the family that chose it, and the freshest clock it is judged against.
#[derive(Debug, Clone, PartialEq, Eq)]
struct FoldedClocks {
    committed: Option<u64>,
    chosen_by: Option<String>,
    freshest: Option<(String, u64)>,
    unseeded: Option<String>,
}

impl BootClocks {
    /// The clock set over the families a load's span depends on.
    #[must_use]
    pub const fn new(families: Vec<FamilyClock>) -> Self {
        Self { families }
    }

    /// The clock set of a seed already folded to one number — the snapshot
    /// load's `S = min(V3, V4)`, which is the only seed a resume boundary
    /// carries.
    ///
    /// `None` is the cold-start path: no map was loaded from committed state, so
    /// there is no warm-start promise to keep and no span to judge.
    #[must_use]
    pub fn folded(seed: Option<u64>) -> Self {
        Self {
            families: seed.map_or_else(Vec::new, |seed| {
                vec![FamilyClock::new(FOLDED_SEED_FAMILY, Some(seed))]
            }),
        }
    }

    /// The families in the set, in the caller's order.
    #[must_use]
    pub fn families(&self) -> &[FamilyClock] {
        &self.families
    }

    /// Whether the set names no clock at all (the cold-start path).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.families.is_empty()
    }

    fn fold(&self) -> FoldedClocks {
        let unseeded = self
            .families
            .iter()
            .find(|clock| clock.committed.is_none())
            .map(|clock| clock.family.clone());
        let mut committed: Option<u64> = None;
        let mut chosen_by: Option<String> = None;
        let mut freshest: Option<(String, u64)> = None;
        for clock in &self.families {
            let Some(block) = clock.committed else {
                continue;
            };
            if committed.is_none_or(|seed| block < seed) {
                committed = Some(block);
                chosen_by = Some(clock.family.clone());
            }
            if freshest.as_ref().is_none_or(|(_, newest)| block > *newest) {
                freshest = Some((clock.family.clone(), block));
            }
        }
        FoldedClocks {
            committed,
            chosen_by,
            freshest,
            unseeded,
        }
    }
}

/// Where an explicit operator override came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverrideSource {
    /// The command-line flag (see [`BOOT_GAP_OVERRIDE_FLAG`]).
    Flag,
    /// The environment variable (see [`BOOT_GAP_OVERRIDE_ENV`]).
    Env,
}

impl OverrideSource {
    /// The argument an operator passes for this override.
    #[must_use]
    pub const fn declared_by(self) -> &'static str {
        match self {
            Self::Flag => BOOT_GAP_OVERRIDE_FLAG,
            Self::Env => BOOT_GAP_OVERRIDE_ENV,
        }
    }
}

/// What a boot does with the span its seed states.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BootGapPolicy {
    /// A declared bound, loud beyond it: a wider span is refused before any
    /// block is fetched.
    Declared {
        /// The widest span this boot accepts as a warm start.
        max_gap: u64,
    },
    /// The load proceeds, and the strategies stay unarmed until the freshness
    /// gate sees every declared input current (option (iii)'s classification).
    AwaitFreshness {
        /// The widest span this boot still calls a warm start.
        max_gap: u64,
    },
    /// The operator declared the span explicitly: the load proceeds classified
    /// as recovery (option (iv)), and the classification names the argument.
    RecoveryOverride {
        /// The argument that declared it.
        declared_by: OverrideSource,
    },
}

impl Default for BootGapPolicy {
    fn default() -> Self {
        Self::Declared {
            max_gap: DEFAULT_MAX_BOOT_GAP,
        }
    }
}

impl BootGapPolicy {
    /// The span this policy still calls a warm start; `None` when the policy
    /// declares no bound (an explicit recovery accepts every span).
    #[must_use]
    pub const fn bound(self) -> Option<u64> {
        match self {
            Self::Declared { max_gap } | Self::AwaitFreshness { max_gap } => Some(max_gap),
            Self::RecoveryOverride { .. } => None,
        }
    }

    /// Judge one boot's span against this policy.
    ///
    /// # Errors
    ///
    /// [`BootGapRefusal`] when a bounded policy sees a span beyond its bound; the
    /// refusal names the span, `S`, `W`, the `min()` clock and the inflation
    /// path.
    pub fn admit(&self, clocks: &BootClocks, tip: u64) -> Result<BootGapReading, BootGapRefusal> {
        if clocks.is_empty() {
            return Ok(BootGapReading {
                span: 0,
                committed: None,
                tip,
                chosen_by: None,
                inflation: None,
                disposition: BootGapDisposition::ColdStart,
            });
        }
        let yardstick = self.bound().unwrap_or(DEFAULT_MAX_BOOT_GAP);
        let fold = clocks.fold();
        let seed = fold.committed.filter(|_| fold.unseeded.is_none());
        let span = tip.saturating_sub(seed.unwrap_or(0));
        let inflation = classify(&fold, tip, yardstick);
        let disposition = match *self {
            Self::Declared { max_gap } if span > max_gap => {
                return Err(BootGapRefusal {
                    reading: Box::new(BootGapReading {
                        span,
                        committed: seed,
                        tip,
                        chosen_by: fold.chosen_by,
                        inflation,
                        disposition: BootGapDisposition::Refused { max_gap },
                    }),
                    max_gap,
                });
            }
            Self::Declared { .. } => BootGapDisposition::Warm,
            Self::AwaitFreshness { max_gap } => {
                if span > max_gap {
                    BootGapDisposition::Unarmed
                } else {
                    BootGapDisposition::Warm
                }
            }
            Self::RecoveryOverride { declared_by } => {
                if span > yardstick {
                    BootGapDisposition::Recovery { declared_by }
                } else {
                    BootGapDisposition::Warm
                }
            }
        };
        Ok(BootGapReading {
            span,
            committed: seed,
            tip,
            chosen_by: fold.chosen_by,
            inflation,
            disposition,
        })
    }
}

/// The inflation path a span beyond the bound names: the two ways `W - S` grows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BootGapInflation {
    /// A family has committed no block: the load would start it at block 1, so
    /// the span is the whole chain.
    Unseeded {
        /// The family with no committed block.
        family: String,
    },
    /// The `min()` clock is a stalled family's: the span is that family's
    /// deficit against the freshest family, not the tip advance.
    StalledFamily {
        /// The family whose clock chose `S`.
        laggard: String,
        /// The freshest family clock in the same set.
        freshest: String,
        /// How far the laggard trails that freshest clock.
        behind_blocks: u64,
    },
    /// Every family's clock trails the tip: the span is the tip's own advance
    /// since the last commit — a slow subscribe when it is small, a cold or
    /// stale database when it is not.
    EveryClockBehind {
        /// How far the freshest family clock trails the tip.
        behind_blocks: u64,
    },
}

impl std::fmt::Display for BootGapInflation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unseeded { family } => write!(
                f,
                "{family} has committed no block at all, so the load would start it at block 1"
            ),
            Self::StalledFamily {
                laggard,
                freshest,
                behind_blocks,
            } => write!(
                f,
                "the min() clock chose {laggard}, which trails the freshest family {freshest} by {behind_blocks} blocks — a stalled family inflated the span"
            ),
            Self::EveryClockBehind { behind_blocks } => write!(
                f,
                "every family's clock trails the tip by {behind_blocks} blocks — the tip advanced since the last commit (a slow subscribe), or the database is cold or stale"
            ),
        }
    }
}

/// What the admission decided a boot's span IS.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BootGapDisposition {
    /// No map was loaded from committed state: no warm-start promise, no span.
    ColdStart,
    /// The span is within the policy's bound: the load proceeds as a warm start.
    Warm,
    /// The span is beyond the bound and the policy loads anyway, unarmed.
    Unarmed,
    /// The span is beyond the bound and an operator declared it: recovery work.
    Recovery {
        /// The argument that declared it.
        declared_by: OverrideSource,
    },
    /// The span is beyond the bound: refused before any block is fetched.
    Refused {
        /// The bound the span exceeded.
        max_gap: u64,
    },
}

/// One boot's gap, read and judged: the numbers the contract is stated in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootGapReading {
    /// The blocks the load would touch, `W - S` by construction.
    pub span: u64,
    /// The committed seed `S` the `min()` clock chose, `None` for an unseeded
    /// family set.
    pub committed: Option<u64>,
    /// The boundary `W` the load would close to (the WS link block, or the block
    /// a run would advance to).
    pub tip: u64,
    /// The family whose clock chose `S`.
    pub chosen_by: Option<String>,
    /// The inflation path, when the span is beyond the yardstick.
    pub inflation: Option<BootGapInflation>,
    /// What the policy decided.
    pub disposition: BootGapDisposition,
}

impl BootGapReading {
    /// Whether this boot keeps the small-gap promise.
    #[must_use]
    pub const fn is_warm(&self) -> bool {
        matches!(
            self.disposition,
            BootGapDisposition::Warm | BootGapDisposition::ColdStart
        )
    }

    /// The seed `S` as the reading states it (an unseeded set reads as block 0).
    #[must_use]
    pub fn seed(&self) -> u64 {
        self.committed.unwrap_or(0)
    }
}

impl std::fmt::Display for BootGapReading {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let chosen = self.chosen_by.as_deref().map_or_else(
            || "no clock".to_string(),
            |family| format!("chose {family}"),
        );
        let numbers = format!(
            "span={} blocks (S={}, W={}, the min() clock {chosen})",
            self.span,
            self.seed(),
            self.tip
        );
        match self.disposition {
            BootGapDisposition::ColdStart => write!(
                f,
                "boot gap: cold start — no committed seed and no backfill span to check (W={})",
                self.tip
            ),
            BootGapDisposition::Warm => write!(f, "boot gap: warm start, {numbers}"),
            BootGapDisposition::Unarmed => write!(
                f,
                "boot gap: {numbers} — beyond the small-gap bound; the load proceeds UNARMED until the freshness gate sees every declared input current"
            ),
            BootGapDisposition::Recovery { declared_by } => write!(
                f,
                "boot gap: {numbers} — DECLARED recovery, not a warm start: the explicit {} override accepted this span",
                declared_by.declared_by()
            ),
            BootGapDisposition::Refused { max_gap } => write!(
                f,
                "boot gap: {numbers} — beyond the declared {max_gap}-block small-gap bound"
            ),
        }
    }
}

/// The loud refusal: a boot whose span is beyond the declared bound, with the
/// numbers and the inflation path that produced it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootGapRefusal {
    /// The judged boot (boxed: the refusal travels as a typed error value).
    pub reading: Box<BootGapReading>,
    /// The bound the span exceeded.
    pub max_gap: u64,
}

impl std::fmt::Display for BootGapRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let path = self.reading.inflation.as_ref().map_or_else(
            || "the span exceeds the declared bound".to_string(),
            ToString::to_string,
        );
        write!(
            f,
            "boot gap contract: {} — {path}; bring the pool updater to the tip first, or declare the recovery explicitly with {BOOT_GAP_OVERRIDE_FLAG} / {BOOT_GAP_OVERRIDE_ENV}",
            self.reading
        )
    }
}

impl std::error::Error for BootGapRefusal {}

fn classify(fold: &FoldedClocks, tip: u64, yardstick: u64) -> Option<BootGapInflation> {
    if let Some(family) = fold.unseeded.clone() {
        return Some(BootGapInflation::Unseeded { family });
    }
    let seed = fold.committed?;
    let (freshest_family, freshest_block) = fold.freshest.clone()?;
    if tip.saturating_sub(seed) <= yardstick {
        return None;
    }
    if freshest_block > seed && tip.saturating_sub(freshest_block) <= yardstick {
        return Some(BootGapInflation::StalledFamily {
            laggard: fold
                .chosen_by
                .clone()
                .unwrap_or_else(|| freshest_family.clone()),
            freshest: freshest_family,
            behind_blocks: freshest_block.saturating_sub(seed),
        });
    }
    Some(BootGapInflation::EveryClockBehind {
        behind_blocks: tip.saturating_sub(freshest_block),
    })
}

#[cfg(test)]
#[expect(clippy::expect_used)]
mod tests {
    use super::*;

    fn clocks(v3: Option<u64>, v4: Option<u64>) -> BootClocks {
        BootClocks::new(vec![
            FamilyClock::new("uniswap_v3", v3),
            FamilyClock::new("uniswap_v4", v4),
        ])
    }

    #[test]
    fn a_span_within_the_declared_bound_warms() {
        let reading = BootGapPolicy::default()
            .admit(&clocks(Some(26_565_498), Some(26_565_499)), 26_565_500)
            .expect("a two-block tip advance is the measured warm start");
        assert_eq!(reading.span, 2);
        assert_eq!(reading.committed, Some(26_565_498));
        assert_eq!(reading.tip, 26_565_500);
        assert_eq!(reading.chosen_by.as_deref(), Some("uniswap_v3"));
        assert_eq!(reading.inflation, None);
        assert!(reading.is_warm());
        assert_eq!(reading.disposition, BootGapDisposition::Warm);
    }

    #[test]
    fn a_span_beyond_the_bound_refuses_and_names_the_inflation_path() {
        let error = BootGapPolicy::default()
            .admit(&clocks(Some(1_000), Some(1_000)), 28_781)
            .expect_err("a 27_781-block span is the recovery case, not a warm start");
        assert_eq!(error.reading.span, 27_781);
        assert_eq!(error.max_gap, DEFAULT_MAX_BOOT_GAP);
        assert_eq!(
            error.reading.inflation,
            Some(BootGapInflation::EveryClockBehind {
                behind_blocks: 27_781
            })
        );
        let text = error.to_string();
        for named in [
            "27781",
            "S=1000",
            "W=28781",
            "cold or stale",
            BOOT_GAP_OVERRIDE_ENV,
        ] {
            assert!(text.contains(named), "{named} missing from {text}");
        }
    }

    #[test]
    fn a_stalled_family_is_the_named_min_cause() {
        let error = BootGapPolicy::default()
            .admit(&clocks(Some(1_000), Some(2_700)), 2_702)
            .expect_err("the min() clock chose the stalled family");
        assert_eq!(
            error.reading.inflation,
            Some(BootGapInflation::StalledFamily {
                laggard: "uniswap_v3".to_string(),
                freshest: "uniswap_v4".to_string(),
                behind_blocks: 1_700,
            })
        );
        assert_eq!(error.reading.chosen_by.as_deref(), Some("uniswap_v3"));
        let text = error.to_string();
        for named in ["the min() clock chose uniswap_v3", "uniswap_v4", "1700"] {
            assert!(text.contains(named), "{named} missing from {text}");
        }
    }

    #[test]
    fn an_unseeded_family_is_named_as_the_whole_distance() {
        let error = BootGapPolicy::default()
            .admit(&clocks(Some(2_000), None), 2_100)
            .expect_err("a family with no committed block starts at block 1");
        assert_eq!(error.reading.span, 2_100);
        assert_eq!(
            error.reading.inflation,
            Some(BootGapInflation::Unseeded {
                family: "uniswap_v4".to_string()
            })
        );
    }

    #[test]
    fn an_explicit_override_proceeds_and_names_the_argument() {
        let reading = BootGapPolicy::RecoveryOverride {
            declared_by: OverrideSource::Env,
        }
        .admit(&clocks(Some(1_000), Some(1_000)), 28_781)
        .expect("an explicit declaration accepts the span");
        assert_eq!(
            reading.disposition,
            BootGapDisposition::Recovery {
                declared_by: OverrideSource::Env
            }
        );
        let text = reading.to_string();
        assert!(text.contains("DECLARED recovery"), "{text}");
        assert!(text.contains(BOOT_GAP_OVERRIDE_ENV), "{text}");
    }

    #[test]
    fn an_unarmed_policy_loads_and_holds_the_strategies() {
        let reading = BootGapPolicy::AwaitFreshness {
            max_gap: DEFAULT_MAX_BOOT_GAP,
        }
        .admit(&clocks(Some(1_000), Some(1_000)), 28_781)
        .expect("option (iii) loads and classifies");
        assert_eq!(reading.disposition, BootGapDisposition::Unarmed);
        assert!(!reading.is_warm());
        assert!(reading.to_string().contains("UNARMED"));
    }

    #[test]
    fn a_cold_start_has_no_span_to_judge() {
        let reading = BootGapPolicy::default()
            .admit(&BootClocks::folded(None), 28_781)
            .expect("no committed seed means no warm-start promise");
        assert_eq!(reading.disposition, BootGapDisposition::ColdStart);
        assert!(reading.is_warm());
    }

    #[test]
    fn a_folded_seed_still_states_the_span_and_the_tip_advance() {
        let error = BootGapPolicy::default()
            .admit(&BootClocks::folded(Some(1_000)), 2_000)
            .expect_err("a folded seed beyond the bound still refuses");
        assert_eq!(error.reading.span, 1_000);
        assert_eq!(error.reading.chosen_by.as_deref(), Some(FOLDED_SEED_FAMILY));
        assert_eq!(
            error.reading.inflation,
            Some(BootGapInflation::EveryClockBehind {
                behind_blocks: 1_000
            })
        );
    }
}
