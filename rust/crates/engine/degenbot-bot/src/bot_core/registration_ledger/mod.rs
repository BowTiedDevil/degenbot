//! The registration outcome ledger — the ONE owner of the registration
//! outcome vocabulary and the standings it settles.
//!
//! A registration unit ends in exactly one of a small set of outcomes, and
//! the deployment layer needs that set closed: it feeds bounded metric tags,
//! skip counters, and per-pool/per-path standings. Keeping the vocabulary
//! in one owner is what makes it checkable — the tag set is pinned by a test
//! here, and every consumer (the pure-Rust driver, the Python registration
//! pipeline) reads these same values rather than re-declaring its own.
//!
//! # One key, one standing
//!
//! Everything a registration settles about a key answers the same question —
//! "what is settled about this pool / this path?" — so the ledger stores ONE
//! [`PoolStanding`] per pool identity and ONE [`PathStanding`] per hop
//! signature. Contradictions are unrepresentable rather than policed: a pool
//! is [`PoolStanding::Verified`] or [`PoolStanding::Unregistrable`], a path is
//! [`PathStanding::Registered`] or [`PathStanding::Rejected`] carrying the
//! [`PathDenial`] that said so, never both.
//!
//! # Facts settle themselves
//!
//! A registration fact reaches the ledger already NAMED: a stable build
//! refusal, a capability refusal, a completed verify lifecycle, a completed
//! registration, a route-capability rejection. Each fact owns its arbitration —
//! what it displaces, what it refuses, what contradicts it — and applies it in
//! ONE store acquisition, so no caller chooses between "settle" and
//! "supersede" and no two-acquisition window can lose a standing. The answer is
//! a [`Settlement`]: `Settled`, `AlreadySettled` when the same fact is
//! repeated (the first record stands), or `Displaced(S)` naming the standing
//! the fact's evidence outranked. A contradiction the evidence does NOT resolve
//! is a typed [`PoolStandingConflict`] / [`PathStandingConflict`] that changes
//! nothing: two contradictory facts are not the ledger's to arbitrate.
//!
//! Only EVIDENCE outranks a settled standing: a completed verify lifecycle runs
//! over a registered pool, so it displaces any settled `Unregistrable` — a
//! stable refusal or a capability refusal; a static
//! capability refusal proves no candidate path through the pool can ever
//! register, so it displaces a completed verify lifecycle (verification answers
//! a different question); the engine's path registry holds the signature, so a
//! completed registration displaces a settled policy deny. Each displaced
//! standing is reported once, by the fact that displaced it, AFTER the store's
//! lock is released — a reversal is never silent.
//!
//! TRANSIENT build/register failures are deliberately never settled — a
//! raced build or an RPC blip must stay retryable.
//!
//! # One store, shared, privately mutable
//!
//! The standings live behind one [`RegistrationLedgerHandle`], so the verify
//! lifecycle's completed-pool fact and crawl admission's refusals and dedup are
//! one truth: a pool verified by one capability is observed as verified by the
//! other, and no second table can contradict it. The mutable store behind the
//! handle is the ledger's own business: no caller holds a writable borrow of it,
//! so the standing vocabulary and the transition policies cannot be forked by a
//! writer that edits the map itself.
//!
//! # Why the taxonomy is a type, not a string
//!
//! Every arm is a variant with a stable tag, so a consumer branches on the
//! variant and never parses a message. The `V4` admission refusals (hook /
//! dynamic fee) carry their own counters and do not add to the generic skip
//! counter, which is what `counts_as_skip` records.

mod contract;
mod identity;
mod standing;
mod unit;

pub use degenbot_pools::{BuildFailure, RegisterRefusal};

pub use contract::classify::tick_assembly_failure;
pub use contract::classify::BuildRefusal;
pub use contract::outcome::RegistrationOutcome;
pub use contract::outcome::REGISTRATION_OUTCOMES;
pub use contract::refusal::IdentityMismatchShape;
pub use contract::refusal::LifecyclePrecondition;
pub use contract::refusal::RefusalKind;
pub use contract::refusal::RegistrationPhase;
pub use contract::refusal::SnapshotLoadReason;
pub use contract::refusal::UnsupportedSubject;
pub use contract::refusal::VerifyOrigin;
pub use contract::refusal::REFUSAL_KIND_TAGS;
pub use identity::PreBuildIdentity;
pub use standing::HopSignature;
pub use standing::PathAdmission;
pub use standing::PathDenial;
pub use standing::PathStanding;
pub use standing::PathStandingConflict;
pub use standing::PolicyVerdict;
pub use standing::PoolStanding;
pub use standing::PoolStandingConflict;
pub use standing::RegistrationLedgerHandle;
pub use standing::Settlement;
pub use standing::UnregistrableRecord;
pub use unit::OutcomeLabel;
pub use unit::PipelineReport;
pub use unit::RegistrationUnitOutcome;

#[cfg(test)]
#[expect(clippy::unwrap_used, reason = "tests assert on known-valid inputs")]
mod tests {
    use super::*;
    use crate::bot_core::pool_builder::builder::PoolBuilderError;
    use crate::bot_core::pool_builder::parity::IdentityDivergence;
    use crate::bot_core::pool_builder::route::ConstructionRefusal;
    use alloy::primitives::Address;
    use degenbot_pathfinding::PoolKind;
    use degenbot_pools::RegisterAerodromePoolError;
    use degenbot_pools::RegisterV2PoolError;
    use degenbot_pools::RegisterV3PoolError;
    use degenbot_pools::RegisterV4PoolError;
    use degenbot_pools::RegisteredPoolFamily;
    use degenbot_substrate::RegistrationVerdict;
    use degenbot_uniswap::deployments::AddressMismatch;
    use std::collections::BTreeSet;
    use std::sync::{Arc, Barrier, Mutex};

    /// The vocabulary is a cross-language contract, so its exact tag set is
    /// pinned: a rename must be a deliberate edit here and in the Python
    /// adapter's parity test, never an accident.
    #[test]
    fn outcome_tag_set_is_closed_and_unique() {
        assert_eq!(
            RegistrationOutcome::tags(),
            vec![
                "registered",
                "dup",
                "path-cap",
                "direction-mismatch",
                "unknown-pool-type",
                "v4-no-hash",
                "v4-hook-rejected",
                "v4-dynamic-fee-rejected",
                "path-rejected-memo",
                "build-v2-refused",
                "build-v3-refused",
                "build-v4-refused",
                "register-fail",
                "unsupported-capability",
            ]
        );
        for outcome in REGISTRATION_OUTCOMES {
            assert_eq!(
                RegistrationOutcome::from_tag(outcome.as_str()),
                Some(outcome),
                "every tag must round-trip back to its outcome"
            );
        }
        assert_eq!(RegistrationOutcome::from_tag("not-an-outcome"), None);
    }

    #[test]
    fn pool_memo_key_shapes() {
        let address = "0xAbCdEf0000000000000000000000000000000001";
        let hash = format!("0x{}", "aB".repeat(32));
        let manager = "0x00000000000000000000000000000000000000cd";
        let from_address =
            PreBuildIdentity::pool_memo_key(PoolKind::V3, Some(address), None, None).unwrap();
        assert_eq!(
            from_address.to_string(),
            "p:0xabcdef0000000000000000000000000000000001"
        );
        assert_eq!(
            PreBuildIdentity::parse(&from_address.to_string()),
            Some(from_address)
        );
        let from_hash =
            PreBuildIdentity::pool_memo_key(PoolKind::V4, None, Some(&hash), Some(manager))
                .unwrap();
        assert_eq!(
            from_hash.to_string(),
            format!("v4id:0x{}:0x{}", "00".repeat(19) + "cd", "ab".repeat(32))
        );
        assert_eq!(
            PreBuildIdentity::parse(&from_hash.to_string()),
            Some(from_hash)
        );
        assert_eq!(
            PreBuildIdentity::pool_memo_key(PoolKind::V4, None, None, Some(manager)),
            None
        );
        assert_eq!(
            PreBuildIdentity::pool_memo_key(PoolKind::V4, None, Some(&hash), None),
            None,
            "a V4 pool id without its manager is not an identity"
        );
        assert_eq!(
            PreBuildIdentity::pool_memo_key(PoolKind::V2, None, None, None),
            None
        );
        // A malformed identity is not memoizable rather than silently keyed by
        // its text.
        assert_eq!(
            PreBuildIdentity::pool_memo_key(PoolKind::V3, Some("0xabc"), None, None),
            None
        );
        assert_eq!(PreBuildIdentity::parse("v3:0x1"), None);
        assert_eq!(
            PreBuildIdentity::parse(&format!("v4id:0x{}", "ab".repeat(32))),
            None,
            "a manager-less v4id wire form is refused"
        );
    }

    #[test]
    fn build_refusal_classifies_by_type() {
        let hooked = BuildRefusal::classify(
            &BuildFailure::HookedPool,
            PoolKind::V4,
            Some("hooked".to_string()),
        );
        assert_eq!(hooked.outcome, RegistrationOutcome::V4HookRejected);
        assert!(hooked.stable);
        assert!(!hooked.counts_as_skip);

        let dynamic = BuildRefusal::classify(&BuildFailure::DynamicFee, PoolKind::V4, None);
        assert_eq!(dynamic.outcome, RegistrationOutcome::V4DynamicFeeRejected);
        assert!(dynamic.stable);
        assert!(!dynamic.counts_as_skip);

        let high_fee = BuildRefusal::classify(&BuildFailure::HighFee, PoolKind::V3, None);
        assert_eq!(high_fee.outcome, RegistrationOutcome::BuildV3Refused);
        assert!(high_fee.stable);
        assert!(high_fee.counts_as_skip);

        let fee = BuildRefusal::classify(
            &BuildFailure::Fee("no preset fee".to_string()),
            PoolKind::V2,
            Some("no preset fee".to_string()),
        );
        assert_eq!(fee.outcome, RegistrationOutcome::BuildV2Refused);
        assert!(fee.stable, "a fee refusal is a pool fact");
        assert!(fee.counts_as_skip);

        let transient = BuildRefusal::classify(
            &BuildFailure::Transient("blip".to_string()),
            PoolKind::V2,
            Some("blip".to_string()),
        );
        assert_eq!(transient.outcome, RegistrationOutcome::BuildV2Refused);
        assert!(!transient.stable, "a transient failure is not a pool fact");
        assert!(transient.counts_as_skip);
    }

    /// The V4 admission refusal taxonomy has ONE home: the core maps the
    /// typed `RegisterV4PoolError` into `BuildFailure`, so the Python binding
    /// and the pure-Rust driver cannot classify one construction refusal two
    /// different ways.
    #[test]
    fn v4_admission_refusal_maps_to_one_build_failure_taxonomy() {
        use degenbot_pools::RegisterV4PoolError;

        assert_eq!(
            BuildFailure::from(RegisterV4PoolError::HookedPool { hook_flags: 0xCC }),
            BuildFailure::HookedPool
        );
        assert_eq!(
            BuildFailure::from(RegisterV4PoolError::DynamicFee { fee: 0x0080_0000 }),
            BuildFailure::DynamicFee
        );
        assert_eq!(
            BuildFailure::from(RegisterV4PoolError::FeeExceedsEncoderLimit { fee: 65_536 }),
            BuildFailure::HighFee
        );

        // The stable-fact classification is what decides memoization, so the
        // fee refusal must classify stable+skip through the shared classifier.
        let refusal = BuildRefusal::classify(
            &BuildFailure::from(RegisterV4PoolError::FeeExceedsEncoderLimit { fee: 65_536 }),
            PoolKind::V4,
            None,
        );
        assert_eq!(refusal.outcome, RegistrationOutcome::BuildV4Refused);
        assert!(refusal.stable);
        assert!(refusal.counts_as_skip);
    }

    #[test]
    fn standings_roundtrip_and_first_refusal_wins() {
        let ledgers = RegistrationLedgerHandle::new();
        assert!(!ledgers.path_registered(&[(1, true)]));
        assert_eq!(
            ledgers.record_completed_registration(&[(1, true)]),
            Settlement::Settled
        );
        assert!(ledgers.path_registered(&[(1, true)]));
        assert!(
            !ledgers.path_registered(&[(1, false)]),
            "orientation is part of the signature"
        );

        let verified = PreBuildIdentity::Address(alloy::primitives::Address::from([0x01u8; 20]));
        assert!(!ledgers.pool_verified(&verified));
        assert_eq!(
            ledgers.record_completed_verification(verified),
            Settlement::Settled
        );
        assert!(ledgers.pool_verified(&verified));

        let refused = PreBuildIdentity::Address(alloy::primitives::Address::from([0x05u8; 20]));
        assert_eq!(
            ledgers.record_stable_build_refusal(refused, refusal_record()),
            Ok(Settlement::Settled)
        );
        assert_eq!(
            ledgers.record_stable_build_refusal(refused, hooked_refusal_record()),
            Ok(Settlement::AlreadySettled),
            "a repeated refusal keeps the first record"
        );
        let record = ledgers.unregistrable_record(Some(&refused)).unwrap();
        assert_eq!(record.outcome, RegistrationOutcome::BuildV3Refused);
        assert!(record.counts_as_skip);
        assert!(ledgers.unregistrable_record(None).is_none());

        assert!(!ledgers.path_rejected(&[(2, false)]));
        assert_eq!(
            ledgers.record_route_capability_rejection(vec![(2, false)]),
            Ok(Settlement::Settled)
        );
        assert!(ledgers.path_rejected(&[(2, false)]));
    }

    /// The eligibility gate owns the mechanical decisions in ONE ordered
    /// pass: direction agreement, the rejected-path memo, the submitted
    /// policy verdict, and the registered-path dup fast-path. The driver
    /// runs the strategy's pre-filter first and submits the verdict as data;
    /// a deny is memoized here and answered as `PolicyDenied`.
    #[test]
    fn eligibility_gate_owns_the_mechanical_decisions() {
        let ledger = RegistrationLedgerHandle::new();
        let sig = vec![(1, true), (2, false)];

        // Direction agreement: a pin that disagrees with the hop count is not
        // admissible, and it is judged against the hop ids alone.
        assert_eq!(
            ledger.admit_path(
                &[1, 2],
                Some(&[true]),
                Some(&[true]),
                PolicyVerdict::Admitted
            ),
            PathAdmission::DirectionMismatch,
            "a pin that does not cover the path is a mismatch"
        );
        // A resolved answer that does not cover the path is not admissible.
        assert_eq!(
            ledger.admit_path(&[1, 2], None, Some(&[true]), PolicyVerdict::Admitted),
            PathAdmission::DirectionMismatch
        );
        // No direction answer at all is not admissible — the policy verdict
        // is never consulted for a candidate that fails direction agreement.
        assert_eq!(
            ledger.admit_path(&[1, 2], None, None, PolicyVerdict::Denied),
            PathAdmission::DirectionMismatch
        );

        // Agreement builds the signature the memos key on, in hop order.
        assert_eq!(
            ledger.admit_path(&[1, 2], None, Some(&[true, false]), PolicyVerdict::Admitted),
            PathAdmission::Admitted {
                hop_sig: sig.clone()
            }
        );
        assert_eq!(
            ledger.admit_path(
                &[1, 2],
                Some(&[true, false]),
                Some(&[true, false]),
                PolicyVerdict::Admitted
            ),
            PathAdmission::Admitted {
                hop_sig: sig.clone()
            },
            "an agreeing pin is the direction answer"
        );

        // A denied candidate is answered PolicyDenied and its deny enters the
        // rejected-path memo, recording the class that settled it.
        assert_eq!(
            ledger.admit_path(&[3], None, Some(&[true]), PolicyVerdict::Denied),
            PathAdmission::PolicyDenied
        );
        assert_eq!(ledger.path_denial(&[(3, true)]), Some(PathDenial::Policy));

        // The memo answers before the policy verdict on every later ask: a
        // memoized deny is never re-decided, and it replays its class.
        assert_eq!(
            ledger.admit_path(&[3], None, Some(&[true]), PolicyVerdict::Admitted),
            PathAdmission::RejectedPathMemo {
                denial: PathDenial::Policy
            },
            "the deny is memoized by the ledger, never re-asked"
        );

        // The dup fast-path follows the policy verdict: an admitted candidate
        // on a fresh signature is Admitted; on a registered one it answers
        // AlreadyRegistered.
        assert_eq!(
            ledger.admit_path(&[4], None, Some(&[true]), PolicyVerdict::Admitted),
            PathAdmission::Admitted {
                hop_sig: vec![(4, true)]
            }
        );
        assert_eq!(
            ledger.record_completed_registration(&[(4, true)]),
            Settlement::Settled
        );
        assert_eq!(
            ledger.admit_path(&[4], None, Some(&[true]), PolicyVerdict::Admitted),
            PathAdmission::AlreadyRegistered
        );

        // The verdict vocabulary is closed and unique.
        let kinds: Vec<&str> = [
            PathAdmission::DirectionMismatch,
            PathAdmission::RejectedPathMemo {
                denial: PathDenial::Policy,
            },
            PathAdmission::PolicyDenied,
            PathAdmission::Admitted {
                hop_sig: Vec::new(),
            },
            PathAdmission::AlreadyRegistered,
        ]
        .iter()
        .map(PathAdmission::as_str)
        .collect();
        assert_eq!(kinds, PathAdmission::KINDS.to_vec());
        let unique: BTreeSet<&str> = kinds.iter().copied().collect();
        assert_eq!(unique.len(), kinds.len(), "verdict tags are unique");
    }

    /// The unit-kind set is a cross-language contract, so it is pinned like
    /// the outcome tag set: a rename must be a deliberate edit here and in
    /// the Python adapter, never an accident.
    #[test]
    fn unit_kind_set_is_closed_and_unique() {
        assert_eq!(
            RegistrationUnitOutcome::KINDS,
            ["skip", "reject", "cap", "register-fail", "registered"]
        );
        let outcomes = [
            RegistrationUnitOutcome::Skip {
                label: OutcomeLabel::FreeForm(String::new()),
                counts_as_skip: true,
                detail: None,
            },
            RegistrationUnitOutcome::Reject { detail: None },
            RegistrationUnitOutcome::Cap,
            RegistrationUnitOutcome::RegisterFailed { detail: None },
            RegistrationUnitOutcome::Registered {
                created: true,
                v4_hops: 0,
            },
        ];
        let positions: Vec<usize> = outcomes
            .iter()
            .map(RegistrationUnitOutcome::kind_index)
            .collect();
        assert_eq!(
            positions,
            (0..RegistrationUnitOutcome::KINDS.len()).collect::<Vec<usize>>(),
            "each variant's index is its own position in KINDS"
        );
    }

    /// The fold arithmetic per outcome shape — the counter-parity bar both
    /// drivers inherit. Each arm lands in exactly one terminal bucket (or an
    /// uncounted skip), the V4 admission refusals carry their own counters
    /// and no `skip_count`, and the V4-hop witness folds on registered
    /// outcomes only (created AND duplicate).
    #[test]
    fn fold_lands_every_outcome_in_its_counter_bucket() {
        let mut report = PipelineReport::default();

        report.absorb(&RegistrationUnitOutcome::Skip {
            label: OutcomeLabel::Vocabulary(RegistrationOutcome::BuildV3Refused),
            counts_as_skip: true,
            detail: Some("boom".to_owned()),
        });
        assert_eq!(report.skip_count, 1);
        assert_eq!(report.skip_reasons["build-v3-refused"], 1);

        report.absorb(&RegistrationUnitOutcome::Skip {
            label: OutcomeLabel::Vocabulary(RegistrationOutcome::V4HookRejected),
            counts_as_skip: false,
            detail: None,
        });
        assert_eq!(report.v4_hook_rejected, 1);
        assert_eq!(report.skip_count, 1, "V4 admission refusals are not skips");
        assert_eq!(report.uncounted_skip_count, 1);
        assert_eq!(report.skip_reasons["v4-hook-rejected"], 1);

        report.absorb(&RegistrationUnitOutcome::Reject { detail: None });
        assert_eq!(report.engine_reject_count, 1);
        assert_eq!(report.other_exc_count, 1);
        assert!(
            !report.skip_reasons.contains_key("path-rejected-memo"),
            "a rejection is not a skip: no breakdown entry"
        );

        report.absorb(&RegistrationUnitOutcome::RegisterFailed { detail: None });
        assert_eq!(report.register_fail_count, 1);
        assert_eq!(report.skip_reasons["register-fail"], 1);

        report.absorb(&RegistrationUnitOutcome::Registered {
            created: true,
            v4_hops: 2,
        });
        assert_eq!(report.path_count, 1);
        assert_eq!(report.v4_pool_count, 2);

        report.absorb(&RegistrationUnitOutcome::Registered {
            created: false,
            v4_hops: 3,
        });
        assert_eq!(report.dup_count, 1);
        assert_eq!(report.v4_pool_count, 5, "the witness counts dups too");
        assert_eq!(report.skip_reasons["dup"], 1);

        report.absorb(&RegistrationUnitOutcome::Cap);
        assert!(report.capped);
        assert_eq!(report.skip_count, 2);
        assert_eq!(report.cap_skip_count, 1);
        assert_eq!(report.skip_reasons["path-cap"], 1);

        assert_eq!(report.units_folded, 7);
        assert!(
            report.fold_identities_hold(),
            "every fold landed in exactly one bucket"
        );

        // A free-form driver label is recorded verbatim; no family counter
        // responds to it.
        report.absorb(&RegistrationUnitOutcome::Skip {
            label: OutcomeLabel::FreeForm("build-v3:ConnectionError".to_owned()),
            counts_as_skip: true,
            detail: None,
        });
        assert_eq!(report.skip_reasons["build-v3:ConnectionError"], 1);
        assert_eq!(report.v4_hook_rejected, 1);
        assert!(report.fold_identities_hold());
    }

    /// The fold is order-independent: the same outcome multiset folds to the
    /// same report whatever order the units resolve in (the cap latches
    /// either way).
    #[test]
    fn fold_is_order_independent() {
        let outcomes = [
            RegistrationUnitOutcome::Skip {
                label: OutcomeLabel::Vocabulary(RegistrationOutcome::V4NoHash),
                counts_as_skip: true,
                detail: None,
            },
            RegistrationUnitOutcome::Reject { detail: None },
            RegistrationUnitOutcome::Registered {
                created: true,
                v4_hops: 1,
            },
            RegistrationUnitOutcome::Registered {
                created: false,
                v4_hops: 0,
            },
            RegistrationUnitOutcome::RegisterFailed { detail: None },
            RegistrationUnitOutcome::Cap,
        ];

        let mut forward = PipelineReport::default();
        for outcome in &outcomes {
            forward.absorb(outcome);
        }
        let mut reverse = PipelineReport::default();
        for outcome in outcomes.iter().rev() {
            reverse.absorb(outcome);
        }
        assert_eq!(forward, reverse, "counters commute; the cap latches");
        assert!(forward.fold_identities_hold());
        assert!(reverse.fold_identities_hold());
    }

    /// What a repeated fold means: the unit double-counts, and the
    /// one-fold-per-unit witness shows it (a driver that folds one outcome
    /// per unit ends with `units_folded` equal to its own unit count).
    #[test]
    fn a_repeated_fold_double_counts_and_shows_in_units_folded() {
        let outcome = RegistrationUnitOutcome::Registered {
            created: true,
            v4_hops: 0,
        };
        let mut report = PipelineReport::default();
        report.absorb(&outcome);
        report.absorb(&outcome);
        assert_eq!(report.units_folded, 2);
        assert_eq!(report.path_count, 2, "the same unit counted twice");
        assert!(
            report.fold_identities_hold(),
            "the identities stay consistent even across a driver's double fold"
        );
    }

    // ── The refusal vocabulary (ADR-077) ─────────────────────────────────
    //
    // The acceptance bar for the one refusal vocabulary: every variant of
    // every registration-refusal enum in the census maps into a `RefusalKind`
    // and carries the right family, phase, and load-bearing classification.

    use alloy::primitives::{B256, U256};
    use degenbot_core::errors::ProviderError;
    use degenbot_core::fee::V2FeeRefusal;
    use degenbot_core::hex_utils::HexError;
    use degenbot_db::error::DbError;
    use degenbot_pools::SpecRefusal;
    use degenbot_pools::TickWordFetchError;
    use degenbot_pools::{SpecValue, SpecViolation};
    use degenbot_substrate::tick_assembly::TickMapAssemblyError;
    use degenbot_uniswap::dex_identity::DexVariant;

    /// The family/phase tags a kind carries — an exhaustive classifier, so a
    /// new variant does not compile until it declares where it sits in the
    /// pipeline.
    #[expect(clippy::match_same_arms)]
    fn tags(kind: &RefusalKind) -> (Option<RegisteredPoolFamily>, RegistrationPhase) {
        match kind {
            RefusalKind::MalformedInput { phase, .. }
            | RefusalKind::SnapshotLoadFailed { phase, .. }
            | RefusalKind::VerifyNotConfigured { phase, .. }
            | RefusalKind::LifecyclePrecondition { phase, .. } => (None, *phase),
            RefusalKind::LeaderLost { phase, .. } => (None, *phase),
            RefusalKind::IdentityMismatch { family, phase, .. }
            | RefusalKind::MissingConstructionIo { family, phase }
            | RefusalKind::UnsupportedFamily { family, phase, .. }
            | RefusalKind::BuildRefused { family, phase, .. }
            | RefusalKind::RegisterRefused { family, phase, .. }
            | RefusalKind::UnreadableIdentity { family, phase, .. }
            | RefusalKind::VerifyFailed { family, phase, .. } => (*family, *phase),
        }
    }

    fn assert_tags(
        kind: &RefusalKind,
        family: Option<RegisteredPoolFamily>,
        phase: RegistrationPhase,
    ) {
        assert_eq!(tags(kind), (family, phase), "kind: {kind:?}");
    }

    fn identity_shape(
        kind: &RefusalKind,
    ) -> Option<(
        Option<RegisteredPoolFamily>,
        RegistrationPhase,
        &IdentityMismatchShape,
    )> {
        match kind {
            RefusalKind::IdentityMismatch {
                family,
                phase,
                shape,
            } => Some((*family, *phase, shape)),
            _ => None,
        }
    }

    fn create2_shape(kind: &RefusalKind) -> Option<(Address, Address, String)> {
        match kind {
            RefusalKind::IdentityMismatch {
                shape:
                    IdentityMismatchShape::Create2 {
                        declared,
                        computed,
                        detail,
                    },
                ..
            } => Some((*declared, *computed, detail.clone())),
            _ => None,
        }
    }

    fn minted_shape(kind: &RefusalKind) -> Option<(Address, String)> {
        match kind {
            RefusalKind::IdentityMismatch {
                shape: IdentityMismatchShape::MintedVsRegistered { address, detail },
                ..
            } => Some((*address, detail.clone())),
            _ => None,
        }
    }

    fn build_failure(kind: &RefusalKind) -> Option<&BuildFailure> {
        match kind {
            RefusalKind::BuildRefused { failure, .. } => Some(failure),
            _ => None,
        }
    }

    fn register_reason(kind: &RefusalKind) -> Option<&RegisterRefusal> {
        match kind {
            RefusalKind::RegisterRefused { reason, .. } => Some(reason),
            _ => None,
        }
    }

    fn verify_failure(kind: &RefusalKind) -> Option<(bool, VerifyOrigin)> {
        match kind {
            RefusalKind::VerifyFailed { fatal, origin, .. } => Some((*fatal, *origin)),
            _ => None,
        }
    }

    fn snapshot_reason(kind: &RefusalKind) -> Option<&SnapshotLoadReason> {
        match kind {
            RefusalKind::SnapshotLoadFailed { reason, .. } => Some(reason),
            _ => None,
        }
    }

    fn lifecycle_precondition(kind: &RefusalKind) -> Option<LifecyclePrecondition> {
        match kind {
            RefusalKind::LifecyclePrecondition { reason, .. } => Some(*reason),
            _ => None,
        }
    }

    fn sample_address(byte: u8) -> Address {
        Address::repeat_byte(byte)
    }

    fn address_mismatch() -> AddressMismatch {
        AddressMismatch {
            chain_id: 1,
            factory: sample_address(0x11),
            deployer: sample_address(0x22),
            init_hash: B256::repeat_byte(0x33),
            expected: sample_address(0x44),
            computed: sample_address(0x55),
        }
    }

    fn identity_divergence() -> IdentityDivergence {
        IdentityDivergence::MintedVsRegistered {
            address: sample_address(0x44),
            detail: "minted != registered".to_owned(),
        }
    }

    fn spec_violation() -> SpecViolation {
        SpecViolation {
            field: "reserve0",
            value: SpecValue::U256(U256::MAX),
            bound: "uint112",
        }
    }

    #[test]
    fn refusal_kind_tag_set_is_closed_and_unique() {
        let kinds = [
            RefusalKind::MalformedInput {
                phase: RegistrationPhase::Intake,
                input: String::new(),
                detail: String::new(),
            },
            RefusalKind::IdentityMismatch {
                family: None,
                phase: RegistrationPhase::Identity,
                shape: IdentityMismatchShape::MintedVsRegistered {
                    address: sample_address(0x44),
                    detail: String::new(),
                },
            },
            RefusalKind::MissingConstructionIo {
                family: None,
                phase: RegistrationPhase::Build,
            },
            RefusalKind::UnsupportedFamily {
                family: None,
                phase: RegistrationPhase::Build,
                subject: UnsupportedSubject::Pool {
                    address: sample_address(0x01),
                },
                detail: String::new(),
            },
            RefusalKind::BuildRefused {
                family: None,
                phase: RegistrationPhase::Build,
                failure: BuildFailure::Transient(String::new()),
            },
            RefusalKind::RegisterRefused {
                family: None,
                phase: RegistrationPhase::Register,
                reason: RegisterRefusal::SpecViolation {
                    detail: String::new(),
                },
            },
            RefusalKind::UnreadableIdentity {
                family: None,
                phase: RegistrationPhase::Register,
                address: sample_address(0x01),
                detail: String::new(),
            },
            RefusalKind::SnapshotLoadFailed {
                phase: RegistrationPhase::Snapshot,
                reason: SnapshotLoadReason::Db {
                    detail: String::new(),
                },
            },
            RefusalKind::VerifyFailed {
                family: None,
                phase: RegistrationPhase::Verify,
                fatal: true,
                origin: VerifyOrigin::Mismatch,
                detail: String::new(),
            },
            RefusalKind::VerifyNotConfigured {
                phase: RegistrationPhase::Verify,
                detail: String::new(),
            },
            RefusalKind::LifecyclePrecondition {
                phase: RegistrationPhase::Lifecycle,
                reason: LifecyclePrecondition::MissingVerifyProvider,
            },
        ];

        let kind_tags: Vec<&str> = kinds.iter().map(RefusalKind::tag).collect();
        assert_eq!(kind_tags, REFUSAL_KIND_TAGS.to_vec());
        let unique: std::collections::BTreeSet<&str> = kind_tags.iter().copied().collect();
        assert_eq!(unique.len(), kind_tags.len(), "kind tags are unique");
    }

    /// The historical identity-mismatch vocabularies land on ONE refusal kind
    /// through ONE verdict: the register path's `CREATE2` recomputation, the
    /// builder's `CREATE2` check, and the minted-vs-registered parity guard.
    /// Nothing is lost in the mapping.
    #[test]
    fn identity_parity_vocabularies_land_on_one_refusal_kind() {
        let mismatch = address_mismatch();
        let create2 = IdentityDivergence::Create2(mismatch);

        let v2 = RefusalKind::from_identity_divergence(Some(RegisteredPoolFamily::V2), &create2);
        let v3 = RefusalKind::from_identity_divergence(Some(RegisteredPoolFamily::V3), &create2);
        let aerodrome = RefusalKind::from_identity_divergence(
            Some(RegisteredPoolFamily::AerodromeV2),
            &create2,
        );
        let builder = RefusalKind::from_builder_error(
            &PoolBuilderError::Identity(Box::new(create2.clone())),
            Some(RegisteredPoolFamily::V2),
            RegistrationPhase::Build,
        );
        let guard = RefusalKind::from_identity_divergence(None, &identity_divergence());

        for kind in [&v2, &v3, &aerodrome, &builder, &guard] {
            assert!(
                matches!(kind, RefusalKind::IdentityMismatch { .. }),
                "every identity-mismatch vocabulary lands on the identity-parity kind: {kind:?}"
            );
            assert_eq!(
                tags(kind).1,
                RegistrationPhase::Identity,
                "identity parity is the identity phase wherever it is raised"
            );
        }

        // The builder path carries the SAME verdict as the register path, so
        // the declared / recomputed pair survives there too — the builder no
        // longer discards it.
        assert_eq!(
            builder, v2,
            "one fact, one refusal: the register path and the build path agree"
        );

        // The declared / recomputed pair survives the register-path mapping.
        assert_eq!(
            identity_shape(&v2).unwrap().0,
            Some(RegisteredPoolFamily::V2)
        );
        let (declared, computed, detail) = create2_shape(&v2).unwrap();
        assert_eq!(declared, mismatch.expected);
        assert_eq!(computed, mismatch.computed);
        assert!(detail.contains("does not match CREATE2"));

        // The other two families tag themselves without forking the kind.
        assert_eq!(
            identity_shape(&v3).unwrap().0,
            Some(RegisteredPoolFamily::V3)
        );
        assert_eq!(
            identity_shape(&aerodrome).unwrap().0,
            Some(RegisteredPoolFamily::AerodromeV2)
        );

        // The parity guard's divergence survives verbatim.
        let (family, phase, _) = identity_shape(&guard).unwrap();
        assert_eq!(family, None);
        assert_eq!(phase, RegistrationPhase::Identity);
        let (address, detail) = minted_shape(&guard).unwrap();
        assert_eq!(address, sample_address(0x44));
        assert_eq!(detail, "minted != registered");
    }

    /// The identity-mismatch fact has ONE home (ADR-077 D3): the register
    /// path and the builder path both surface the SAME refusal for the same
    /// recomputed-vs-declared divergence, and the closed vocabulary names
    /// exactly one identity-mismatch kind.
    #[test]
    fn identity_mismatch_has_one_home_and_both_paths_surface_it() {
        assert_eq!(
            REFUSAL_KIND_TAGS
                .iter()
                .filter(|tag| **tag == "identity-mismatch")
                .count(),
            1,
            "exactly one identity-mismatch kind in the closed vocabulary"
        );

        let divergence = IdentityDivergence::Create2(address_mismatch());
        let register =
            RefusalKind::from_identity_divergence(Some(RegisteredPoolFamily::V2), &divergence);
        let build = RefusalKind::from_builder_error(
            &PoolBuilderError::Identity(Box::new(divergence)),
            Some(RegisteredPoolFamily::V2),
            RegistrationPhase::Build,
        );
        assert_eq!(
            register, build,
            "the register path and the build path surface the SAME identity refusal"
        );
        assert!(matches!(register, RefusalKind::IdentityMismatch { .. }));
        assert_eq!(register.tag(), "identity-mismatch");
    }

    #[test]
    fn register_mappers_carry_family_and_phase() {
        let address = sample_address(0x44);

        // The address-keyed families.
        for (kind, family) in [
            (
                RefusalKind::from_register_v2_error(&RegisterV2PoolError::AlreadyRegistered {
                    address,
                }),
                RegisteredPoolFamily::V2,
            ),
            (
                RefusalKind::from_register_v3_error(&RegisterV3PoolError::SpecViolation(
                    spec_violation(),
                )),
                RegisteredPoolFamily::V3,
            ),
            (
                RefusalKind::from_register_aerodrome_error(
                    &RegisterAerodromePoolError::AlreadyRegistered { address },
                ),
                RegisteredPoolFamily::AerodromeV2,
            ),
        ] {
            assert_tags(&kind, Some(family), RegistrationPhase::Register);
        }

        // Identity parity is the identity phase at the register door too.
        assert_tags(
            &RefusalKind::from_identity_divergence(
                Some(RegisteredPoolFamily::V2),
                &IdentityDivergence::Create2(address_mismatch()),
            ),
            Some(RegisteredPoolFamily::V2),
            RegistrationPhase::Identity,
        );

        // A no-io refusal at the identity phase, and a builder family abort.
        assert_tags(
            &RefusalKind::missing_construction_io(
                Some(RegisteredPoolFamily::V4),
                RegistrationPhase::Identity,
            ),
            Some(RegisteredPoolFamily::V4),
            RegistrationPhase::Identity,
        );
        assert_tags(
            &RefusalKind::from_builder_error(
                &PoolBuilderError::UnknownPoolIdentity { address },
                Some(RegisteredPoolFamily::V4),
                RegistrationPhase::Identity,
            ),
            Some(RegisteredPoolFamily::V4),
            RegistrationPhase::Identity,
        );

        let malformed = RefusalKind::malformed_input(
            "0xnope".to_owned(),
            "Invalid address '0xnope': bad hex".to_owned(),
        );
        assert_tags(&malformed, None, RegistrationPhase::Intake);
        assert!(matches!(
            malformed,
            RefusalKind::MalformedInput { ref input, .. } if input.as_str() == "0xnope"
        ));
    }

    #[test]
    fn build_mappers_carry_family_and_phase() {
        let address = sample_address(0x44);
        let build = RegistrationPhase::Build;

        // The family-agnostic build entry.
        assert_tags(
            &RefusalKind::missing_construction_io(None, build),
            None,
            build,
        );
        assert_tags(
            &RefusalKind::from_builder_error(
                &PoolBuilderError::Spec(SpecRefusal::V2Reserve),
                None,
                build,
            ),
            None,
            build,
        );

        // The spec refusal's reason is its log-only detail, so a refused build
        // never renders as a bare tag.
        let spec = RefusalKind::from_builder_error(
            &PoolBuilderError::Spec(SpecRefusal::CurveTooFewCoins),
            None,
            build,
        );
        assert_eq!(spec.detail(), Some("curve too few coins"));
        assert_eq!(spec.to_string(), "build-refused: curve too few coins");

        // Each family's build door names its own family tag.
        for (kind, family) in [
            (
                RefusalKind::from_builder_error(
                    &PoolBuilderError::Spec(SpecRefusal::V2Reserve),
                    Some(RegisteredPoolFamily::V2),
                    build,
                ),
                RegisteredPoolFamily::V2,
            ),
            (
                RefusalKind::from_builder_error(
                    &PoolBuilderError::Spec(SpecRefusal::CurveTooFewCoins),
                    Some(RegisteredPoolFamily::AerodromeV2),
                    build,
                ),
                RegisteredPoolFamily::AerodromeV2,
            ),
            (
                RefusalKind::from_builder_error(
                    &PoolBuilderError::Spec(SpecRefusal::NoCodeCoin),
                    Some(RegisteredPoolFamily::V4),
                    build,
                ),
                RegisteredPoolFamily::V4,
            ),
        ] {
            assert_tags(&kind, Some(family), build);
        }

        // The build door's register arm is the register phase, and its
        // minted-vs-registered parity guard is the identity phase.
        assert_tags(
            &RefusalKind::from_register_v2_error(&RegisterV2PoolError::AlreadyRegistered {
                address,
            }),
            Some(RegisteredPoolFamily::V2),
            RegistrationPhase::Register,
        );
        assert_tags(
            &RefusalKind::from_identity_divergence(
                Some(RegisteredPoolFamily::V4),
                &identity_divergence(),
            ),
            Some(RegisteredPoolFamily::V4),
            RegistrationPhase::Identity,
        );

        // The V3 construction route's refusals.
        assert_tags(
            &RefusalKind::from_construction_refusal(
                &ConstructionRefusal::UnsupportedFamily {
                    address,
                    detail: "no rung serves this pool".to_owned(),
                },
                Some(RegisteredPoolFamily::V3),
            ),
            Some(RegisteredPoolFamily::V3),
            build,
        );
        assert_tags(
            &RefusalKind::unreadable_identity(
                Some(RegisteredPoolFamily::V3),
                RegistrationPhase::Register,
                address,
                "registry GET answered with no readable V3 identity".to_owned(),
            ),
            Some(RegisteredPoolFamily::V3),
            RegistrationPhase::Register,
        );
    }

    #[test]
    fn construction_refusal_maps_into_the_build_taxonomy() {
        let address = sample_address(0x44);

        let unsupported = RefusalKind::from_construction_refusal(
            &ConstructionRefusal::UnsupportedFamily {
                address,
                detail: "no rung".to_owned(),
            },
            Some(RegisteredPoolFamily::V3),
        );
        assert_tags(
            &unsupported,
            Some(RegisteredPoolFamily::V3),
            RegistrationPhase::Build,
        );
        assert!(matches!(
            unsupported,
            RefusalKind::UnsupportedFamily {
                subject: UnsupportedSubject::Pool { .. },
                ..
            }
        ));

        let skipped = RefusalKind::from_construction_refusal(
            &ConstructionRefusal::Skipped(BuildFailure::HighFee),
            Some(RegisteredPoolFamily::V3),
        );
        assert_tags(
            &skipped,
            Some(RegisteredPoolFamily::V3),
            RegistrationPhase::Build,
        );
        assert_eq!(build_failure(&skipped), Some(&BuildFailure::HighFee));

        // The write door's typed refusal crosses as the registration refusal
        // it already is — the same fold `from_registration_verdict` produces,
        // so one refusal has one rendering wherever it crossed.
        let register = RegisterRefusal::SpecViolation {
            detail: "fee out of bounds".to_owned(),
        };
        let crossed = RefusalKind::from_construction_refusal(
            &ConstructionRefusal::Registration(register),
            Some(RegisteredPoolFamily::V3),
        );
        assert_tags(
            &crossed,
            Some(RegisteredPoolFamily::V3),
            RegistrationPhase::Register,
        );
        assert!(matches!(
            crossed,
            RefusalKind::RegisterRefused {
                family: Some(RegisteredPoolFamily::V3),
                phase: RegistrationPhase::Register,
                reason: RegisterRefusal::SpecViolation { .. },
            }
        ));
    }

    /// A builder failure paired with the typed arm it must keep.
    type BuilderFailureCase = (PoolBuilderError, fn(&BuildFailure) -> bool);

    /// The skip class: a builder failure that is an I/O, decode, or assembly
    /// fact keeps its own typed arm (the facts the shell's builder-error
    /// rendering interpolates) and stays retryable on the build-refusal
    /// taxonomy. The spec refusal is the exception — it is a pool fact, and
    /// `builder_mapper_carries_the_typed_refusal`'s loop cannot assert both
    /// classes at once.
    fn builder_failure_cases() -> [BuilderFailureCase; 7] {
        [
            (
                PoolBuilderError::Rpc(ProviderError::Timeout {
                    message: "blip".to_owned(),
                }),
                |failure| matches!(failure, BuildFailure::Rpc(_)),
            ),
            (
                PoolBuilderError::Decoding {
                    message: "bad bytes".to_owned(),
                },
                |failure| matches!(failure, BuildFailure::Decoding(_)),
            ),
            (
                PoolBuilderError::Db(DbError::Decode("bad row".to_owned())),
                |failure| matches!(failure, BuildFailure::Db(_)),
            ),
            (
                PoolBuilderError::MissingIdentity {
                    message: "incomplete key".to_owned(),
                },
                |failure| matches!(failure, BuildFailure::MissingIdentity(_)),
            ),
            (
                PoolBuilderError::TickAssembly(TickMapAssemblyError::Chain(
                    TickWordFetchError::FetchFailed,
                )),
                |failure| matches!(failure, BuildFailure::TickAssembly(_)),
            ),
            (
                PoolBuilderError::TickAssembly(TickMapAssemblyError::ChainUnavailable),
                |failure| matches!(failure, BuildFailure::TickAssembly(_)),
            ),
            (
                PoolBuilderError::TickAssembly(TickMapAssemblyError::Db(DbError::Decode(
                    "bad row".to_owned(),
                ))),
                |failure| matches!(failure, BuildFailure::TickAssembly(_)),
            ),
        ]
    }

    #[test]
    #[expect(clippy::expect_used)] // the mapper's carried failure payload is asserted present
    fn builder_mapper_carries_the_typed_refusal() {
        let address = sample_address(0x44);
        let build = RegistrationPhase::Build;

        // The loud class: identity and family-identity refusals.
        let create2 = RefusalKind::from_builder_error(
            &PoolBuilderError::Identity(Box::new(IdentityDivergence::Create2(address_mismatch()))),
            Some(RegisteredPoolFamily::V2),
            build,
        );
        assert_tags(
            &create2,
            Some(RegisteredPoolFamily::V2),
            RegistrationPhase::Identity,
        );
        let (declared, computed, _) = create2_shape(&create2).unwrap();
        assert_eq!(declared, address_mismatch().expected);
        assert_eq!(computed, address_mismatch().computed);

        let unknown_variant = RefusalKind::from_builder_error(
            &PoolBuilderError::UnknownVariant { factory: address },
            None,
            build,
        );
        assert_tags(&unknown_variant, None, build);
        assert!(matches!(
            unknown_variant,
            RefusalKind::UnsupportedFamily {
                subject: UnsupportedSubject::Factory { .. },
                ..
            }
        ));

        let unknown_identity = RefusalKind::from_builder_error(
            &PoolBuilderError::UnknownPoolIdentity { address },
            None,
            build,
        );
        assert_tags(&unknown_identity, None, build);
        assert!(matches!(
            unknown_identity,
            RefusalKind::UnsupportedFamily {
                subject: UnsupportedSubject::UnknownIdentity { .. },
                ..
            }
        ));

        for (err, expected) in builder_failure_cases() {
            let kind = RefusalKind::from_builder_error(&err, Some(RegisteredPoolFamily::V3), build);
            assert_tags(&kind, Some(RegisteredPoolFamily::V3), build);
            let failure = build_failure(&kind).expect("a builder failure is carried");
            assert!(expected(failure), "typed arm preserved: {err:?}");
            assert!(
                !BuildRefusal::classify(failure, PoolKind::V3, None).stable,
                "a builder I/O failure stays retryable: {err:?}"
            );
        }

        // The spec refusal keeps its typed arm AND classifies as the STABLE
        // class: the builder refused the pool itself, so re-building it against
        // the same block answers the same way and the crawl memoizes it.
        let spec = RefusalKind::from_builder_error(
            &PoolBuilderError::Spec(SpecRefusal::CurveBrokenPool),
            Some(RegisteredPoolFamily::V3),
            build,
        );
        assert_tags(&spec, Some(RegisteredPoolFamily::V3), build);
        let spec_failure = build_failure(&spec).expect("a builder failure is carried");
        assert!(matches!(
            spec_failure,
            BuildFailure::Spec(SpecRefusal::CurveBrokenPool)
        ));
        assert!(
            BuildRefusal::classify(spec_failure, PoolKind::V3, None).stable,
            "a spec refusal is a pool fact, never retried"
        );
    }

    /// The two fee refusals are stable pool facts: a preset that declares no
    /// compile-time fee and an on-chain `getFee` answer that is not a usable
    /// fraction re-read the same way on every retry, so the mapper keeps the
    /// typed fee arm and the classifier answers stable — the crawl memoizes a
    /// stable refusal against the pool's identity, so the pool never
    /// re-enqueues.
    #[test]
    #[expect(clippy::expect_used)] // the mapper's carried failure payload is asserted present
    fn fee_refusals_are_stable_pool_facts() {
        let address = sample_address(0x44);
        let build = RegistrationPhase::Build;

        for err in [
            PoolBuilderError::PerPoolFee {
                address,
                variant: DexVariant::AerodromeV2Volatile,
            },
            PoolBuilderError::AerodromeFee {
                address,
                refusal: V2FeeRefusal::FeeExceedsDenominator,
            },
        ] {
            let kind = RefusalKind::from_builder_error(&err, Some(RegisteredPoolFamily::V2), build);
            assert_tags(&kind, Some(RegisteredPoolFamily::V2), build);
            let failure = build_failure(&kind).expect("a builder failure is carried");
            assert!(
                matches!(failure, BuildFailure::Fee(_)),
                "the fee refusal keeps its own typed arm: {err:?}"
            );
            let refusal = BuildRefusal::classify(failure, PoolKind::V2, None);
            assert_eq!(refusal.outcome, RegistrationOutcome::BuildV2Refused);
            assert!(
                refusal.stable,
                "a fee refusal memoizes, never retries: {err:?}"
            );
            assert!(refusal.counts_as_skip);
        }
    }

    #[test]
    #[expect(clippy::expect_used)] // the mapper's carried failure payload is asserted present
    fn the_snapshot_intake_disagreement_is_a_stable_build_skip() {
        let build = RegistrationPhase::Build;
        let inconsistent =
            PoolBuilderError::TickAssembly(TickMapAssemblyError::InconsistentTickMap {
                word: 0,
                bit: 1,
                tick: 60,
                bitmap_bit: false,
                row_gross_positive: true,
            });
        let kind =
            RefusalKind::from_builder_error(&inconsistent, Some(RegisteredPoolFamily::V3), build);
        assert_tags(&kind, Some(RegisteredPoolFamily::V3), build);
        let failure = build_failure(&kind).expect("a builder failure is carried");
        assert!(
            matches!(failure, BuildFailure::TickMapInconsistent(_)),
            "the intake disagreement keeps its own type: {inconsistent:?}"
        );
        let refusal = BuildRefusal::classify(failure, PoolKind::V3, None);
        assert!(
            refusal.stable,
            "the snapshot disagreement is a session-stable refusal"
        );
        assert_eq!(
            refusal.outcome,
            RegistrationOutcome::BuildV3Refused,
            "it keeps the ordinary build-skip tag"
        );
        assert!(
            refusal.counts_as_skip,
            "it is an ordinary counted build skip"
        );
    }

    #[test]
    fn register_mapper_carries_the_insert_refusal() {
        let address = sample_address(0x44);

        // The address-keyed families share the two-variant insert shape.
        let spec_cases = [
            (
                RefusalKind::from_register_v2_error(&RegisterV2PoolError::SpecViolation(
                    spec_violation(),
                )),
                RegisteredPoolFamily::V2,
            ),
            (
                RefusalKind::from_register_v3_error(&RegisterV3PoolError::SpecViolation(
                    spec_violation(),
                )),
                RegisteredPoolFamily::V3,
            ),
            (
                RefusalKind::from_register_aerodrome_error(
                    &RegisterAerodromePoolError::SpecViolation(spec_violation()),
                ),
                RegisteredPoolFamily::AerodromeV2,
            ),
        ];
        for (kind, family) in spec_cases {
            assert_tags(&kind, Some(family), RegistrationPhase::Register);
            assert!(matches!(
                register_reason(&kind),
                Some(RegisterRefusal::SpecViolation { .. })
            ));
        }

        let already =
            RefusalKind::from_register_v2_error(&RegisterV2PoolError::AlreadyRegistered {
                address,
            });
        assert!(matches!(
            register_reason(&already),
            Some(RegisterRefusal::AlreadyRegistered {
                address: Some(found),
                ..
            }) if *found == address
        ));
    }

    #[test]
    fn verify_constructors_carry_the_fatal_classification() {
        let verify = RegistrationPhase::Verify;

        let mismatch = RefusalKind::verify_failed(
            verify,
            true,
            VerifyOrigin::Mismatch,
            "tick 1 disagrees".to_owned(),
        );
        assert_tags(&mismatch, None, verify);
        assert_eq!(
            verify_failure(&mismatch),
            Some((true, VerifyOrigin::Mismatch)),
            "a map divergence is the fatal tripwire"
        );

        let transport = RefusalKind::verify_failed(
            verify,
            false,
            VerifyOrigin::Transport,
            "timeout".to_owned(),
        );
        assert_tags(&transport, None, verify);
        assert_eq!(
            verify_failure(&transport),
            Some((false, VerifyOrigin::Transport)),
            "a read failure stays retryable"
        );

        // The lifecycle wrapper preserves the verify classification and names
        // its own phase.
        let lifecycle = RefusalKind::verify_failed(
            RegistrationPhase::Lifecycle,
            true,
            VerifyOrigin::Mismatch,
            "tick 1 disagrees".to_owned(),
        );
        assert_tags(&lifecycle, None, RegistrationPhase::Lifecycle);
        assert_eq!(
            verify_failure(&lifecycle),
            Some((true, VerifyOrigin::Mismatch))
        );

        for reason in [
            LifecyclePrecondition::MissingVerifyProvider,
            LifecyclePrecondition::MissingTickSpacing,
        ] {
            let kind = RefusalKind::lifecycle_precondition(reason);
            assert_tags(&kind, None, RegistrationPhase::Lifecycle);
            assert_eq!(lifecycle_precondition(&kind), Some(reason));
        }

        // The snapshot verify pipeline's origins, variant by variant.
        for (fatal, origin) in [
            (true, VerifyOrigin::ProtocolViolation),
            (true, VerifyOrigin::Mismatch),
            (false, VerifyOrigin::ProviderConstruction),
            (false, VerifyOrigin::Transport),
            (true, VerifyOrigin::Other),
        ] {
            let kind = RefusalKind::verify_failed(verify, fatal, origin, String::new());
            assert_tags(&kind, None, verify);
            assert_eq!(verify_failure(&kind), Some((fatal, origin)), "{origin:?}");
        }

        let not_configured =
            RefusalKind::verify_not_configured(verify, "set the rpc url".to_owned());
        assert_tags(&not_configured, None, verify);
        assert!(matches!(
            not_configured,
            RefusalKind::VerifyNotConfigured { .. }
        ));
    }

    #[test]
    fn snapshot_load_constructor_carries_the_reason() {
        let db = RefusalKind::snapshot_load_failed(SnapshotLoadReason::Db {
            detail: DbError::Decode("bad row".to_owned()).to_string(),
        });
        assert_tags(&db, None, RegistrationPhase::Snapshot);
        assert!(matches!(
            snapshot_reason(&db),
            Some(SnapshotLoadReason::Db { .. })
        ));

        let hex = RefusalKind::snapshot_load_failed(SnapshotLoadReason::Decode {
            detail: HexError::InvalidHex("zz".to_owned()).to_string(),
        });
        assert_tags(&hex, None, RegistrationPhase::Snapshot);
        assert!(matches!(
            snapshot_reason(&hex),
            Some(SnapshotLoadReason::Decode { .. })
        ));

        let range = RefusalKind::snapshot_load_failed(SnapshotLoadReason::OutOfRange {
            detail: "liquidity out of range".to_owned(),
        });
        assert_tags(&range, None, RegistrationPhase::Snapshot);
        assert!(matches!(
            snapshot_reason(&range),
            Some(SnapshotLoadReason::OutOfRange { .. })
        ));
    }

    #[test]
    fn build_refusals_carry_the_stable_vs_transient_taxonomy() {
        for (failure, stable) in [
            (BuildFailure::HookedPool, true),
            (BuildFailure::DynamicFee, true),
            (BuildFailure::HighFee, true),
            (BuildFailure::Fee("no preset fee".to_owned()), true),
            (BuildFailure::Rpc("blip".to_owned()), false),
            (BuildFailure::Spec(SpecRefusal::V2Reserve), true),
            (BuildFailure::Decoding("bad bytes".to_owned()), false),
            (BuildFailure::Db("bad row".to_owned()), false),
            (
                BuildFailure::MissingIdentity("incomplete".to_owned()),
                false,
            ),
            (BuildFailure::TickAssembly("desync".to_owned()), false),
            (
                BuildFailure::TickMapInconsistent("word/bit".to_owned()),
                true,
            ),
            (BuildFailure::Transient("blip".to_owned()), false),
        ] {
            let kind = RefusalKind::from_construction_refusal(
                &ConstructionRefusal::Skipped(failure.clone()),
                Some(RegisteredPoolFamily::V2),
            );
            assert_eq!(build_failure(&kind), Some(&failure));
            assert_eq!(
                BuildRefusal::classify(&failure, PoolKind::V2, None).stable,
                stable,
                "the carried failure classifies through the ledger's one taxonomy"
            );
        }
    }

    // ── ADR-078 D3 step 2: the write door's verdict folds losslessly ─────
    //
    // The door hands the ledger the shared register-refusal payload (the same
    // type the direct-entry mappers build), so the fold must land EXACTLY the
    // `RefusalKind` those mappers produce: a converged caller observes the
    // same refusal the direct path returned.

    /// Fold a refused door verdict and unwrap the ledger refusal.
    #[expect(clippy::expect_used)] // the refused fold is asserted to refuse by construction
    fn fold_refusal(family: RegisteredPoolFamily, refusal: RegisterRefusal) -> RefusalKind {
        RefusalKind::from_registration_verdict(RegistrationVerdict::Refused { family, refusal })
            .expect_err("a refused verdict folds to the register refusal")
    }

    #[test]
    fn the_door_verdict_folds_v2_onto_the_direct_entrys_refusal() {
        let address = Address::from([0x11u8; 20]);
        assert_eq!(
            fold_refusal(
                RegisteredPoolFamily::V2,
                RegisterRefusal::AlreadyRegistered {
                    address: Some(address),
                    pool_key: None,
                    detail: format!("{:?}", RegisterV2PoolError::AlreadyRegistered { address }),
                },
            ),
            RefusalKind::from_register_v2_error(&RegisterV2PoolError::AlreadyRegistered {
                address
            }),
        );
        assert_eq!(
            fold_refusal(
                RegisteredPoolFamily::V2,
                RegisterRefusal::SpecViolation {
                    detail: spec_violation().to_string(),
                },
            ),
            RefusalKind::from_register_v2_error(&RegisterV2PoolError::SpecViolation(
                spec_violation()
            )),
        );
    }

    #[test]
    fn the_door_verdict_folds_v3_onto_the_direct_entrys_refusal() {
        let address = Address::from([0x22u8; 20]);
        assert_eq!(
            fold_refusal(
                RegisteredPoolFamily::V3,
                RegisterRefusal::AlreadyRegistered {
                    address: Some(address),
                    pool_key: None,
                    detail: format!("{:?}", RegisterV3PoolError::AlreadyRegistered { address }),
                },
            ),
            RefusalKind::from_register_v3_error(&RegisterV3PoolError::AlreadyRegistered {
                address
            }),
        );
        assert_eq!(
            fold_refusal(
                RegisteredPoolFamily::V3,
                RegisterRefusal::SpecViolation {
                    detail: spec_violation().to_string(),
                },
            ),
            RefusalKind::from_register_v3_error(&RegisterV3PoolError::SpecViolation(
                spec_violation()
            )),
        );
    }

    #[test]
    fn the_door_verdict_folds_aerodrome_onto_the_direct_entrys_refusal() {
        let address = Address::from([0xaeu8; 20]);
        assert_eq!(
            fold_refusal(
                RegisteredPoolFamily::AerodromeV2,
                RegisterRefusal::AlreadyRegistered {
                    address: Some(address),
                    pool_key: None,
                    detail: format!(
                        "{:?}",
                        RegisterAerodromePoolError::AlreadyRegistered { address }
                    ),
                },
            ),
            RefusalKind::from_register_aerodrome_error(
                &RegisterAerodromePoolError::AlreadyRegistered { address }
            ),
        );
        assert_eq!(
            fold_refusal(
                RegisteredPoolFamily::AerodromeV2,
                RegisterRefusal::SpecViolation {
                    detail: spec_violation().to_string(),
                },
            ),
            RefusalKind::from_register_aerodrome_error(&RegisterAerodromePoolError::SpecViolation(
                spec_violation()
            )),
        );
    }

    #[test]
    fn the_door_verdict_folds_v4_onto_the_ledger_refusal() {
        let (manager, pool_id) = (Address::from([0x44u8; 20]), [0xeeu8; 32]);
        let v4_duplicate = RegisterV4PoolError::AlreadyRegistered {
            pool_manager: manager,
            pool_id,
        };
        let cases = [
            (
                RegisterRefusal::Admission {
                    failure: BuildFailure::HookedPool,
                    hook_flags: Some(0x00C0),
                    fee: None,
                },
                RegisterRefusal::Admission {
                    failure: BuildFailure::HookedPool,
                    hook_flags: Some(0x00C0),
                    fee: None,
                },
            ),
            (
                RegisterRefusal::Admission {
                    failure: BuildFailure::DynamicFee,
                    hook_flags: None,
                    fee: Some(0x0080_0000),
                },
                RegisterRefusal::Admission {
                    failure: BuildFailure::DynamicFee,
                    hook_flags: None,
                    fee: Some(0x0080_0000),
                },
            ),
            (
                RegisterRefusal::Admission {
                    failure: BuildFailure::HighFee,
                    hook_flags: None,
                    fee: Some(1_000_001),
                },
                RegisterRefusal::Admission {
                    failure: BuildFailure::HighFee,
                    hook_flags: None,
                    fee: Some(1_000_001),
                },
            ),
            (
                RegisterRefusal::AlreadyRegistered {
                    address: None,
                    pool_key: Some((manager, pool_id)),
                    detail: format!("{v4_duplicate:?}"),
                },
                RegisterRefusal::AlreadyRegistered {
                    address: None,
                    pool_key: Some((manager, pool_id)),
                    detail: format!("{v4_duplicate:?}"),
                },
            ),
            (
                RegisterRefusal::SpecViolation {
                    detail: spec_violation().to_string(),
                },
                RegisterRefusal::SpecViolation {
                    detail: spec_violation().to_string(),
                },
            ),
        ];
        for (door_refusal, ledger_reason) in cases {
            let kind = fold_refusal(RegisteredPoolFamily::V4, door_refusal);
            assert_tags(
                &kind,
                Some(RegisteredPoolFamily::V4),
                RegistrationPhase::Register,
            );
            assert_eq!(
                kind,
                RefusalKind::RegisterRefused {
                    family: Some(RegisteredPoolFamily::V4),
                    phase: RegistrationPhase::Register,
                    reason: ledger_reason,
                },
            );
        }
    }

    #[test]
    fn the_door_folds_the_balance_vector_duplicate_onto_the_typed_refusal() {
        // The state inserts for these families panic on a duplicate; the door
        // pre-checks and refuses AS DATA — the fold carries the door's own
        // rendering (there is no legacy mapper to equal).
        for family in [
            RegisteredPoolFamily::Curve,
            RegisteredPoolFamily::BalancerWeighted,
            RegisteredPoolFamily::BalancerStable,
        ] {
            let address = Address::from([0x71u8; 20]);
            let kind = fold_refusal(
                family,
                RegisterRefusal::AlreadyRegistered {
                    address: Some(address),
                    pool_key: None,
                    detail: format!("pool already registered: {address}"),
                },
            );
            assert_tags(&kind, Some(family), RegistrationPhase::Register);
            assert!(matches!(
                register_reason(&kind),
                Some(RegisterRefusal::AlreadyRegistered {
                    address: Some(hit),
                    pool_key: None,
                    detail,
                }) if *hit == address && *detail == format!("pool already registered: {address}")
            ));
        }
    }

    #[test]
    fn the_door_registered_verdict_folds_to_the_pool_id_and_carries_the_family_tag() {
        for family in [
            RegisteredPoolFamily::V2,
            RegisteredPoolFamily::V3,
            RegisteredPoolFamily::V4,
            RegisteredPoolFamily::Curve,
            RegisteredPoolFamily::BalancerWeighted,
            RegisteredPoolFamily::BalancerStable,
            RegisteredPoolFamily::AerodromeV2,
        ] {
            assert_eq!(
                RefusalKind::from_registration_verdict(RegistrationVerdict::registered(7, family)),
                Ok(7),
            );
            let kind = fold_refusal(
                family,
                RegisterRefusal::SpecViolation {
                    detail: "x".to_owned(),
                },
            );
            assert_tags(&kind, Some(family), RegistrationPhase::Register);
        }
    }

    // ── fact-named settlement ───────────────────────────────────────────────

    fn pool_key(byte: u8) -> PreBuildIdentity {
        PreBuildIdentity::Address(alloy::primitives::Address::from([byte; 20]))
    }

    fn refusal_record() -> UnregistrableRecord {
        UnregistrableRecord {
            outcome: RegistrationOutcome::BuildV3Refused,
            counts_as_skip: true,
        }
    }

    fn hooked_refusal_record() -> UnregistrableRecord {
        UnregistrableRecord {
            outcome: RegistrationOutcome::V4HookRejected,
            counts_as_skip: false,
        }
    }

    fn capability_record() -> UnregistrableRecord {
        UnregistrableRecord {
            outcome: RegistrationOutcome::UnsupportedCapability,
            counts_as_skip: true,
        }
    }

    /// The ledger's own displaced-standing reports, captured so "reported once"
    /// is counted rather than described.
    #[derive(Clone, Default)]
    struct ReportCapture {
        messages: Arc<Mutex<Vec<String>>>,
    }

    impl ReportCapture {
        fn messages(&self) -> Vec<String> {
            self.messages.lock().unwrap().clone()
        }

        fn count(&self, needle: &str) -> usize {
            self.messages()
                .iter()
                .filter(|message| message.contains(needle))
                .count()
        }
    }

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for ReportCapture {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _ctx: tracing_subscriber::layer::Context<'_, S>,
        ) {
            if *event.metadata().level() != tracing::Level::WARN {
                return;
            }
            if let Some(message) = degenbot_core::log_capture::MessageVisitor::capture(event) {
                self.messages.lock().unwrap().push(message);
            }
        }
    }

    /// Run `f` with the ledger's WARN reports captured.
    ///
    /// The capture is thread-local so parallel tests keep their own; a callsite's
    /// interest is process-global, so a bare registry is installed first to paint
    /// every callsite enabled (the same once-per-process slot every span-capture
    /// test paints).
    fn with_report_capture<R>(f: impl FnOnce() -> R) -> (R, ReportCapture) {
        use tracing_subscriber::layer::SubscriberExt;
        let _ = tracing::subscriber::set_global_default(tracing_subscriber::registry());
        let capture = ReportCapture::default();
        let subscriber = tracing_subscriber::registry().with(capture.clone());
        let settled = tracing::subscriber::with_default(subscriber, f);
        (settled, capture)
    }

    /// The completed verify lifecycle is EVIDENCE that a settled stable refusal
    /// was stale, so the fact displaces it — reported once, and a repeated
    /// completion is a silent no-op.
    #[test]
    fn verify_completed_displaces_stable_refusal_and_reports_once() {
        let ledgers = RegistrationLedgerHandle::new();
        let pool = pool_key(0x31);
        let (settlements, capture) = with_report_capture(|| {
            (
                ledgers.record_stable_build_refusal(pool, refusal_record()),
                ledgers.record_completed_verification(pool),
                ledgers.record_completed_verification(pool),
            )
        });
        assert_eq!(settlements.0, Ok(Settlement::Settled));
        assert_eq!(
            settlements.1,
            Settlement::Displaced(PoolStanding::Unregistrable(refusal_record()))
        );
        assert_eq!(settlements.2, Settlement::AlreadySettled);
        assert_eq!(
            capture.count("a completed verify lifecycle retracts"),
            1,
            "one displacement, one report: {:?}",
            capture.messages()
        );
        assert!(ledgers.pool_verified(&pool));
        assert!(ledgers.unregistrable_record(Some(&pool)).is_none());
        assert_eq!(ledgers.verified_pool_count(), 1);
    }

    /// A verified pool is a REGISTERED pool, so it cannot also refuse stably:
    /// the contradiction is typed, nothing settles, and no report claims a
    /// displacement that did not happen.
    #[test]
    fn stable_build_refusal_against_verified_pool_is_contradiction() {
        let ledgers = RegistrationLedgerHandle::new();
        let pool = pool_key(0x32);
        assert_eq!(
            ledgers.record_completed_verification(pool),
            Settlement::Settled
        );
        let (outcome, capture) =
            with_report_capture(|| ledgers.record_stable_build_refusal(pool, refusal_record()));
        assert_eq!(
            outcome,
            Err(Box::new(PoolStandingConflict {
                key: pool,
                settled: PoolStanding::Verified,
                attempted: PoolStanding::Unregistrable(refusal_record()),
            }))
        );
        assert_eq!(
            ledgers.pool_standing(&pool),
            Some(PoolStanding::Verified),
            "a contradiction leaves the settled standing in force"
        );
        assert!(capture.messages().is_empty(), "{:?}", capture.messages());
    }

    /// A static composition fact and a verify lifecycle answer different
    /// questions, so the refusal is the stronger evidence: it displaces the
    /// verification and says so.
    #[test]
    fn capability_refusal_against_verified_pool_displaces_and_reports() {
        let ledgers = RegistrationLedgerHandle::new();
        let pool = pool_key(0x33);
        assert_eq!(
            ledgers.record_completed_verification(pool),
            Settlement::Settled
        );
        let (settled, capture) =
            with_report_capture(|| ledgers.record_capability_refusal(pool, capability_record()));
        assert_eq!(settled, Settlement::Displaced(PoolStanding::Verified));
        assert_eq!(
            capture.count("a permanent capability refusal supersedes"),
            1,
            "{:?}",
            capture.messages()
        );
        assert_eq!(
            ledgers.pool_standing(&pool),
            Some(PoolStanding::Unregistrable(capability_record())),
            "the permanent refusal is evidence that outranks the verified standing"
        );
        assert_eq!(ledgers.verified_pool_count(), 0);
    }

    /// The engine's path registry holds the signature, so a completed
    /// registration displaces a settled deny and reports the reversal.
    #[test]
    fn completed_registration_displaces_rejected_path_and_reports() {
        let ledgers = RegistrationLedgerHandle::new();
        let sig: HopSignature = vec![(9, true), (10, false)];
        assert_eq!(
            ledgers.record_route_capability_rejection(sig.clone()),
            Ok(Settlement::Settled)
        );
        let (settled, capture) =
            with_report_capture(|| ledgers.record_completed_registration(&sig));
        assert_eq!(
            settled,
            Settlement::Displaced(PathStanding::Rejected(PathDenial::RouteCapability))
        );
        assert_eq!(
            capture.count("a completed registration retracts"),
            1,
            "{:?}",
            capture.messages()
        );
        assert!(ledgers.path_registered(&sig));
        assert!(!ledgers.path_rejected(&sig));
    }

    /// A whole-route capability refusal is not evidence against a registration
    /// the engine already holds: the typed contradiction retains the
    /// registration and the caller reports it where it asked.
    #[test]
    fn route_capability_refusal_on_registered_path_retains_registration() {
        let ledgers = RegistrationLedgerHandle::new();
        let sig: HopSignature = vec![(11, true), (12, true)];
        assert_eq!(
            ledgers.record_completed_registration(&sig),
            Settlement::Settled
        );
        assert_eq!(
            ledgers.record_route_capability_rejection(sig.clone()),
            Err(Box::new(PathStandingConflict {
                hop_sig: sig.clone(),
                settled: PathStanding::Registered,
                attempted: PathStanding::Rejected(PathDenial::RouteCapability),
            }))
        );
        assert_eq!(
            ledgers.path_standing(&sig),
            Some(PathStanding::Registered),
            "the registration stands"
        );
        assert!(ledgers.path_registered(&sig));
    }

    /// A first denial stands whatever class it recorded: the two denial classes
    /// are different facts about one signature and neither is evidence against
    /// the other, so a later class never rewrites the first record.
    #[test]
    fn a_first_path_denial_keeps_its_class_against_a_different_one() {
        let ledgers = RegistrationLedgerHandle::new();
        let sig: HopSignature = vec![(15, true), (16, false)];
        assert_eq!(
            ledgers.admit_path(&[15, 16], None, Some(&[true, false]), PolicyVerdict::Denied),
            PathAdmission::PolicyDenied
        );
        assert_eq!(ledgers.path_denial(&sig), Some(PathDenial::Policy));
        assert_eq!(
            ledgers.record_route_capability_rejection(sig.clone()),
            Ok(Settlement::AlreadySettled),
            "a route fact does not outrank a settled policy deny"
        );
        assert_eq!(
            ledgers.path_standing(&sig),
            Some(PathStanding::Rejected(PathDenial::Policy)),
            "the first denial's class is the standing's class"
        );
        assert_eq!(
            ledgers.admit_path(
                &[15, 16],
                None,
                Some(&[true, false]),
                PolicyVerdict::Admitted
            ),
            PathAdmission::RejectedPathMemo {
                denial: PathDenial::Policy
            }
        );
    }

    /// Every fact's repeat is idempotent and silent: the first record stands,
    /// and no displaced-standing report claims a displacement.
    #[test]
    fn each_repeated_fact_is_already_settled_and_reports_nothing() {
        let ledgers = RegistrationLedgerHandle::new();
        let refused = pool_key(0x34);
        let verified = pool_key(0x35);
        let refused_by_capability = pool_key(0x36);
        let registered: HopSignature = vec![(13, true)];
        let rejected: HopSignature = vec![(14, false)];
        let ((), capture) = with_report_capture(|| {
            for _ in 0..2 {
                if ledgers.pool_verified(&verified) {
                    assert_eq!(
                        ledgers.record_stable_build_refusal(refused, refusal_record()),
                        Ok(Settlement::AlreadySettled),
                        "a repeated refusal keeps the first record"
                    );
                    assert_eq!(
                        ledgers.record_completed_verification(verified),
                        Settlement::AlreadySettled
                    );
                    assert_eq!(
                        ledgers
                            .record_capability_refusal(refused_by_capability, capability_record()),
                        Settlement::AlreadySettled
                    );
                    assert_eq!(
                        ledgers.record_completed_registration(&registered),
                        Settlement::AlreadySettled
                    );
                    assert_eq!(
                        ledgers.record_route_capability_rejection(rejected.clone()),
                        Ok(Settlement::AlreadySettled),
                        "a repeated rejection keeps the first record"
                    );
                    continue;
                }
                assert_eq!(
                    ledgers.record_stable_build_refusal(refused, refusal_record()),
                    Ok(Settlement::Settled)
                );
                assert_eq!(
                    ledgers.record_completed_verification(verified),
                    Settlement::Settled
                );
                assert_eq!(
                    ledgers.record_capability_refusal(refused_by_capability, capability_record()),
                    Settlement::Settled
                );
                assert_eq!(
                    ledgers.record_completed_registration(&registered),
                    Settlement::Settled
                );
                assert_eq!(
                    ledgers.record_route_capability_rejection(rejected.clone()),
                    Ok(Settlement::Settled)
                );
            }
        });
        assert!(
            capture.messages().is_empty(),
            "a repeat displaces nothing: {:?}",
            capture.messages()
        );
        assert_eq!(
            ledgers.unregistrable_record(Some(&refused)),
            Some(refusal_record())
        );
    }

    /// Two facts about one pool arrive from many seats at once. Each fact
    /// settles in ONE store acquisition, so every answer is a real transition of
    /// one standing: the first fact settles, later ones repeat or displace, and
    /// the key never holds two answers.
    #[test]
    fn concurrent_fact_transitions_leave_one_coherent_standing() {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        enum Fact {
            Verification,
            Capability,
        }

        let ledgers = RegistrationLedgerHandle::new();
        let pool = pool_key(0x41);
        let seats = 8;
        let barrier = Arc::new(Barrier::new(seats));
        let mut threads = Vec::new();
        for seat in 0..seats {
            let ledgers = ledgers.clone();
            let barrier = Arc::clone(&barrier);
            threads.push(std::thread::spawn(move || {
                let verification = || ledgers.record_completed_verification(pool);
                let capability = || ledgers.record_capability_refusal(pool, capability_record());
                barrier.wait();
                if seat % 2 == 0 {
                    [
                        (Fact::Verification, verification()),
                        (Fact::Capability, capability()),
                    ]
                } else {
                    [
                        (Fact::Capability, capability()),
                        (Fact::Verification, verification()),
                    ]
                }
            }));
        }
        let applied: Vec<(Fact, Settlement<PoolStanding>)> = threads
            .into_iter()
            .flat_map(|thread| thread.join().unwrap())
            .collect();

        assert_eq!(applied.len(), seats * 2);
        assert_eq!(
            applied
                .iter()
                .filter(|(_, settlement)| matches!(settlement, Settlement::Settled))
                .count(),
            1,
            "exactly one fact found the key empty: {applied:?}"
        );
        for (fact, settlement) in &applied {
            let Settlement::Displaced(displaced) = settlement else {
                continue;
            };
            match fact {
                Fact::Verification => assert!(
                    matches!(displaced, PoolStanding::Unregistrable(_)),
                    "a completion displaces a refusal, never a completion: {displaced:?}"
                ),
                Fact::Capability => assert_eq!(
                    *displaced,
                    PoolStanding::Verified,
                    "a capability refusal displaces a verification, never a refusal"
                ),
            }
        }
        let standing = ledgers.pool_standing(&pool).unwrap();
        let verified = ledgers.pool_verified(&pool);
        assert_eq!(
            verified,
            matches!(standing, PoolStanding::Verified),
            "the key holds one standing: {standing:?}"
        );
        assert_eq!(
            ledgers.unregistrable_record(Some(&pool)).is_some(),
            !verified
        );
    }
}

/// A deny arriving on a registered signature answers the dup fast-path and is
/// never settled by the gate.
#[test]
fn the_gate_answers_a_registered_signature_before_its_policy_verdict() {
    let ledger = RegistrationLedgerHandle::new();
    let registered = vec![(7u64, true)];
    assert_eq!(
        ledger.record_completed_registration(&registered),
        Settlement::Settled
    );
    assert_eq!(
        ledger.admit_path(&[7], None, Some(&[true]), PolicyVerdict::Denied),
        PathAdmission::AlreadyRegistered,
        "a registered signature is never also rejected"
    );
    assert_eq!(
        ledger.path_standing(&registered),
        Some(PathStanding::Registered)
    );
}

/// The handle is the store's sharing seam: every clone observes one ledger,
/// so two capabilities cannot hold two truths.
#[test]
fn the_ledger_handle_shares_one_store() {
    let handle = RegistrationLedgerHandle::new();
    let same_store = handle.clone();
    let key = PreBuildIdentity::Address(alloy::primitives::Address::from([0x04u8; 20]));

    assert_eq!(
        same_store.record_completed_verification(key),
        Settlement::Settled
    );
    assert!(handle.pool_verified(&key));
    assert_eq!(handle.verified_pool_count(), 1);
}

// ── The fold reports the registration-skip fact ────────────────────────────

#[cfg(test)]
mod census_reporting_tests {
    use super::{OutcomeLabel, PipelineReport, RegistrationOutcome, RegistrationUnitOutcome};
    use crate::census::{test_probe, CensusEvent};

    fn recorded_reasons(
        report: &mut PipelineReport,
        outcomes: &[RegistrationUnitOutcome],
    ) -> Vec<Option<&'static str>> {
        test_probe::take();
        for outcome in outcomes {
            report.absorb(outcome);
        }
        test_probe::take()
            .into_iter()
            .map(|event| match event {
                CensusEvent::RegistrationSkip { reason } => Some(reason),
                _ => None,
            })
            .collect()
    }

    /// The fold is the one reporter: each unit outcome reports exactly one
    /// registration-skip fact at classification, so the metric moves with the
    /// counters and no driver sends a reason string back.
    #[test]
    fn the_fold_reports_one_registration_skip_fact_per_unit() {
        let mut report = PipelineReport::default();
        let reasons = recorded_reasons(
            &mut report,
            &[
                RegistrationUnitOutcome::Skip {
                    label: OutcomeLabel::Vocabulary(RegistrationOutcome::BuildV3Refused),
                    counts_as_skip: true,
                    detail: None,
                },
                RegistrationUnitOutcome::Cap,
                RegistrationUnitOutcome::RegisterFailed { detail: None },
                // Both dedup producers fold to this one outcome — one fact.
                RegistrationUnitOutcome::Registered {
                    created: false,
                    v4_hops: 0,
                },
            ],
        );
        assert_eq!(
            reasons,
            [
                Some("pool-build-error"),
                Some("path-cap"),
                Some("register-fail"),
                Some("dup")
            ]
        );
    }

    /// A created registration and a counted rejection move no census fact.
    #[test]
    fn a_created_registration_and_a_rejection_record_no_fact() {
        let mut report = PipelineReport::default();
        let reasons = recorded_reasons(
            &mut report,
            &[
                RegistrationUnitOutcome::Registered {
                    created: true,
                    v4_hops: 0,
                },
                RegistrationUnitOutcome::Reject { detail: None },
            ],
        );
        assert_eq!(reasons, [] as [Option<&str>; 0]);
    }
}
