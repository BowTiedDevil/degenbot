use alloy::primitives::Address;
use degenbot_pathfinding::PoolKind;
use degenbot_pools::RegisterAerodromePoolError;
use degenbot_pools::RegisterV2PoolError;
use degenbot_pools::RegisterV3PoolError;
use degenbot_pools::RegisteredPoolFamily;
use degenbot_pools::SpecRefusal;
use degenbot_substrate::tick_assembly::TickMapAssemblyError;
use degenbot_substrate::RegistrationVerdict;

use super::super::{BuildFailure, RegisterRefusal};
use super::outcome::RegistrationOutcome;
use super::refusal::IdentityMismatchShape;
use super::refusal::LifecyclePrecondition;
use super::refusal::RefusalKind;
use super::refusal::RegistrationPhase;
use super::refusal::SnapshotLoadReason;
use super::refusal::UnsupportedSubject;
use super::refusal::VerifyOrigin;
use crate::bot_core::pool_builder::builder::PoolBuilderError;
use crate::bot_core::pool_builder::parity::IdentityDivergence;
use crate::bot_core::pool_builder::route::ConstructionRefusal;

impl RefusalKind {
    /// Identity parity: the construction side's ONE divergence verdict — a
    /// `CREATE2` / EIP-1167 recomputation or the minted-vs-registered guard.
    /// The register path and the build path both carry the same verdict, so
    /// they land on the same shape for the same fact.
    #[must_use]
    pub fn from_identity_divergence(
        family: Option<RegisteredPoolFamily>,
        divergence: &IdentityDivergence,
    ) -> Self {
        let shape = match divergence {
            IdentityDivergence::Create2(mismatch) => IdentityMismatchShape::Create2 {
                declared: mismatch.expected,
                computed: mismatch.computed,
                detail: mismatch.to_string(),
            },
            IdentityDivergence::MintedVsRegistered { address, detail } => {
                IdentityMismatchShape::MintedVsRegistered {
                    address: *address,
                    detail: detail.clone(),
                }
            }
            IdentityDivergence::Unverifiable(unverifiable) => IdentityMismatchShape::Unverifiable {
                chain_id: unverifiable.chain_id,
                factory: unverifiable.factory,
                detail: unverifiable.to_string(),
            },
        };
        Self::IdentityMismatch {
            family,
            phase: RegistrationPhase::Identity,
            shape,
        }
    }

    /// Intake: an address (or list entry) that would not parse. `detail` is
    /// the parser's rendering (`Invalid address '<input>': <source>`).
    #[must_use]
    pub fn malformed_input(input: String, detail: String) -> Self {
        Self::MalformedInput {
            phase: RegistrationPhase::Intake,
            input,
            detail,
        }
    }

    /// The construction route's typed refusal.
    #[must_use]
    pub fn from_construction_refusal(
        refusal: &ConstructionRefusal,
        family: Option<RegisteredPoolFamily>,
    ) -> Self {
        match refusal {
            ConstructionRefusal::UnsupportedFamily { address, detail } => Self::UnsupportedFamily {
                family,
                phase: RegistrationPhase::Build,
                subject: UnsupportedSubject::Pool { address: *address },
                detail: detail.clone(),
            },
            ConstructionRefusal::Skipped(failure) => Self::BuildRefused {
                family,
                phase: RegistrationPhase::Build,
                failure: failure.clone(),
            },
            // The identity divergence crosses as the identity refusal it
            // already is — the same fold `from_builder_error`'s `Identity`
            // arm produces.
            ConstructionRefusal::IdentityMismatch(divergence) => {
                Self::from_identity_divergence(family, divergence)
            }
            // The write door's refusal crosses as the registration refusal it
            // already is — the same fold `from_registration_verdict` produces.
            ConstructionRefusal::Registration(reason) => Self::RegisterRefused {
                family,
                phase: RegistrationPhase::Register,
                reason: reason.clone(),
            },
        }
    }

    /// The builder's typed failure. The factory-identity class is the loud
    /// abort; the fee refusals are stable pool facts; every other builder
    /// failure is I/O-derived and stays a retriable skip on the one
    /// build-refusal taxonomy, carrying the facts the shell's builder-error
    /// vocabulary interpolates.
    #[must_use]
    pub fn from_builder_error(
        err: &PoolBuilderError,
        family: Option<RegisteredPoolFamily>,
        phase: RegistrationPhase,
    ) -> Self {
        match err {
            PoolBuilderError::Identity(divergence) => {
                Self::from_identity_divergence(family, divergence)
            }
            PoolBuilderError::UnknownVariant { factory } => Self::UnsupportedFamily {
                family,
                phase,
                subject: UnsupportedSubject::Factory { factory: *factory },
                detail: err.to_string(),
            },
            PoolBuilderError::UnknownPoolIdentity { address } => Self::UnsupportedFamily {
                family,
                phase,
                subject: UnsupportedSubject::UnknownIdentity { address: *address },
                detail: err.to_string(),
            },
            PoolBuilderError::Rpc(inner) => Self::BuildRefused {
                family,
                phase,
                failure: BuildFailure::Rpc(inner.to_string()),
            },
            PoolBuilderError::Spec(reason) => Self::BuildRefused {
                family,
                phase,
                failure: BuildFailure::Spec(*reason),
            },
            PoolBuilderError::CamelotStableFee { .. } => Self::BuildRefused {
                family,
                phase,
                failure: BuildFailure::Spec(SpecRefusal::StableSwapZeroGamma),
            },
            PoolBuilderError::Decoding { message } => Self::BuildRefused {
                family,
                phase,
                failure: BuildFailure::Decoding(message.clone()),
            },
            PoolBuilderError::Db(inner) => Self::BuildRefused {
                family,
                phase,
                failure: BuildFailure::Db(inner.to_string()),
            },
            PoolBuilderError::UnverifiedInitHash(refusal) => {
                Self::unverified_init_hash(family, phase, refusal.to_string())
            }
            PoolBuilderError::MissingIdentity { message } => Self::BuildRefused {
                family,
                phase,
                failure: BuildFailure::MissingIdentity(message.clone()),
            },
            // An unrepresentable chain id is the same intake rejection: the key
            // it cannot form is what the row would be looked up by, so no
            // retry keys it.
            PoolBuilderError::ChainIdUnrepresentable { .. } => Self::BuildRefused {
                family,
                phase,
                failure: BuildFailure::MissingIdentity(err.to_string()),
            },
            PoolBuilderError::TickAssembly(inner) => Self::BuildRefused {
                family,
                phase,
                failure: tick_assembly_failure(inner),
            },
            PoolBuilderError::PerPoolFee { .. } | PoolBuilderError::AerodromeFee { .. } => {
                Self::BuildRefused {
                    family,
                    phase,
                    failure: BuildFailure::Fee(err.to_string()),
                }
            }
        }
    }

    /// The V2 registry insert's refusal. The payload comes from the shared
    /// register-refusal vocabulary, so every construction site — this mapper
    /// and the write door's verdict — derives the same refusal from the same
    /// typed error.
    #[must_use]
    pub fn from_register_v2_error(err: &RegisterV2PoolError) -> Self {
        Self::RegisterRefused {
            family: Some(RegisteredPoolFamily::V2),
            phase: RegistrationPhase::Register,
            reason: RegisterRefusal::from(err),
        }
    }

    /// The V3 registry insert's refusal.
    #[must_use]
    pub fn from_register_v3_error(err: &RegisterV3PoolError) -> Self {
        Self::RegisterRefused {
            family: Some(RegisteredPoolFamily::V3),
            phase: RegistrationPhase::Register,
            reason: RegisterRefusal::from(err),
        }
    }

    /// The Aerodrome registry insert's refusal.
    #[must_use]
    pub fn from_register_aerodrome_error(err: &RegisterAerodromePoolError) -> Self {
        Self::RegisterRefused {
            family: Some(RegisteredPoolFamily::AerodromeV2),
            phase: RegistrationPhase::Register,
            reason: RegisterRefusal::from(err),
        }
    }

    /// The family write door's verdict (ADR-078 D3 step 2): the one
    /// `BotState::register_pool` outcome folds onto the ledger's
    /// [`RefusalKind::RegisterRefused`]. The door hands over the shared
    /// register-refusal payload, so the fold only fixes family and phase (the
    /// family rides the verdict, [`RegistrationPhase::Register`]) and each
    /// arm's fields carry verbatim; the fold tests pin the result equal to
    /// the direct-entry `from_register_*_error` mappers' output.
    ///
    /// # Errors
    /// The mapped [`RefusalKind::RegisterRefused`] when the verdict refused.
    pub fn from_registration_verdict(verdict: RegistrationVerdict) -> Result<u64, Self> {
        match verdict {
            RegistrationVerdict::Registered { pool_id, .. } => Ok(pool_id),
            RegistrationVerdict::Refused { family, refusal } => Err(Self::RegisterRefused {
                family: Some(family),
                phase: RegistrationPhase::Register,
                reason: refusal,
            }),
        }
    }

    /// The no-`ConstructionIo` refusal at a named family and phase.
    #[must_use]
    pub fn missing_construction_io(
        family: Option<RegisteredPoolFamily>,
        phase: RegistrationPhase,
    ) -> Self {
        Self::MissingConstructionIo { family, phase }
    }

    /// An unverified deployment identity: the `(chain, factory)` has no
    /// measured CREATE2 init hash, so no identity may be completed from it.
    /// The fact is a shipped-row check that cannot run and that nothing may
    /// repair by inventing a hash — the fatal verify class, at whatever phase
    /// raised it.
    #[must_use]
    pub fn unverified_init_hash(
        family: Option<RegisteredPoolFamily>,
        phase: RegistrationPhase,
        detail: String,
    ) -> Self {
        Self::VerifyFailed {
            family,
            phase,
            fatal: true,
            origin: VerifyOrigin::Other,
            detail,
        }
    }

    /// A build refusal the taxonomy names for a shape no builder ever saw.
    ///
    /// The driver positively resolved the identity — for the one live arm, a
    /// Balancer Vault pool: `getPoolId()` answered while neither family probe
    /// did — so there is no arm whose builder could refuse it, and no
    /// transient read behind the verdict. The refusal is the taxonomy's own
    /// [`SpecRefusal`], which keeps the stable-pool-fact classification a
    /// builder's spec refusal carries.
    #[must_use]
    pub fn unbuilt_spec_refusal(reason: SpecRefusal) -> Self {
        Self::BuildRefused {
            family: None,
            phase: RegistrationPhase::Build,
            failure: BuildFailure::Spec(reason),
        }
    }

    /// A registry GET that answered an address with no readable identity of
    /// the expected family.
    #[must_use]
    pub fn unreadable_identity(
        family: Option<RegisteredPoolFamily>,
        phase: RegistrationPhase,
        address: Address,
        detail: String,
    ) -> Self {
        Self::UnreadableIdentity {
            family,
            phase,
            address,
            detail,
        }
    }

    /// A verify-lifecycle precondition refusal.
    #[must_use]
    pub fn lifecycle_precondition(reason: LifecyclePrecondition) -> Self {
        Self::LifecyclePrecondition {
            phase: RegistrationPhase::Lifecycle,
            reason,
        }
    }

    /// A verify failure at a named phase. `fatal` is the load-bearing
    /// classification: a mismatch or a protocol violation is the tripwire; a
    /// read / transport / provider-construction failure is transient.
    #[must_use]
    pub fn verify_failed(
        phase: RegistrationPhase,
        fatal: bool,
        origin: VerifyOrigin,
        detail: String,
    ) -> Self {
        Self::VerifyFailed {
            family: None,
            phase,
            fatal,
            origin,
            detail,
        }
    }

    /// Verification was requested but its configuration was absent.
    #[must_use]
    pub fn verify_not_configured(phase: RegistrationPhase, detail: String) -> Self {
        Self::VerifyNotConfigured { phase, detail }
    }

    /// The snapshot-store load refusal.
    #[must_use]
    pub fn snapshot_load_failed(reason: SnapshotLoadReason) -> Self {
        Self::SnapshotLoadFailed {
            phase: RegistrationPhase::Snapshot,
            reason,
        }
    }
}
/// The typed classification of one hop-build failure.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuildRefusal {
    /// The bounded outcome tag.
    pub outcome: RegistrationOutcome,
    /// A stable refusal is a pool fact (memoize the pool); a transient
    /// failure stays retryable.
    pub stable: bool,
    /// Whether the refusal adds to the generic skip counter. The V4
    /// admission refusals carry their own counters and do not.
    pub counts_as_skip: bool,
    /// The failure text (log-only, never a label).
    pub detail: Option<String>,
}

impl BuildRefusal {
    /// Classify a hop-build failure by TYPE, never by message or class name.
    ///
    /// A stable refusal is a pool fact and memoizes; a transient one stays
    /// retryable. The V4 admission classes (a hooked pool, the dynamic-fee
    /// sentinel) carry their own counters and do not add to the generic skip
    /// count; every other class is an ordinary counted build skip under its
    /// pool kind's tag.
    #[must_use]
    pub(crate) fn classify(
        failure: &BuildFailure,
        pool_kind: PoolKind,
        detail: Option<String>,
    ) -> Self {
        match failure {
            BuildFailure::HookedPool => Self {
                outcome: RegistrationOutcome::V4HookRejected,
                stable: true,
                counts_as_skip: false,
                detail,
            },
            BuildFailure::DynamicFee => Self {
                outcome: RegistrationOutcome::V4DynamicFeeRejected,
                stable: true,
                counts_as_skip: false,
                detail,
            },
            // The stable skip classes: a fee above the encoder limit (a
            // pool-key fact), a fee refusal (a pool fact — the same read
            // refuses on every retry), a spec refusal (the builder's verdict on
            // the pool itself, which the same read reproduces), and a
            // snapshot/chain tick disagreement (a session-snapshot fact). All
            // memoize under the ordinary build-skip tag.
            BuildFailure::HighFee
            | BuildFailure::Fee(_)
            | BuildFailure::Spec(_)
            | BuildFailure::TickMapInconsistent(_) => Self {
                outcome: RegistrationOutcome::build_refused_for(pool_kind),
                stable: true,
                counts_as_skip: true,
                detail,
            },
            BuildFailure::Rpc(_)
            | BuildFailure::Decoding(_)
            | BuildFailure::Db(_)
            | BuildFailure::MissingIdentity(_)
            | BuildFailure::TickAssembly(_)
            | BuildFailure::Transient(_) => Self {
                outcome: RegistrationOutcome::build_refused_for(pool_kind),
                stable: false,
                counts_as_skip: true,
                detail,
            },
        }
    }
}
/// The build-failure class one tick-map assembly error belongs to.
///
/// ONE home for the sub-case split, so both the write door's mapper and the
/// construction route's mapper derive the same class from the same typed error.
/// [`TickMapAssemblyError::InconsistentTickMap`] is the intake disagreement
/// between the DB snapshot's tick rows and the chain word bits: the snapshot
/// does not change under a crawl, so re-building the pool answers the same way
/// ([`BuildFailure::TickMapInconsistent`], stable). The I/O arms and the
/// unwired-transport arm stay [`BuildFailure::TickAssembly`] — retryable, never
/// memoized.
#[must_use]
pub fn tick_assembly_failure(err: &TickMapAssemblyError) -> BuildFailure {
    match err {
        TickMapAssemblyError::InconsistentTickMap { .. } => {
            BuildFailure::TickMapInconsistent(err.to_string())
        }
        TickMapAssemblyError::Db(_)
        | TickMapAssemblyError::Chain(_)
        | TickMapAssemblyError::ChainUnavailable => BuildFailure::TickAssembly(err.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A spec refusal is a PERMANENT pool fact in the ledger's taxonomy too: the
    /// builder refused the pool as out of spec, so re-reading the same block
    /// answers the same way. The retry policy reads `stable`, so that is what
    /// must be true — a transient class re-offers the pool on every offer for the
    /// rest of the session.
    #[test]
    fn the_retry_policy_refuses_a_spec_refusal() {
        for refusal in [SpecRefusal::V2Reserve, SpecRefusal::CurveBrokenPool] {
            let build = BuildRefusal::classify(
                &BuildFailure::Spec(refusal),
                PoolKind::V2,
                Some(refusal.as_str().to_owned()),
            );
            assert!(
                build.stable,
                "a spec refusal ({refusal}) is a pool fact, never retried"
            );
            assert!(
                build.counts_as_skip,
                "and it stays an ordinary counted build skip"
            );
            assert_eq!(
                build.outcome,
                RegistrationOutcome::build_refused_for(PoolKind::V2)
            );
        }
    }
}
