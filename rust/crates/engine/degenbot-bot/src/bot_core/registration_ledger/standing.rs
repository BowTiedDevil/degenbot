use std::collections::BTreeMap;
use std::sync::Arc;

use parking_lot::Mutex;

use degenbot_core::op_warn;

use super::{PreBuildIdentity, RegistrationOutcome};

/// A path's hop signature: `(pool_id, zero_for_one)` per hop.
pub type HopSignature = Vec<(u64, bool)>;

/// A memoized stable refusal of one pool.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnregistrableRecord {
    /// The bounded tag.
    pub outcome: RegistrationOutcome,
    /// Whether the refusal counts as a skip.
    pub counts_as_skip: bool,
}

/// The strategy pre-filter's verdict on one candidate path, submitted to the
/// eligibility gate as data.
///
/// The pre-filter is policy and stays with the strategy (a Python-side
/// pre-filter), so the ledger is handed the verdict, never a callback. A
/// [`PolicyVerdict::Denied`] is deterministic per hop signature, so the gate
/// records it in the rejected-path memo and answers
/// [`PathAdmission::PolicyDenied`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PolicyVerdict {
    /// The pre-filter accepted the candidate.
    Admitted,
    /// The pre-filter denied the candidate.
    Denied,
}

/// What the eligibility gate answers for one candidate path.
///
/// The gate owns the MECHANICAL eligibility decisions in front of verify and
/// registration — direction agreement, the rejected-path memo, the submitted
/// policy verdict, and the registered-path dup fast-path — in ONE ordered
/// pass ([`RegistrationLedgerHandle::admit_path`]). The strategy's
/// path-composition pre-filter is policy and stays with the strategy (a
/// Python-side pre-filter): the driver runs it BEFORE the ask and submits the
/// verdict as data, so the policy deny never needs a second ask.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PathAdmission {
    /// Operator-pinned directions disagree with the path's hop count.
    DirectionMismatch,
    /// The hop signature already hit a deterministic deny (the rejected-path
    /// memo); the denial class rides back so the replay folds the same bounded
    /// outcome the first denial did instead of re-deriving a classification.
    RejectedPathMemo {
        /// The denial class the first sighting recorded.
        denial: PathDenial,
    },
    /// The submitted policy verdict denied the candidate; the deny is now in
    /// the rejected-path memo.
    PolicyDenied,
    /// The candidate may proceed; `hop_sig` is the signature the memos key on.
    Admitted {
        /// The hop signature `(pool_id, zero_for_one)` per hop, in hop order.
        hop_sig: HopSignature,
    },
    /// The hop signature already completed registration (the dup fast-path).
    AlreadyRegistered,
}

impl PathAdmission {
    /// The closed verdict set, in declaration order — the vocabulary a
    /// cross-language consumer builds its verdict labels from.
    pub const KINDS: [&'static str; 5] = [
        "direction-mismatch",
        "rejected-path-memo",
        "policy-denied",
        "admitted",
        "already-registered",
    ];

    /// The bounded verdict tag.
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::DirectionMismatch => "direction-mismatch",
            Self::RejectedPathMemo { .. } => "rejected-path-memo",
            Self::PolicyDenied => "policy-denied",
            Self::Admitted { .. } => "admitted",
            Self::AlreadyRegistered => "already-registered",
        }
    }
}

/// The ONE standing a pool identity holds.
///
/// A completed verify lifecycle and a stable build refusal answer the same
/// question about a pool, so they are variants of one value: a pool is either
/// verified or unregistrable, and the store cannot hold both.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PoolStanding {
    /// The verify lifecycle COMPLETED: the pool is verified.
    Verified,
    /// A STABLE typed build refusal: no candidate path through this pool can
    /// register.
    Unregistrable(UnregistrableRecord),
}

impl PoolStanding {
    /// The bounded tag of this standing.
    #[must_use]
    pub const fn tag(&self) -> &'static str {
        match self {
            Self::Verified => "verified",
            Self::Unregistrable(_) => "unregistrable",
        }
    }
}

/// Why a hop signature's one standing is [`PathStanding::Rejected`].
///
/// A denial is a deterministic fact about the signature, so the standing
/// records its class once — at the first denial — and every replay reads that
/// class instead of re-deriving a second classification of the same fact. The
/// two classes fold through different arms: a policy deny is a counted engine
/// rejection, a route capability refusal a counted bounded skip.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum PathDenial {
    /// The strategy's path-composition pre-filter denied the candidate; the
    /// gate answered [`PathAdmission::PolicyDenied`].
    Policy,
    /// The constructed route's whole shape is permanently outside settlement
    /// command composition; the gate answered the bounded
    /// `UnsupportedCapability` skip.
    RouteCapability,
}

/// The ONE standing a hop signature holds.
///
/// A completed registration and a deterministic policy deny answer the same
/// question about a path, so they are variants of one value: a signature is
/// either registered (the dup fast-path) or rejected with the denial class that
/// rejected it, and the store cannot hold both.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PathStanding {
    /// A completed registration (engine-created or engine-dedup'd).
    Registered,
    /// A deterministic deny, carrying the class that recorded it.
    Rejected(PathDenial),
}

impl PathStanding {
    /// The bounded tag of this standing.
    #[must_use]
    pub const fn tag(self) -> &'static str {
        match self {
            Self::Registered => "registered",
            Self::Rejected(_) => "rejected",
        }
    }

    /// The denial class this standing carries, or `None` when it is registered.
    #[must_use]
    pub const fn denial(self) -> Option<PathDenial> {
        match self {
            Self::Rejected(denial) => Some(denial),
            Self::Registered => None,
        }
    }
}

/// What a fact did to the key it settled.
///
/// The three answers are the whole vocabulary a fact can give: it found the key
/// empty, it found its own fact already recorded, or it found a contradicting
/// standing its evidence outranks and replaced it. A contradiction the fact does
/// NOT outrank is a typed [`PoolStandingConflict`] /
/// [`PathStandingConflict`] error instead of a settlement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Settlement<S> {
    /// The key held no standing: this fact now governs it.
    Settled,
    /// The key already held this same fact: the first record stands and
    /// nothing changed.
    AlreadySettled,
    /// A contradicting standing was in force and this fact's evidence outranks
    /// it; the displaced standing rides back so the caller can read what it
    /// reversed.
    Displaced(S),
}

/// A fact contradicts the standing already governing the key and does not
/// outrank it.
///
/// A stable build refusal and a completed verification are contradictory
/// answers about one pool, and the refusing fact has no evidence that the
/// verified one is stale: the ledger keeps the settled standing and answers
/// both. A repeat of the SAME fact is [`Settlement::AlreadySettled`], never a
/// conflict.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PoolStandingConflict {
    /// The pool identity both answers concern.
    pub key: PreBuildIdentity,
    /// The standing already settled, and still in force.
    pub settled: PoolStanding,
    /// The standing the caller tried to settle.
    pub attempted: PoolStanding,
}

/// A DIFFERENT path standing already governs the key (the rule is
/// [`PoolStandingConflict`]'s).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PathStandingConflict {
    /// The hop signature both answers concern.
    pub hop_sig: HopSignature,
    /// The standing already settled, and still in force.
    pub settled: PathStanding,
    /// The standing the caller tried to settle.
    pub attempted: PathStanding,
}

impl std::fmt::Display for PoolStandingConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "pool {} is {}; {} was refused",
            self.key,
            self.settled.tag(),
            self.attempted.tag()
        )
    }
}

impl std::fmt::Display for PathStandingConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "path {:?} is {}; {} was refused",
            self.hop_sig,
            self.settled.tag(),
            self.attempted.tag()
        )
    }
}

/// The registration standings.
///
/// The store is crate-private on purpose: a standing is a fact the ledger OWNS,
/// so the only doors onto it are the named facts on
/// [`RegistrationLedgerHandle`]. Ordered (not hashed) storage is deliberate: a
/// diagnostic that walks the standings renders in key order, so the same history
/// reads the same way on every run.
#[derive(Debug, Default)]
pub(crate) struct RegistrationLedger {
    pools: BTreeMap<PreBuildIdentity, PoolStanding>,
    paths: BTreeMap<HopSignature, PathStanding>,
}

impl RegistrationLedger {
    // ── pool standings ──

    /// The settled standing of one pool identity, or `None` while nothing is
    /// settled.
    #[must_use]
    fn pool_standing(&self, key: &PreBuildIdentity) -> Option<&PoolStanding> {
        self.pools.get(key)
    }

    /// Whether this pool's verify lifecycle already completed.
    #[must_use]
    fn pool_verified(&self, key: &PreBuildIdentity) -> bool {
        self.pool_standing(key) == Some(&PoolStanding::Verified)
    }

    /// How many pools hold a completed verify-lifecycle standing
    /// (test/diagnostic witness).
    #[must_use]
    fn verified_pool_count(&self) -> usize {
        self.pools
            .values()
            .filter(|standing| **standing == PoolStanding::Verified)
            .count()
    }

    /// The memoized stable refusal for a pool key, or `None`.
    #[must_use]
    fn unregistrable_record(&self, key: Option<&PreBuildIdentity>) -> Option<&UnregistrableRecord> {
        key.and_then(|key| match self.pools.get(key) {
            Some(PoolStanding::Unregistrable(record)) => Some(record),
            _ => None,
        })
    }

    // ── the pool facts ──

    /// A STABLE build refusal: no candidate path through this pool can build.
    ///
    /// A repeated refusal is idempotent — the first refusal's record stays, so a
    /// later, differently-tagged refusal cannot rewrite the pool fact. A
    /// [`PoolStanding::Verified`] standing contradicts it and is NOT displaced:
    /// a verified pool is a registered pool, so its construction is
    /// get-or-register and cannot refuse stably. The contradiction is the
    /// caller's to answer.
    ///
    /// # Errors
    /// The [`PoolStandingConflict`] when the pool is settled [`Verified`].
    ///
    /// [`Verified`]: PoolStanding::Verified
    fn record_stable_build_refusal(
        &mut self,
        key: PreBuildIdentity,
        record: UnregistrableRecord,
    ) -> Result<Settlement<PoolStanding>, Box<PoolStandingConflict>> {
        let attempted = PoolStanding::Unregistrable(record);
        match self.pools.get(&key) {
            None => {
                self.pools.insert(key, attempted);
                Ok(Settlement::Settled)
            }
            Some(PoolStanding::Unregistrable(_)) => Ok(Settlement::AlreadySettled),
            Some(PoolStanding::Verified) => Err(Box::new(PoolStandingConflict {
                key,
                settled: PoolStanding::Verified,
                attempted,
            })),
        }
    }

    /// A CAPABILITY refusal: the hop's family is permanently outside settlement
    /// command composition.
    ///
    /// Verification and composition answer different questions, and a static
    /// composition fact is evidence that no candidate path through this pool can
    /// ever register, so it DISPLACES a completed verify lifecycle. A repeated
    /// refusal keeps the first record; leaving `Verified` in place would
    /// re-evaluate the same refusal on every later candidate.
    fn record_capability_refusal(
        &mut self,
        key: PreBuildIdentity,
        record: UnregistrableRecord,
    ) -> Settlement<PoolStanding> {
        let attempted = PoolStanding::Unregistrable(record);
        match self.pools.get(&key) {
            None => {
                self.pools.insert(key, attempted);
                Settlement::Settled
            }
            Some(PoolStanding::Unregistrable(_)) => Settlement::AlreadySettled,
            Some(PoolStanding::Verified) => {
                self.pools.insert(key, attempted);
                Settlement::Displaced(PoolStanding::Verified)
            }
        }
    }

    /// A COMPLETED verify lifecycle — a pool fact.
    ///
    /// The lifecycle runs only over a REGISTERED pool, so a settled
    /// `Unregistrable` for the same identity — a stable refusal or a capability
    /// refusal — is stale and the completion displaces it. A repeated completion
    /// reports nothing.
    fn record_completed_verification(&mut self, key: PreBuildIdentity) -> Settlement<PoolStanding> {
        match self.pools.get(&key) {
            None => {
                self.pools.insert(key, PoolStanding::Verified);
                Settlement::Settled
            }
            Some(PoolStanding::Verified) => Settlement::AlreadySettled,
            Some(PoolStanding::Unregistrable(record)) => {
                let displaced = PoolStanding::Unregistrable(record.clone());
                self.pools.insert(key, PoolStanding::Verified);
                Settlement::Displaced(displaced)
            }
        }
    }

    // ── path standings ──

    /// The settled standing of one hop signature, or `None` while nothing is
    /// settled.
    #[must_use]
    fn path_standing(&self, hop_sig: &[(u64, bool)]) -> Option<PathStanding> {
        self.paths.get(hop_sig).copied()
    }

    /// Whether this exact hop signature already completed registration.
    #[must_use]
    fn path_registered(&self, hop_sig: &[(u64, bool)]) -> bool {
        self.path_standing(hop_sig) == Some(PathStanding::Registered)
    }

    /// Whether this hop signature already hit a deterministic deny.
    #[must_use]
    fn path_rejected(&self, hop_sig: &[(u64, bool)]) -> bool {
        self.path_denial(hop_sig).is_some()
    }

    /// The denial class this hop signature's standing carries, or `None` while
    /// nothing is settled or the signature is registered.
    #[must_use]
    fn path_denial(&self, hop_sig: &[(u64, bool)]) -> Option<PathDenial> {
        self.path_standing(hop_sig).and_then(PathStanding::denial)
    }

    // ── the path facts ──

    /// A COMPLETED registration (engine-created or engine-dedup'd).
    ///
    /// The engine's path registry holds the signature, so the registration is
    /// evidence that a settled deterministic deny was stale and it DISPLACES
    /// it. A repeated registration is silent.
    fn record_completed_registration(&mut self, hop_sig: HopSignature) -> Settlement<PathStanding> {
        match self.paths.get(&hop_sig) {
            None => {
                self.paths.insert(hop_sig, PathStanding::Registered);
                Settlement::Settled
            }
            Some(PathStanding::Registered) => Settlement::AlreadySettled,
            Some(PathStanding::Rejected(denial)) => {
                let denial = *denial;
                self.paths.insert(hop_sig, PathStanding::Registered);
                Settlement::Displaced(PathStanding::Rejected(denial))
            }
        }
    }

    /// A ROUTE-capability rejection: the constructed candidate's whole-route
    /// shape is permanently outside settlement command composition.
    ///
    /// A [`PathStanding::Registered`] path is not contradicted by a route fact —
    /// the engine's registry holds the signature — so the rejection is refused
    /// and the registration stands. A repeat — of this class or of another —
    /// keeps the first record: the two denial classes are different facts about
    /// one signature, and neither is evidence against the other.
    ///
    /// # Errors
    /// The [`PathStandingConflict`] when the signature is settled
    /// `Registered`.
    fn record_route_capability_rejection(
        &mut self,
        hop_sig: HopSignature,
    ) -> Result<Settlement<PathStanding>, Box<PathStandingConflict>> {
        let attempted = PathStanding::Rejected(PathDenial::RouteCapability);
        match self.paths.get(&hop_sig) {
            None => {
                self.paths.insert(hop_sig, attempted);
                Ok(Settlement::Settled)
            }
            // The first denial stands whatever class it recorded: the two
            // classes are different facts about one signature, and neither is
            // evidence against the other.
            Some(PathStanding::Rejected(_)) => Ok(Settlement::AlreadySettled),
            Some(PathStanding::Registered) => Err(Box::new(PathStandingConflict {
                hop_sig,
                settled: PathStanding::Registered,
                attempted,
            })),
        }
    }

    // ── the eligibility gate ──

    /// The eligibility gate: ONE ordered pass over a candidate path.
    ///
    /// `hop_pool_ids` is one engine pool id per hop, in hop order.
    /// `pinned_directions` is the operator's pinned per-hop direction answer
    /// when the caller pinned one; `resolved_directions` is the direction
    /// answer the caller holds (the pin when it agrees, else the resolver's
    /// answer) — `None` when the caller could not agree one. A candidate
    /// whose directions cannot be agreed is not admissible, whatever the
    /// reason. `policy` is the strategy's path-composition pre-filter
    /// verdict, evaluated by the driver BEFORE this ask and submitted as
    /// data (the pre-filter is policy and stays with the strategy — the
    /// ledger is handed the verdict, never a callback).
    ///
    /// The pass, in order: direction agreement → the path's settled standing
    /// → the policy verdict. A policy deny is deterministic per hop signature
    /// — the pre-filter is a pure policy over the path's composition — so it
    /// settles the signature as [`PathStanding::Rejected`] carrying
    /// [`PathDenial::Policy`] and is answered as [`PathAdmission::PolicyDenied`];
    /// a settled rejection answers [`PathAdmission::RejectedPathMemo`] with the
    /// class it recorded; a signature whose standing is already
    /// [`PathStanding::Registered`] answers the dup fast-path instead, so the
    /// deny can never contradict a completed registration.
    ///
    /// A driver reads the rejected-path memo itself ([`Self::path_rejected`])
    /// before running its pre-filter — a memoized deny must never re-run the
    /// predicate — so a standing hit at THIS ask answers the seat race where
    /// another unit settled the signature between that read and here.
    fn admit_path(
        &mut self,
        hop_pool_ids: &[u64],
        pinned_directions: Option<&[bool]>,
        resolved_directions: Option<&[bool]>,
        policy: PolicyVerdict,
    ) -> PathAdmission {
        if pinned_directions.is_some_and(|pinned| pinned.len() != hop_pool_ids.len()) {
            return PathAdmission::DirectionMismatch;
        }
        let directions = match (pinned_directions, resolved_directions) {
            (Some(pinned), _) => pinned,
            (None, Some(resolved)) if resolved.len() == hop_pool_ids.len() => resolved,
            // No direction answer, or one that does not cover the path: the
            // candidate's directions are not agreed.
            (None, _) => return PathAdmission::DirectionMismatch,
        };
        let hop_sig: HopSignature = hop_pool_ids
            .iter()
            .copied()
            .zip(directions.iter().copied())
            .collect();
        if let Some(standing) = self.path_standing(&hop_sig) {
            return match standing {
                PathStanding::Rejected(denial) => PathAdmission::RejectedPathMemo { denial },
                PathStanding::Registered => PathAdmission::AlreadyRegistered,
            };
        }
        if policy == PolicyVerdict::Denied {
            // The standing check above answers every settled signature within
            // this same acquisition, so an unsettled one is the only one that
            // reaches here and the deny settles.
            self.paths
                .insert(hop_sig, PathStanding::Rejected(PathDenial::Policy));
            return PathAdmission::PolicyDenied;
        }
        PathAdmission::Admitted { hop_sig }
    }
}

/// The process-wide owner of the registration standings.
///
/// The standings are one store behind one lock, and every capability that
/// records a fact holds a clone of this handle: the verify lifecycle records
/// completed pools in it, and crawl admission reads its refusals, its path
/// dedup, and its path denies from it. One store is what makes "verified" and
/// "unregistrable" (or "registered" and "rejected") answers about the same key
/// instead of two tables that can disagree.
///
/// Every acquisition is one fact and synchronous. The guard never crosses an
/// `await` — the async verify lifecycle records its fact after its work rather
/// than holding the store across it — and a displaced standing is reported
/// AFTER the guard is released, so reporting can never hold another capability
/// out of the standings.
#[derive(Clone, Debug, Default)]
pub struct RegistrationLedgerHandle {
    ledger: Arc<Mutex<RegistrationLedger>>,
}

impl RegistrationLedgerHandle {
    /// A handle on an empty store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    // ── the read projections ──

    /// The settled standing of one pool identity, or `None` while nothing is
    /// settled.
    #[must_use]
    pub fn pool_standing(&self, key: &PreBuildIdentity) -> Option<PoolStanding> {
        self.ledger.lock().pool_standing(key).cloned()
    }

    /// Whether this pool's verify lifecycle already completed.
    #[must_use]
    pub fn pool_verified(&self, key: &PreBuildIdentity) -> bool {
        self.ledger.lock().pool_verified(key)
    }

    /// How many pools hold a completed verify-lifecycle standing
    /// (test/diagnostic witness).
    #[must_use]
    pub fn verified_pool_count(&self) -> usize {
        self.ledger.lock().verified_pool_count()
    }

    /// The memoized stable refusal for a pool key, or `None`.
    #[must_use]
    pub fn unregistrable_record(
        &self,
        key: Option<&PreBuildIdentity>,
    ) -> Option<UnregistrableRecord> {
        self.ledger.lock().unregistrable_record(key).cloned()
    }

    /// The settled standing of one hop signature, or `None` while nothing is
    /// settled.
    #[must_use]
    pub fn path_standing(&self, hop_sig: &[(u64, bool)]) -> Option<PathStanding> {
        self.ledger.lock().path_standing(hop_sig)
    }

    /// Whether this exact hop signature already completed registration.
    #[must_use]
    pub fn path_registered(&self, hop_sig: &[(u64, bool)]) -> bool {
        self.ledger.lock().path_registered(hop_sig)
    }

    /// Whether this hop signature already hit a deterministic deny.
    #[must_use]
    pub fn path_rejected(&self, hop_sig: &[(u64, bool)]) -> bool {
        self.ledger.lock().path_rejected(hop_sig)
    }

    /// The denial class this hop signature's standing carries, or `None` while
    /// nothing is settled or the signature is registered. A replay folds this
    /// class through the arm its first sighting folded through, so a re-sighting
    /// never re-evaluates the predicate or the route.
    #[must_use]
    pub fn path_denial(&self, hop_sig: &[(u64, bool)]) -> Option<PathDenial> {
        self.ledger.lock().path_denial(hop_sig)
    }

    // ── the eligibility gate ──

    /// The eligibility gate: ONE ordered pass over a candidate path.
    ///
    /// The pass is one acquisition, so the direction agreement, the settled
    /// standing, the policy verdict, and the deny's memo cannot interleave with
    /// another seat's ask.
    #[must_use]
    pub fn admit_path(
        &self,
        hop_pool_ids: &[u64],
        pinned_directions: Option<&[bool]>,
        resolved_directions: Option<&[bool]>,
        policy: PolicyVerdict,
    ) -> PathAdmission {
        self.ledger
            .lock()
            .admit_path(hop_pool_ids, pinned_directions, resolved_directions, policy)
    }

    // ── the pool facts ──

    /// A STABLE build refusal: no candidate path through this pool can build.
    ///
    /// # Errors
    /// The [`PoolStandingConflict`] when the pool is settled
    /// [`PoolStanding::Verified`]: a verified pool is a registered pool, so a
    /// stable build refusal over it is state corruption the caller must answer.
    pub fn record_stable_build_refusal(
        &self,
        key: PreBuildIdentity,
        record: UnregistrableRecord,
    ) -> Result<Settlement<PoolStanding>, Box<PoolStandingConflict>> {
        self.ledger.lock().record_stable_build_refusal(key, record)
    }

    /// A CAPABILITY refusal — reported once, when it displaces a completed
    /// verification.
    pub fn record_capability_refusal(
        &self,
        key: PreBuildIdentity,
        record: UnregistrableRecord,
    ) -> Settlement<PoolStanding> {
        let settlement = self.ledger.lock().record_capability_refusal(key, record);
        if let Settlement::Displaced(displaced) = &settlement {
            op_warn!(
                domain = state,
                pool = %key,
                displaced = ?displaced,
                "a permanent capability refusal supersedes the pool's settled standing"
            );
        }
        settlement
    }

    /// A COMPLETED verify lifecycle — reported once, when it displaces a
    /// settled stable refusal.
    pub fn record_completed_verification(&self, key: PreBuildIdentity) -> Settlement<PoolStanding> {
        let settlement = self.ledger.lock().record_completed_verification(key);
        if let Settlement::Displaced(displaced) = &settlement {
            op_warn!(
                domain = state,
                pool = %key,
                displaced = ?displaced,
                "a completed verify lifecycle retracts a settled pool refusal: the pool is registered, so the negative memo was stale"
            );
        }
        settlement
    }

    // ── the path facts ──

    /// A COMPLETED registration — reported once, when it displaces a settled
    /// path deny.
    pub fn record_completed_registration(
        &self,
        hop_sig: &[(u64, bool)],
    ) -> Settlement<PathStanding> {
        let settlement = self
            .ledger
            .lock()
            .record_completed_registration(hop_sig.to_vec());
        if let Settlement::Displaced(displaced) = &settlement {
            op_warn!(
                domain = state,
                path = ?hop_sig,
                displaced = ?displaced,
                "a completed registration retracts a settled path deny: the engine holds the path, so the deny was stale"
            );
        }
        settlement
    }

    /// A ROUTE-capability rejection: the constructed candidate's whole-route
    /// shape is permanently outside settlement command composition.
    ///
    /// # Errors
    /// The [`PathStandingConflict`] when the signature is settled
    /// [`PathStanding::Registered`]: the engine's registry holds the path, so
    /// the registration stands and the rejection changes nothing.
    pub fn record_route_capability_rejection(
        &self,
        hop_sig: HopSignature,
    ) -> Result<Settlement<PathStanding>, Box<PathStandingConflict>> {
        self.ledger
            .lock()
            .record_route_capability_rejection(hop_sig)
    }
}
