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

    /// The family-specific build-refusal tag. The fallback is the V3 tag: a
    /// build refusal for a family outside the modelled three still has to
    /// report something bounded.
    #[must_use]
    pub const fn build_refused_for(kind: PoolKind) -> Self {
        match kind {
            PoolKind::V2 => Self::BuildV2Refused,
            PoolKind::V4 => Self::BuildV4Refused,
            _ => Self::BuildV3Refused,
        }
    }
}
