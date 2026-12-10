use degenbot_pathfinding::PoolKind;

use super::refusal::RefusalKind;

/// The bounded registration-outcome vocabulary.
///
/// The tag strings are the cross-language contract: the Python registration
/// pipeline builds its own label enum from this list, so a tag can never
/// drift between the core and a driver.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum RegistrationOutcome {
    /// A completed registration (`created == true`).
    Registered,
    /// The engine signature dedup answered an existing path.
    Dup,
    /// The benign registered-path-cap stop.
    PathCap,
    /// Operator-pinned directions disagree with the resolved path length.
    DirectionMismatch,
    /// A hop whose table type is not V2/V3/V4.
    UnknownPoolType,
    /// A V4 hop with no on-chain pool id.
    V4NoHash,
    /// V4 hooked-pool admission refusal.
    V4HookRejected,
    /// V4 dynamic-fee admission refusal.
    V4DynamicFeeRejected,
    /// A deterministic policy/predicate deny.
    PathRejected,
    /// A V2 hop build refusal.
    BuildV2Refused,
    /// A V3 hop build refusal.
    BuildV3Refused,
    /// A V4 hop build refusal.
    BuildV4Refused,
    /// A transient register failure.
    RegisterFailed,
    /// A COMPOSE-CAPABILITY refusal (ADR-107 D1): the candidate's family or
    /// whole-route shape is permanently outside settlement command
    /// composition, so no retry can register it. The structured refusal —
    /// family, hop, route reason — rides the log detail; this tag is the one
    /// bounded label the census reports.
    UnsupportedCapability,
    /// A refusal classified through the one refusal vocabulary (ADR-077).
    ///
    /// The carried [`RefusalKind`] holds the family/phase tags and the
    /// load-bearing classification. Its tag is a refusal-kind tag
    /// ([`REFUSAL_KIND_TAGS`]), not one of the bounded
    /// [`REGISTRATION_OUTCOMES`] tags, so it does not round-trip through
    /// [`RegistrationOutcome::from_tag`].
    Refused(RefusalKind),
}

/// Every BOUNDED outcome, in declaration order — the vocabulary a
/// cross-language consumer enumerates. The refusal arm's kind tags are the
/// separate [`REFUSAL_KIND_TAGS`] set.
pub const REGISTRATION_OUTCOMES: [RegistrationOutcome; 14] = [
    RegistrationOutcome::Registered,
    RegistrationOutcome::Dup,
    RegistrationOutcome::PathCap,
    RegistrationOutcome::DirectionMismatch,
    RegistrationOutcome::UnknownPoolType,
    RegistrationOutcome::V4NoHash,
    RegistrationOutcome::V4HookRejected,
    RegistrationOutcome::V4DynamicFeeRejected,
    RegistrationOutcome::PathRejected,
    RegistrationOutcome::BuildV2Refused,
    RegistrationOutcome::BuildV3Refused,
    RegistrationOutcome::BuildV4Refused,
    RegistrationOutcome::RegisterFailed,
    RegistrationOutcome::UnsupportedCapability,
];

impl RegistrationOutcome {
    /// The bounded metric/log tag string.
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Registered => "registered",
            Self::Dup => "dup",
            Self::PathCap => "path-cap",
            Self::DirectionMismatch => "direction-mismatch",
            Self::UnknownPoolType => "unknown-pool-type",
            Self::V4NoHash => "v4-no-hash",
            Self::V4HookRejected => "v4-hook-rejected",
            Self::V4DynamicFeeRejected => "v4-dynamic-fee-rejected",
            Self::PathRejected => "path-rejected-memo",
            Self::BuildV2Refused => "build-v2-refused",
            Self::BuildV3Refused => "build-v3-refused",
            Self::BuildV4Refused => "build-v4-refused",
            Self::RegisterFailed => "register-fail",
            Self::UnsupportedCapability => "unsupported-capability",
            Self::Refused(kind) => kind.tag(),
        }
    }

    /// The bounded tag of every outcome, for a cross-language consumer that
    /// builds its label set from this vocabulary.
    #[must_use]
    pub fn tags() -> Vec<&'static str> {
        REGISTRATION_OUTCOMES
            .iter()
            .map(RegistrationOutcome::as_str)
            .collect()
    }

    /// The outcome carrying `tag`, if the vocabulary names it.
    ///
    /// The read direction for a consumer that receives a tag as data (a
    /// config value, a recorded metric) rather than naming a variant.
    #[must_use]
    pub fn from_tag(tag: &str) -> Option<Self> {
        REGISTRATION_OUTCOMES
            .into_iter()
            .find(|outcome| outcome.as_str() == tag)
    }

    /// The family-specific build-refusal tag.
    ///
    /// One bounded tag per declared family, selected by [`PoolKind::as_u8`] —
    /// the discriminant the taxonomy keeps exhaustive in its own crate — and
    /// matched exhaustively over [`BuildRefusalFamily`]. There is no fallback
    /// arm anywhere in the path: a build refusal always reports the family it
    /// refused.
    #[must_use]
    pub const fn build_refused_for(kind: PoolKind) -> Self {
        match BUILD_REFUSAL_FAMILIES[kind.as_u8() as usize] {
            BuildRefusalFamily::V2 => Self::BuildV2Refused,
            BuildRefusalFamily::V3 => Self::BuildV3Refused,
            BuildRefusalFamily::V4 => Self::BuildV4Refused,
        }
    }
}

/// The ledger's own closed projection of [`PoolKind`] onto its build-refusal
/// vocabulary.
///
/// `PoolKind` is `#[non_exhaustive]`, so no wildcard-free `match` over it can be
/// spelled outside its defining crate. This type is where the ledger keeps its
/// own total match, and [`BUILD_REFUSAL_FAMILIES`]'s length carries the
/// compile tripwire.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BuildRefusalFamily {
    /// The `PoolKind::V2` family.
    V2,
    /// The `PoolKind::V3` family.
    V3,
    /// The `PoolKind::V4` family.
    V4,
}

/// One family per declared [`PoolKind`], in [`PoolKind::ALL`] order — the table
/// [`PoolKind::as_u8`] indexes.
///
/// The length IS [`PoolKind::ALL`]'s, so a family added to the taxonomy fails to
/// compile here until this table has an entry for it: the vocabulary's
/// completeness is a type-level obligation, not a wildcard's guess.
const BUILD_REFUSAL_FAMILIES: [BuildRefusalFamily; PoolKind::ALL.len()] = [
    BuildRefusalFamily::V2,
    BuildRefusalFamily::V3,
    BuildRefusalFamily::V4,
];

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    /// ONE tag per family, and every tag is part of the bounded vocabulary: the
    /// refusal reports the family it actually refused. A family that fell
    /// through to another family's tag would be a permanent, wrong conclusion
    /// about the pool, which is what the length-bound table above exists to
    /// prevent.
    #[test]
    fn every_pool_family_owns_its_build_refusal_tag() {
        // The discriminant indexes the table, so pin the PAIRING: a reordered
        // `ALL` or a misindexed entry lands here instead of surfacing as a
        // plausible-looking wrong tag in a census.
        let mapped: Vec<(u8, RegistrationOutcome)> = PoolKind::ALL
            .into_iter()
            .map(|kind| (kind.as_u8(), RegistrationOutcome::build_refused_for(kind)))
            .collect();
        assert_eq!(
            mapped,
            vec![
                (0, RegistrationOutcome::BuildV2Refused),
                (1, RegistrationOutcome::BuildV3Refused),
                (2, RegistrationOutcome::BuildV4Refused),
            ],
            "the table is PoolKind::ALL's declaration order, indexed by as_u8"
        );
        for (_, tag) in &mapped {
            assert!(
                REGISTRATION_OUTCOMES.contains(tag),
                "{tag:?} is part of the bounded outcome vocabulary"
            );
        }
        let distinct: BTreeSet<&str> = mapped.iter().map(|(_, tag)| tag.as_str()).collect();
        assert_eq!(distinct.len(), mapped.len(), "no two families share a tag");
    }
}
