use indexmap::IndexMap;

use super::RegistrationOutcome;

// ── The registration unit contract ──────────────────────────────────────────
//
// The per-path unit outcome, its summary counters, and the fold that relates
// them — the contract the pure-Rust driver and the Python registration
// pipeline both construct and assert against, beside the vocabulary and
// standings above.

/// The reason label one unit outcome records in the report's outcome
/// breakdown.
///
/// A bounded [`RegistrationOutcome`] tag is the normal label and the only
/// kind the V4 admission counters respond to; a driver may also record a
/// free-form label (an exception-derived tag it holds), which the fold
/// records verbatim and nothing else responds to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OutcomeLabel {
    /// A bounded vocabulary tag.
    Vocabulary(RegistrationOutcome),
    /// A free-form driver label, recorded verbatim.
    FreeForm(String),
}

impl OutcomeLabel {
    /// The string the breakdown records.
    #[must_use]
    pub fn as_label(&self) -> &str {
        match self {
            Self::Vocabulary(outcome) => outcome.as_str(),
            Self::FreeForm(label) => label,
        }
    }

    /// The label a driver tag names: its vocabulary member, or the tag
    /// itself as a free-form label. An unknown tag is never refused here —
    /// drivers hold exception-derived tags the vocabulary does not name.
    #[must_use]
    pub fn from_driver_tag(tag: &str) -> Self {
        RegistrationOutcome::from_tag(tag)
            .map_or_else(|| Self::FreeForm(tag.to_owned()), Self::Vocabulary)
    }
}

/// The per-path registration unit outcome — the one typed definition both
/// drivers construct and fold.
///
/// One unit = one candidate path = one terminal outcome. The unit-sequence
/// contract both drivers implement:
///
/// 1. a unit's preparation and registration stages answer EXACTLY ONE
///    outcome: a benign skip, a counted rejection, the benign cap stop, a
///    transient register failure, or a completed registration;
/// 2. the driver folds that outcome exactly once, through
///    [`PipelineReport::absorb`], before the next unit starts — the fold is
///    the only counter mutation, and the driver's own folded-unit count must
///    equal [`PipelineReport::units_folded`] when the crawl ends. A repeated
///    fold double-counts the unit; a dropped fold loses it — both surface as
///    a `units_folded` mismatch;
/// 3. the fold is total (every variant lands in a counter) and
///    order-independent (counters commute; the cap latches).
///
/// Units may run concurrently on fleet seats: they never mutate a report —
/// they return one of these, and the single-loop driver folds it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RegistrationUnitOutcome {
    /// A benign build/direction/admission skip.
    Skip {
        /// The reason label the breakdown records — a bounded refusal (the
        /// normal case, and the only kind the V4 admission counters respond
        /// to) or the driver's own free-form tag.
        label: OutcomeLabel,
        /// Whether the skip adds to `skip_count` (V4 admission refusals do
        /// not — they carry their own counters).
        counts_as_skip: bool,
        /// Log-only failure detail.
        detail: Option<String>,
    },
    /// A counted engine rejection, folding the `engine_reject_count` +
    /// `other_exc_count` pair. A rejection is NOT a skip: it records no
    /// breakdown entry (the counts carry it; the detail rides for the
    /// driver's log line).
    Reject {
        /// Log-only detail.
        detail: Option<String>,
    },
    /// The benign registered-path-cap stop.
    Cap,
    /// A transient register failure — deliberately never memoized (a raced
    /// build or an RPC blip must stay retryable).
    RegisterFailed {
        /// Log-only failure detail.
        detail: Option<String>,
    },
    /// A completed registration (`created == false` = the engine's signature
    /// dedup answered an existing path).
    Registered {
        /// Whether a NEW path id was created.
        created: bool,
        /// V4 hops that reached the registration stage — the
        /// `v4_pool_count` witness, folded on this variant only (counted on
        /// created AND duplicate outcomes).
        v4_hops: usize,
    },
}

impl RegistrationUnitOutcome {
    /// The closed unit-kind set, in declaration order — the vocabulary a
    /// cross-language consumer builds its kind labels from.
    pub const KINDS: [&'static str; 5] = ["skip", "reject", "cap", "register-fail", "registered"];

    /// This outcome's position in [`Self::KINDS`] — the variant-to-label
    /// pairing, held beside the labels it indexes.
    #[must_use]
    pub(crate) const fn kind_index(&self) -> usize {
        match self {
            Self::Skip { .. } => 0,
            Self::Reject { .. } => 1,
            Self::Cap => 2,
            Self::RegisterFailed { .. } => 3,
            Self::Registered { .. } => 4,
        }
    }
}

/// The registration summary counters — the one definition of how unit
/// outcomes accumulate.
///
/// The numeric fields, `capped`, the breakdown, and the fold witnesses are
/// mutated ONLY by [`PipelineReport::absorb`]. `candidates`,
/// `direction_errors`, `policy_rejected`, and `token_filter_count` are
/// driver-loop witnesses (a driver's own coordination stages maintain them;
/// the fold never touches them).
///
/// The fold identities, pinned by this module's tests and assertable via
/// [`PipelineReport::fold_identities_hold`]:
///
/// - every folded unit lands in exactly one terminal bucket:
///   `units_folded == path_count + dup_count + engine_reject_count + register_fail_count + skip_count + uncounted_skip_count`;
/// - the reject pair folds together: `other_exc_count == engine_reject_count`;
/// - the cap stop is a skip: `cap_skip_count <= skip_count`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PipelineReport {
    /// New paths registered.
    pub path_count: usize,
    /// Total skips, including the cap stop.
    pub skip_count: usize,
    /// Benign post-cap skips (a subset of `skip_count`).
    pub cap_skip_count: usize,
    /// Token-filtered paths (driver policy; the fold never touches it).
    pub token_filter_count: usize,
    /// Counted engine rejections.
    pub engine_reject_count: usize,
    /// Engine-dedup duplicates.
    pub dup_count: usize,
    /// Transient register failures.
    pub register_fail_count: usize,
    /// V4 hops that reached the registration stage (folded on `Registered`
    /// only — counted on created AND duplicate outcomes).
    pub v4_pool_count: usize,
    /// V4 hook rejections.
    pub v4_hook_rejected: usize,
    /// V4 dynamic-fee rejections.
    pub v4_dynamic_fee_rejected: usize,
    /// The reject pair's second counter (folds with `engine_reject_count`).
    pub other_exc_count: usize,
    /// Units folded so far — the one-fold-per-unit witness.
    pub units_folded: usize,
    /// Skips folded with `counts_as_skip == false` (they carry their own
    /// family counters, not `skip_count`).
    pub uncounted_skip_count: usize,
    /// Paths that passed the policy gate (driver-loop maintained).
    pub candidates: usize,
    /// Paths that failed direction resolution (driver-loop maintained).
    pub direction_errors: usize,
    /// Paths rejected by the driver policy (driver-loop maintained).
    pub policy_rejected: usize,
    /// Whether the benign registered-path cap was hit (latched).
    pub capped: bool,
    /// Reason-tagged outcome breakdown, in first-seen order (the map itself
    /// carries the insertion order, so no parallel ordering index can drift
    /// from the counts).
    pub skip_reasons: IndexMap<String, usize>,
}

impl PipelineReport {
    /// Fold one unit outcome into the report — the one outcome-counter fold,
    /// and the one place a unit's registration-skip census fact is reported
    /// (classification and emission are one act).
    pub fn absorb(&mut self, outcome: &RegistrationUnitOutcome) {
        if let Some(event) = crate::census::CensusEvent::registration_skip(outcome) {
            crate::instruments::record(event);
        }
        self.units_folded += 1;
        match outcome {
            RegistrationUnitOutcome::Skip {
                label,
                counts_as_skip,
                ..
            } => {
                if *counts_as_skip {
                    self.skip_count += 1;
                } else {
                    self.uncounted_skip_count += 1;
                }
                match label {
                    OutcomeLabel::Vocabulary(RegistrationOutcome::V4HookRejected) => {
                        self.v4_hook_rejected += 1;
                    }
                    OutcomeLabel::Vocabulary(RegistrationOutcome::V4DynamicFeeRejected) => {
                        self.v4_dynamic_fee_rejected += 1;
                    }
                    _ => {}
                }
                *self
                    .skip_reasons
                    .entry(label.as_label().to_owned())
                    .or_insert(0) += 1;
            }
            RegistrationUnitOutcome::Reject { .. } => {
                self.engine_reject_count += 1;
                self.other_exc_count += 1;
            }
            RegistrationUnitOutcome::Cap => {
                self.skip_count += 1;
                self.cap_skip_count += 1;
                self.capped = true;
                *self
                    .skip_reasons
                    .entry(RegistrationOutcome::PathCap.as_str().to_owned())
                    .or_insert(0) += 1;
            }
            RegistrationUnitOutcome::RegisterFailed { .. } => {
                self.register_fail_count += 1;
                *self
                    .skip_reasons
                    .entry(RegistrationOutcome::RegisterFailed.as_str().to_owned())
                    .or_insert(0) += 1;
            }
            RegistrationUnitOutcome::Registered { created, v4_hops } => {
                self.v4_pool_count += *v4_hops;
                if *created {
                    self.path_count += 1;
                } else {
                    self.dup_count += 1;
                    *self
                        .skip_reasons
                        .entry(RegistrationOutcome::Dup.as_str().to_owned())
                        .or_insert(0) += 1;
                }
            }
        }
    }

    /// Whether the fold identities hold. They hold by construction after any
    /// sequence of folds; a violation means counters were mutated outside
    /// the fold.
    #[must_use]
    pub fn fold_identities_hold(&self) -> bool {
        self.other_exc_count == self.engine_reject_count
            && self.cap_skip_count <= self.skip_count
            && self.units_folded
                == self.path_count
                    + self.dup_count
                    + self.engine_reject_count
                    + self.register_fail_count
                    + self.skip_count
                    + self.uncounted_skip_count
    }
}
