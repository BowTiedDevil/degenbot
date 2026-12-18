use alloy::primitives::Address;
use degenbot_pools::RegisteredPoolFamily;

use super::super::{BuildFailure, RegisterRefusal};

// ── The refusal vocabulary ──────────────────────────────────────────────────
//
// One closed vocabulary for every registration-phase refusal. Family and
// phase ride as DATA on a variant, never as forked variants per family, and
// the load-bearing classifications ride there too: the stable-vs-transient
// build-refusal taxonomy ([`BuildFailure`]) and the fatal-vs-transient verify
// split. The per-family register / build / lifecycle / verify enums are gone
// (ADR-077 D2): every throw site constructs a `RefusalKind`, and the FFI's
// one mapper renders it.

/// The phase of the registration pipeline a refusal arose in.
///
/// Phase rides as data on a [`RefusalKind`] variant, so one family's register
/// and build refusals are one variant carrying different tags rather than
/// forked variants.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum RegistrationPhase {
    /// Intake: an operator-supplied address or list entry that would not
    /// parse.
    Intake,
    /// Identity resolution: the `CREATE2` / EIP-1167 recomputation and the
    /// minted-vs-registered parity guard.
    Identity,
    /// Pool construction: the builder run and the construction-route rung
    /// walk.
    Build,
    /// The registry insert (`BotState::register_*_pool`).
    Register,
    /// The snapshot store: loading or decoding a persisted snapshot.
    Snapshot,
    /// The liquidity-map verify tripwire.
    Verify,
    /// The verify-lifecycle orchestration around the verify steps.
    Lifecycle,
}

// The family tag a refusal carries is `RegisteredPoolFamily` — the one family
// tag, owned by `degenbot-pools` beside the pool registry, so the write door's
// verdict and this ledger's refusals cannot name a family differently. `None`
// on a [`RefusalKind`] means the refusal is family-agnostic (a malformed input
// line, a missing construction I/O).

/// The identity-parity refusal shape — the ONE home of the historical
/// identity-mismatch vocabularies.
///
/// The construction side owns identity parity: the register path's `CREATE2`
/// recomputation, the builder's `CREATE2` check, and the minted-vs-registered
/// parity guard all describe the same refusal — a recomputed or minted
/// identity that disagrees with the declared or registered one — and all
/// arrive here through the one [`IdentityDivergence`] verdict.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum IdentityMismatchShape {
    /// A `CREATE2` / EIP-1167 recomputation disagreed with the declared
    /// address: the declared and recomputed addresses ride verbatim, and the
    /// full source rendering (chain, factory, deployer, init hash) rides in
    /// `detail`.
    Create2 {
        /// The declared (expected) pool address.
        declared: Address,
        /// The recomputed address.
        computed: Address,
        /// The source rendering (log-only, never a label).
        detail: String,
    },
    /// A freshly minted construction identity disagreed with the identity the
    /// registry of record holds — the field-by-field parity guard's
    /// divergence.
    MintedVsRegistered {
        /// The address the divergence concerns.
        address: Address,
        /// The field-by-field divergence (log-only).
        detail: String,
    },
    /// The deployment table holds no derivation for the declared address's
    /// `(chain, factory)`, so no recomputation was possible: the lookup key and
    /// the guard's own rendering (log-only) ride here.
    Unverifiable {
        /// The chain id used for the deployment lookup.
        chain_id: u64,
        /// The factory looked up.
        factory: Address,
        /// The guard's rendering (log-only, never a label).
        detail: String,
    },
}

/// Why a persisted snapshot could not be loaded.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum SnapshotLoadReason {
    /// A DB read failed.
    Db {
        /// The source rendering (log-only).
        detail: String,
    },
    /// A hex / tick decode failed.
    Decode {
        /// The source rendering (log-only).
        detail: String,
    },
    /// A value exceeded the range the snapshot store can hold.
    OutOfRange {
        /// The source rendering (log-only).
        detail: String,
    },
}

/// The provenance of a verify failure.
///
/// The fatal-vs-transient classification rides beside it on the
/// [`RefusalKind::VerifyFailed`] variant.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum VerifyOrigin {
    /// A typed map divergence — the tripwire.
    Mismatch,
    /// A per-call RPC read / transport failure.
    Transport,
    /// Verify-provider construction failed.
    ProviderConstruction,
    /// The verify protocol was violated (`insert()` with no snapshot stream
    /// in progress).
    ProtocolViolation,
    /// A failure outside the named categories.
    Other,
}

/// Why a verify-lifecycle precondition was unavailable.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum LifecyclePrecondition {
    /// A tracked pool reached a verify step with no provider configured.
    MissingVerifyProvider,
    /// The registered pool's immutable tick spacing was unavailable.
    MissingTickSpacing,
}

/// What a family-level refusal could not serve.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum UnsupportedSubject {
    /// No construction-route rung serves this pool address.
    Pool {
        /// The pool address no rung served.
        address: Address,
    },
    /// The factory has no built-in DEX variant preset.
    Factory {
        /// The factory with no preset.
        factory: Address,
    },
    /// No identity selector answered at this address.
    UnknownIdentity {
        /// The address no selector answered for.
        address: Address,
    },
}

/// The ONE closed refusal vocabulary the registration outcome ledger owns.
///
/// Every registration-phase refusal is a variant here. Family and phase ride
/// as data on the variant; so do the load-bearing classifications — a build
/// refusal carries the [`BuildFailure`] taxonomy (stable pool fact vs
/// retryable failure), and a verify refusal carries `fatal` (the mismatch
/// tripwire vs a transient read).
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum RefusalKind {
    /// Intake: an operator-supplied address or list entry would not parse.
    MalformedInput {
        /// The pipeline phase.
        phase: RegistrationPhase,
        /// The rejected input, verbatim.
        input: String,
        /// The parser's rendering (log-only).
        detail: String,
    },
    /// Identity parity: a recomputed or minted identity disagreed with the
    /// declared or registered one.
    IdentityMismatch {
        /// The family the refusal concerns.
        family: Option<RegisteredPoolFamily>,
        /// The pipeline phase (normally [`RegistrationPhase::Identity`];
        /// [`RefusalKind::at_phase`] can re-stamp it with the caller's phase).
        phase: RegistrationPhase,
        /// The divergence shape.
        shape: IdentityMismatchShape,
    },
    /// No `ConstructionIo` was attached, so no build could run.
    MissingConstructionIo {
        /// The family the refusal concerns.
        family: Option<RegisteredPoolFamily>,
        /// The pipeline phase.
        phase: RegistrationPhase,
    },
    /// A family-level stable refusal: no route rung serves the family, the
    /// factory has no preset, or no identity selector answered. Loud, never a
    /// benign skip.
    UnsupportedFamily {
        /// The family the refusal concerns.
        family: Option<RegisteredPoolFamily>,
        /// The pipeline phase.
        phase: RegistrationPhase,
        /// What could not be served.
        subject: UnsupportedSubject,
        /// The source rendering (log-only).
        detail: String,
    },
    /// A single-flight build leader vanished (panic or cancellation) without
    /// publishing an answer. Loud, never a benign counted skip.
    LeaderLost {
        /// The pipeline phase.
        phase: RegistrationPhase,
        /// What the flight key named.
        detail: String,
    },
    /// A construction refusal that keeps skip semantics; the
    /// stable-vs-transient classification rides on the carried
    /// [`BuildFailure`].
    BuildRefused {
        /// The family the refusal concerns.
        family: Option<RegisteredPoolFamily>,
        /// The pipeline phase.
        phase: RegistrationPhase,
        /// The typed build failure.
        failure: BuildFailure,
    },
    /// The registry insert refused (already registered / out-of-spec / V4
    /// admission).
    RegisterRefused {
        /// The family the refusal concerns.
        family: Option<RegisteredPoolFamily>,
        /// The pipeline phase.
        phase: RegistrationPhase,
        /// The insert refusal.
        reason: RegisterRefusal,
    },
    /// The registry GET answered an address with no readable identity of the
    /// expected family.
    UnreadableIdentity {
        /// The family the refusal concerns.
        family: Option<RegisteredPoolFamily>,
        /// The pipeline phase.
        phase: RegistrationPhase,
        /// The address that answered without a readable identity.
        address: Address,
        /// The source rendering (log-only).
        detail: String,
    },
    /// The persisted snapshot could not be loaded or decoded.
    SnapshotLoadFailed {
        /// The pipeline phase.
        phase: RegistrationPhase,
        /// The load failure.
        reason: SnapshotLoadReason,
    },
    /// A verification failed. `fatal` is the load-bearing classification: a
    /// mismatch or a protocol violation is the tripwire (never auto-repair);
    /// a read / transport / provider-construction failure is transient.
    VerifyFailed {
        /// The family the refusal concerns.
        family: Option<RegisteredPoolFamily>,
        /// The pipeline phase.
        phase: RegistrationPhase,
        /// The fatal-vs-transient classification.
        fatal: bool,
        /// Where the failure came from.
        origin: VerifyOrigin,
        /// The source rendering (log-only).
        detail: String,
    },
    /// Verification was requested but its configuration was absent — a fatal
    /// misconfiguration: the bot must never operate on an unverified map.
    VerifyNotConfigured {
        /// The pipeline phase.
        phase: RegistrationPhase,
        /// The missing-configuration rendering (log-only).
        detail: String,
    },
    /// A verify-lifecycle precondition was unavailable.
    LifecyclePrecondition {
        /// The pipeline phase.
        phase: RegistrationPhase,
        /// The missing precondition.
        reason: LifecyclePrecondition,
    },
}

/// Every refusal-kind tag, in declaration order — the closed set a
/// cross-language consumer builds its refusal labels from.
///
/// The bounded [`REGISTRATION_OUTCOMES`] tag list stays the pre-cutover
/// outcome vocabulary; this list is the refusal arm's own.
pub const REFUSAL_KIND_TAGS: [&str; 11] = [
    "malformed-input",
    "identity-mismatch",
    "missing-construction-io",
    "unsupported-family",
    "build-refused",
    "register-refused",
    "unreadable-identity",
    "snapshot-load-failed",
    "verify-failed",
    "verify-not-configured",
    "lifecycle-precondition",
];

impl RefusalKind {
    /// The bounded tag of this refusal kind.
    #[must_use]
    pub const fn tag(&self) -> &'static str {
        match self {
            Self::MalformedInput { .. } => "malformed-input",
            Self::IdentityMismatch { .. } => "identity-mismatch",
            Self::MissingConstructionIo { .. } => "missing-construction-io",
            Self::UnsupportedFamily { .. } => "unsupported-family",
            Self::LeaderLost { .. } => "leader-lost",
            Self::BuildRefused { .. } => "build-refused",
            Self::RegisterRefused { .. } => "register-refused",
            Self::UnreadableIdentity { .. } => "unreadable-identity",
            Self::SnapshotLoadFailed { .. } => "snapshot-load-failed",
            Self::VerifyFailed { .. } => "verify-failed",
            Self::VerifyNotConfigured { .. } => "verify-not-configured",
            Self::LifecyclePrecondition { .. } => "lifecycle-precondition",
        }
    }

    /// The source rendering (log-only) this refusal carries, when it carries
    /// one. Variants whose message is interpolated from typed facts
    /// (`RegisterRefusal::Admission`, the V4 admission classes) render from
    /// those facts instead.
    #[must_use]
    pub fn detail(&self) -> Option<&str> {
        match self {
            Self::MalformedInput { detail, .. }
            | Self::UnreadableIdentity { detail, .. }
            | Self::UnsupportedFamily { detail, .. }
            | Self::LeaderLost { detail, .. }
            | Self::VerifyFailed { detail, .. }
            | Self::VerifyNotConfigured { detail, .. } => Some(detail),
            Self::IdentityMismatch { shape, .. } => Some(match shape {
                IdentityMismatchShape::Create2 { detail, .. }
                | IdentityMismatchShape::MintedVsRegistered { detail, .. }
                | IdentityMismatchShape::Unverifiable { detail, .. } => detail,
            }),
            Self::RegisterRefused { reason, .. } => match reason {
                RegisterRefusal::AlreadyRegistered { detail, .. }
                | RegisterRefusal::SpecViolation { detail } => Some(detail),
                RegisterRefusal::Admission { .. } => None,
            },
            Self::BuildRefused { failure, .. } => match failure {
                BuildFailure::Rpc(detail)
                | BuildFailure::Decoding(detail)
                | BuildFailure::Db(detail)
                | BuildFailure::MissingIdentity(detail)
                | BuildFailure::TickAssembly(detail)
                | BuildFailure::TickMapInconsistent(detail)
                | BuildFailure::Fee(detail)
                | BuildFailure::Transient(detail) => Some(detail),
                BuildFailure::HookedPool | BuildFailure::DynamicFee | BuildFailure::HighFee => None,
                // A spec refusal is the one build arm whose facts are not text:
                // its rendering is the reason label it carries.
                BuildFailure::Spec(reason) => Some(reason.as_str()),
            },
            Self::SnapshotLoadFailed { reason, .. } => Some(match reason {
                SnapshotLoadReason::Db { detail }
                | SnapshotLoadReason::Decode { detail }
                | SnapshotLoadReason::OutOfRange { detail } => detail,
            }),
            Self::MissingConstructionIo { .. } | Self::LifecyclePrecondition { .. } => None,
        }
    }

    /// The same refusal at a different pipeline phase. Phase rides as data,
    /// so a wrapper that owns its own phase (the verify-lifecycle
    /// orchestration around a verify step) re-stamps it without forking the
    /// kind.
    #[must_use]
    pub fn at_phase(self, phase: RegistrationPhase) -> Self {
        match self {
            Self::MalformedInput { input, detail, .. } => Self::MalformedInput {
                phase,
                input,
                detail,
            },
            Self::IdentityMismatch { family, shape, .. } => Self::IdentityMismatch {
                family,
                phase,
                shape,
            },
            Self::MissingConstructionIo { family, .. } => {
                Self::MissingConstructionIo { family, phase }
            }
            Self::UnsupportedFamily {
                family,
                subject,
                detail,
                ..
            } => Self::UnsupportedFamily {
                family,
                phase,
                subject,
                detail,
            },
            Self::LeaderLost { detail, .. } => Self::LeaderLost { phase, detail },
            Self::BuildRefused {
                family, failure, ..
            } => Self::BuildRefused {
                family,
                phase,
                failure,
            },
            Self::RegisterRefused { family, reason, .. } => Self::RegisterRefused {
                family,
                phase,
                reason,
            },
            Self::UnreadableIdentity {
                family,
                address,
                detail,
                ..
            } => Self::UnreadableIdentity {
                family,
                phase,
                address,
                detail,
            },
            Self::SnapshotLoadFailed { reason, .. } => Self::SnapshotLoadFailed { phase, reason },
            Self::VerifyFailed {
                family,
                fatal,
                origin,
                detail,
                ..
            } => Self::VerifyFailed {
                family,
                phase,
                fatal,
                origin,
                detail,
            },
            Self::VerifyNotConfigured { detail, .. } => Self::VerifyNotConfigured { phase, detail },
            Self::LifecyclePrecondition { reason, .. } => {
                Self::LifecyclePrecondition { phase, reason }
            }
        }
    }
}
impl std::fmt::Display for RefusalKind {
    /// The refusal's bounded tag, plus its source rendering when it carries
    /// one.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.tag())?;
        if let Some(detail) = self.detail() {
            write!(f, ": {detail}")?;
        }
        Ok(())
    }
}

impl std::error::Error for RefusalKind {}
