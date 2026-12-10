//! The per-bucket failure policy (ADR-040) — one closed taxonomy in which
//! every failure bucket declares its `Severity`, taint `Scope`, and default
//! `Action`. Reactions are a pure function of the bucket: there is no
//! process-wide mode to reconcile (the `exit|harden|continue` lattice
//! is retired — it was a second channel that could contradict the bucket
//! table). Supply-side dedup (the [`CooldownRegistry`] behind
//! `telemetry::record_exception_keyed`) is orthogonal to reaction choice and
//! survives unchanged.
//!
//! # Completeness contract
//!
//! The taxonomy is closed AND the matrix is total over it: [`FailureKind`] names
//! every kind, [`FailureReason`] every reason the table discriminates, and
//! [`FailureKind::classify`] matches both without a wildcard — a new kind or
//! reason fails to compile until the ADR-040 table answers for it. The
//! runtime-completeness test ties the `telemetry::error_kind` /
//! `telemetry::error_reason` consts to those two enums.
//!
//! A lookup OUTSIDE the closed taxonomy is a [`BucketRefusal`], never a row: an
//! undeclared bucket has no declared severity or taint scope, so reading one as
//! a declared row would turn evidence nobody classified into a permanent
//! conclusion. [`bucket`] refuses it loudly and counts it
//! ([`undeclared_bucket_refusals`]).
//!
//! # Operator knob
//!
//! Per-bucket action overrides (ADR-040 D3): `config.toml` `[failure_policy]`
//! maps `kind` or `kind.reason` → `observe|event|quarantine|exit`. Keys are
//! closed and boot-validated — an unknown key or action is a boot ERROR, not
//! a warning. There is deliberately no env-var mode switch.

use std::collections::HashMap;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::sync::Mutex;
use std::sync::OnceLock;

/// How much damage continuing can do after this failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    /// Expected domain economics — not a malfunction at all. Never surfaces
    /// through `degenbot.errors`.
    Benign,
    /// Transient or environmental; the next solve re-derives from fresh state
    /// and is trustworthy.
    Degraded,
    /// The failure poisons future trading decisions on its [`Scope`] surface.
    Tainted,
    /// Continuing is meaningless or unsafe at process scale.
    Fatal,
}

/// The smallest surface whose future decisions are untrustworthy after the
/// failure. Quarantine reactions contaminate exactly this scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    /// One pool: quarantine every path touching it.
    Pool,
    /// One path/encoder: other paths over the same pools are unaffected.
    Path,
    /// No local surface — the failure is machine- or feed-wide.
    Process,
}

/// An unrecognized label for a closed variant set: the rejected input plus the
/// known labels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownVariant {
    /// The rejected input, verbatim.
    pub raw: String,
    /// The known labels, in declaration order.
    pub known: Vec<&'static str>,
}

impl std::fmt::Display for UnknownVariant {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "unknown variant {:?}: expected one of {}",
            self.raw,
            self.known.join(", ")
        )
    }
}

impl std::error::Error for UnknownVariant {}

/// The closed failure-KIND taxonomy — [`bucket`]'s kind axis.
///
/// One variant per `telemetry::error_kind` const, and THAT is what makes the
/// matrix total: [`FailureKind::classify`] matches every variant without a
/// wildcard, so a kind added here fails to compile until the ADR-040 table
/// answers for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FailureKind {
    /// Pump completeness tripwire (WS log drop / dead stream).
    WsCompleteness,
    /// Simulated-arb failure classified at the dispatch seam.
    SimFailure,
    /// Broadcast / node rejection on submission.
    SubmitFailure,
    /// Post-submit monitor verdict failure.
    MonitorFailure,
    /// Liquidity verification mismatch (registration verify-lifecycle).
    VerifyMismatch,
    /// Drain watchdog fired: backlog with no completion inside the window.
    DrainStall,
    /// Drain channel closed: the background drainer task is dead.
    DrainDead,
    /// Post-tombstone delivery jitter: a forward log that arrived after its
    /// block's tombstone.
    LateLog,
}

impl FailureKind {
    /// Every kind, in declaration order — the closed set a rejected label is
    /// judged against.
    pub const ALL: [Self; 8] = [
        Self::WsCompleteness,
        Self::SimFailure,
        Self::SubmitFailure,
        Self::MonitorFailure,
        Self::VerifyMismatch,
        Self::DrainStall,
        Self::DrainDead,
        Self::LateLog,
    ];

    /// The `telemetry::error_kind` spelling (the metric label).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::WsCompleteness => "ws_completeness",
            Self::SimFailure => "sim_failure",
            Self::SubmitFailure => "submit_failure",
            Self::MonitorFailure => "monitor_failure",
            Self::VerifyMismatch => "verify_mismatch",
            Self::DrainStall => "drain_stall",
            Self::DrainDead => "drain_dead",
            Self::LateLog => "late_log",
        }
    }

    /// Whether this kind carries `reason` as a row of its own.
    ///
    /// Only the sim seam splits a reason. On every other kind a `reason` is read
    /// as absent — the kind-level label is the whole evidence — which is also
    /// what makes `<kind>.<reason>` an undeclared operator override key.
    #[must_use]
    pub fn declares_reason(self, reason: FailureReason) -> bool {
        match self {
            Self::SimFailure => FailureReason::ALL.contains(&reason),
            Self::WsCompleteness
            | Self::SubmitFailure
            | Self::MonitorFailure
            | Self::VerifyMismatch
            | Self::DrainStall
            | Self::DrainDead
            | Self::LateLog => false,
        }
    }
}

impl TryFrom<&str> for FailureKind {
    type Error = UnknownVariant;

    /// Parse the metric spelling.
    ///
    /// # Errors
    ///
    /// [`UnknownVariant`] naming the raw label and every declared kind.
    fn try_from(raw: &str) -> Result<Self, Self::Error> {
        Self::ALL
            .into_iter()
            .find(|kind| kind.as_str() == raw)
            .ok_or_else(|| UnknownVariant {
                raw: raw.to_owned(),
                known: Self::ALL.iter().map(|kind| kind.as_str()).collect(),
            })
    }
}

/// The closed reason split of `sim_failure` (ADR-040) — the one kind the matrix
/// discriminates a reason axis for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FailureReason {
    /// The encode seam refused the path before any EVM frame ran.
    PreEncode,
    /// The sim reverted on pool state (a stale or ahead snapshot).
    RevertPoolState,
    /// The sim reverted on economics (an in-domain loss, not a malfunction).
    RevertEconomics,
    /// The refusal was the node's answer, not the path's.
    Rpc,
}

impl FailureReason {
    /// Every reason, in declaration order.
    pub const ALL: [Self; 4] = [
        Self::PreEncode,
        Self::RevertPoolState,
        Self::RevertEconomics,
        Self::Rpc,
    ];

    /// The `telemetry::error_reason` spelling (the `kind.reason` label).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PreEncode => "pre_encode",
            Self::RevertPoolState => "revert_pool_state",
            Self::RevertEconomics => "revert_economics",
            Self::Rpc => "rpc",
        }
    }
}

impl TryFrom<&str> for FailureReason {
    type Error = UnknownVariant;

    /// Parse the reason spelling.
    ///
    /// # Errors
    ///
    /// [`UnknownVariant`] naming the raw label and every declared reason.
    fn try_from(raw: &str) -> Result<Self, Self::Error> {
        Self::ALL
            .into_iter()
            .find(|reason| reason.as_str() == raw)
            .ok_or_else(|| UnknownVariant {
                raw: raw.to_owned(),
                known: Self::ALL.iter().map(|reason| reason.as_str()).collect(),
            })
    }
}

/// The matrix's answer for one declared bucket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Bucket {
    /// How much damage continuing can do after this failure.
    pub severity: Severity,
    /// The smallest surface whose future decisions are untrustworthy.
    pub scope: Scope,
}

/// A `(kind, reason)` the closed taxonomy does not declare — the matrix's ONE
/// answer for input it cannot name: an undeclared bucket has no declared
/// severity or scope, so there is nothing honest to return in their place.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BucketRefusal {
    /// The kind is not a [`FailureKind`].
    UnknownKind(UnknownVariant),
    /// The kind is declared, but not with this reason.
    UnknownReason {
        /// The kind whose reason axis refused `reason`.
        kind: FailureKind,
        /// The rejected label plus that kind's declared reasons.
        reason: UnknownVariant,
    },
}

impl std::fmt::Display for BucketRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownKind(kind) => write!(f, "undeclared failure kind: {kind}"),
            Self::UnknownReason { kind, reason } => {
                write!(
                    f,
                    "undeclared failure reason for {}: {reason}",
                    kind.as_str()
                )
            }
        }
    }
}

impl std::error::Error for BucketRefusal {}

/// What the seam does after recording the failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Counters only; no `degenbot.errors` increment, no event.
    Observe,
    /// Keyed loud event (deduped), keep running.
    Event,
    /// Quarantine the taint scope + keyed loud event (+ repro dump at the
    /// seam). ADR-040: a tainted bucket ALWAYS quarantines.
    Quarantine,
    /// Loud event, flush, exit.
    Exit,
}

impl Action {
    /// Every action, in declaration order — the set an unrecognized operator
    /// spelling is judged against.
    pub const ALL: [Self; 4] = [Self::Observe, Self::Event, Self::Quarantine, Self::Exit];

    /// The canonical spelling (the pyfunction + config round-trip value).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Observe => "observe",
            Self::Event => "event",
            Self::Quarantine => "quarantine",
            Self::Exit => "exit",
        }
    }
}

impl TryFrom<&str> for Action {
    type Error = UnknownVariant;

    /// Parse the operator spelling (trimmed, case-insensitive).
    ///
    /// # Errors
    ///
    /// [`UnknownVariant`] for a spelling outside the closed set, naming the
    /// raw input and the four actions: an unmatchable operator key is a boot
    /// refusal, never a silently-chosen action.
    fn try_from(raw: &str) -> Result<Self, Self::Error> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "observe" => Ok(Self::Observe),
            "event" => Ok(Self::Event),
            "quarantine" => Ok(Self::Quarantine),
            "exit" => Ok(Self::Exit),
            _ => Err(UnknownVariant {
                raw: raw.to_owned(),
                known: Self::ALL.iter().map(|action| action.as_str()).collect(),
            }),
        }
    }
}

/// The default action for a severity — the matrix's derived half. `tainted`
/// ALWAYS quarantines (that is its definition, ADR-040 D1); `fatal` exits.
#[must_use]
pub const fn default_action(severity: Severity) -> Action {
    match severity {
        Severity::Benign => Action::Observe,
        Severity::Degraded => Action::Event,
        Severity::Tainted => Action::Quarantine,
        Severity::Fatal => Action::Exit,
    }
}

impl FailureKind {
    /// THE TOTAL MATRIX: one arm per kind, plus — for the one kind that carries
    /// a reason axis — one arm per declared reason.
    ///
    /// `reason: None` on a reason-less kind is that kind's whole row (the reason
    /// axis exists only where the emitting seam discriminates).
    #[expect(
        clippy::match_same_arms,
        reason = "the ADR-040 table is line-per-bucket by design: rows that coincide today (the process-wide fatals, the degraded path-scoped monitor and late-delivery rows) are distinct buckets on purpose - merging the arms would hide the taxonomy the matrix exists to name"
    )]
    fn classify(self, reason: Option<&str>) -> Result<Bucket, BucketRefusal> {
        match self {
            // ---- upstream completeness (the ADR-021 remnant) ----
            Self::VerifyMismatch => Ok(Bucket {
                severity: Severity::Tainted,
                scope: Scope::Pool,
            }),
            // Simulator reason split (ADR-040; the discriminator is
            // `classify_revert` frame attribution at the sim seam).
            Self::SimFailure => Self::sim_bucket(reason),
            Self::SubmitFailure => Ok(Bucket {
                severity: Severity::Degraded,
                scope: Scope::Process,
            }),
            Self::MonitorFailure => Ok(Bucket {
                severity: Severity::Degraded,
                scope: Scope::Path,
            }),
            Self::WsCompleteness => Ok(Bucket {
                severity: Severity::Fatal,
                scope: Scope::Process,
            }),
            Self::DrainStall => Ok(Bucket {
                severity: Severity::Fatal,
                scope: Scope::Process,
            }),
            Self::DrainDead => Ok(Bucket {
                severity: Severity::Fatal,
                scope: Scope::Process,
            }),
            // Post-tombstone delivery jitter (no-landmine ruling): a
            // late forward is dropped via the benign late-admit path — the
            // tombstone already proved the block delivered, and no state is
            // mutated. Degraded/Event (deduped) so a sustained rate stays
            // visible WITHOUT ever reading as a structural bug; the raw rate
            // lives in `degenbot.late_log.admitted`.
            Self::LateLog => Ok(Bucket {
                severity: Severity::Degraded,
                scope: Scope::Path,
            }),
        }
    }

    /// The `sim_failure` rows.
    ///
    /// A kind-level sighting (no reason) lands on the `rpc` row — the pair the
    /// table names explicitly: the sim seam always knows which of its reasons
    /// fired, so a reason-less sighting is the transport-shaped one. An
    /// UNDECLARED reason is REFUSED; it is not a placeholder for `rpc`.
    fn sim_bucket(reason: Option<&str>) -> Result<Bucket, BucketRefusal> {
        let reason = match reason {
            None => FailureReason::Rpc,
            Some(raw) => {
                FailureReason::try_from(raw).map_err(|reason| BucketRefusal::UnknownReason {
                    kind: Self::SimFailure,
                    reason,
                })?
            }
        };
        Ok(match reason {
            FailureReason::PreEncode => Bucket {
                severity: Severity::Tainted,
                scope: Scope::Path,
            },
            FailureReason::RevertPoolState => Bucket {
                severity: Severity::Degraded,
                scope: Scope::Pool,
            },
            FailureReason::RevertEconomics => Bucket {
                severity: Severity::Benign,
                scope: Scope::Path,
            },
            FailureReason::Rpc => Bucket {
                severity: Severity::Degraded,
                scope: Scope::Process,
            },
        })
    }
}

/// Process-wide count of `(kind, reason)` lookups the closed matrix refused.
static UNDECLARED_BUCKETS: AtomicU64 = AtomicU64::new(0);

/// How many [`bucket`] lookups the closed matrix refused in this process.
///
/// The named counter an undeclared bucket increments instead of being read as a
/// declared row: a nonzero value names an EVOLUTION GAP (a label the ADR-040
/// table has not answered for), never a classified failure.
#[must_use]
pub fn undeclared_bucket_refusals() -> u64 {
    UNDECLARED_BUCKETS.load(Ordering::Relaxed)
}

/// Count and surface one refusal. The counter is process-global and the emitted
/// label is bounded, so an evolution gap is loud without becoming an error
/// storm.
fn record_undeclared(refusal: &BucketRefusal) {
    UNDECLARED_BUCKETS.fetch_add(1, Ordering::Relaxed);
    tracing::error!(
        target: crate::telemetry::DIAGNOSTIC_TARGET,
        undeclared_bucket = %refusal,
        "failure_policy: the closed matrix refused an undeclared bucket"
    );
}

/// The ADR-040 decision matrix, total over the closed taxonomy.
///
/// # Errors
///
/// [`BucketRefusal`] for a kind outside [`FailureKind::ALL`], or a reason the
/// kind does not declare. The refusal is recorded — the counter behind
/// [`undeclared_bucket_refusals`] plus one bounded error line: the matrix makes
/// NO severity
/// claim about a bucket it does not declare, so an evolution gap reads as an
/// evolution gap instead of masquerading as a declared row.
pub fn bucket(kind: &str, reason: Option<&str>) -> Result<Bucket, BucketRefusal> {
    let classified = match FailureKind::try_from(kind) {
        Ok(kind) => kind.classify(reason),
        Err(unknown) => Err(BucketRefusal::UnknownKind(unknown)),
    };
    if let Err(refusal) = &classified {
        record_undeclared(refusal);
    }
    classified
}

/// Errors from [`install_overrides`] — boot-loud per ADR-040 D3.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OverrideError {
    /// The bucket key is not a declared `kind` or `kind.reason`.
    UnknownBucket(String),
    /// The action spelling is not one of the four canonical strings.
    UnknownAction(String),
}

impl std::fmt::Display for OverrideError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownBucket(k) => write!(f, "unknown failure bucket: {k:?}"),
            Self::UnknownAction(a) => write!(f, "unknown failure action: {a:?}"),
        }
    }
}

impl std::error::Error for OverrideError {}

/// `(key, action_str)` override store, installed ONCE at boot.
type OverrideMap = HashMap<String, Action>;
static OVERRIDES: OnceLock<OverrideMap> = OnceLock::new();

/// Validate one `key → action_str` pair WITHOUT installing. `key` is `kind`
/// or `kind.reason`.
///
/// The key set IS the matrix's ([`FailureKind`] / [`FailureReason`]), never a second
/// list: a bucket the table does not declare is exactly a bucket an operator
/// cannot key, so the validator and [`bucket`] cannot drift apart.
///
/// # Errors
/// [`OverrideError::UnknownBucket`] for an undeclared bucket; [`OverrideError::UnknownAction`]
/// for an uncanonical action spelling.
fn validate_pair(key: &str, action_raw: &str) -> Result<Action, OverrideError> {
    let action = Action::try_from(action_raw)
        .map_err(|err| OverrideError::UnknownAction(err.to_string()))?;
    let unknown = || OverrideError::UnknownBucket(key.to_owned());
    let (kind_raw, reason) = key
        .split_once('.')
        .map_or((key, None), |(k, r)| (k, Some(r)));
    let kind = FailureKind::try_from(kind_raw).map_err(|_| unknown())?;
    if let Some(reason) = reason {
        let reason = FailureReason::try_from(reason).map_err(|_| unknown())?;
        if !kind.declares_reason(reason) {
            return Err(unknown());
        }
    }
    Ok(action)
}

/// Install the boot-validated override map. A second call is a no-op (boot
/// happens once); the winner is the first install.
///
/// # Errors
/// The FIRST invalid pair, surfaced as [`OverrideError`] — callers treat this
/// as a boot error (ADR-040 D3: fail loud, do not trade on a half-read
/// policy).
pub fn install_overrides<'a>(
    overrides: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> Result<(), OverrideError> {
    let mut map = OverrideMap::new();
    for (key, action_raw) in overrides {
        let action = validate_pair(key, action_raw)?;
        map.insert(key.to_owned(), action);
    }
    let _ = OVERRIDES.set(map);
    Ok(())
}

/// The reaction for an UNDECLARED bucket: a keyed loud event, keep running.
///
/// Deliberately NOT `default_action` of any severity — the matrix makes no
/// severity claim about a bucket it does not declare, so there is no severity to
/// derive from. [`bucket`] has already counted and logged the refusal.
const UNDECLARED_REACTION: Action = Action::Event;

/// The effective action for a bucket: the operator override when one keys
/// it, else the table's default ([`default_action`] of [`bucket`]).
///
/// An undeclared bucket gets [`UNDECLARED_REACTION`], never a declared row's
/// severity, and is counted and logged by [`bucket`].
#[must_use]
pub fn action(kind: &str, reason: Option<&str>) -> Action {
    if let Some(map) = OVERRIDES.get() {
        let key = match reason {
            Some(r) => format!("{kind}.{r}"),
            None => kind.to_owned(),
        };
        if let Some(a) = map.get(&key) {
            return *a;
        }
        // A kind-level override also covers reason sub-buckets.
        if reason.is_some() {
            if let Some(a) = map.get(kind) {
                return *a;
            }
        }
    }
    match bucket(kind, reason) {
        Ok(bucket) => default_action(bucket.severity),
        Err(_refusal) => UNDECLARED_REACTION,
    }
}

/// The taint scope for a bucket — exposed so the reacting seam knows WHAT to
/// quarantine (pool / path / process).
///
/// # Errors
///
/// [`BucketRefusal`] — an undeclared bucket names no declared taint scope, and
/// quarantining an invented surface is exactly the permanent conclusion the
/// matrix refuses to make.
pub fn scope(kind: &str, reason: Option<&str>) -> Result<Scope, BucketRefusal> {
    bucket(kind, reason).map(|bucket| bucket.scope)
}

/// Process-wide dedup for error storms: one alerting
/// surface event per `(kind, primary_id)` fingerprint per [`COOLDOWN_BLOCKS`]
/// window. Trace spans still carry every occurrence.
pub const COOLDOWN_BLOCKS: u64 = 10;

/// `(kind, primary_id)` fingerprint → last-seen block.
type FingerprintMap = Mutex<HashMap<(&'static str, String), u64>>;

/// Block-anchored cooldown registry for error-storm dedup (module docs).
#[derive(Default)]
pub struct CooldownRegistry {
    last_seen: FingerprintMap,
}

impl CooldownRegistry {
    /// A fresh empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self {
            last_seen: Mutex::new(HashMap::new()),
        }
    }

    /// Returns `true` if `(kind, primary_id)` is OUTSIDE its cooldown (first
    /// sighting or window elapsed) and stamps it at `block`. Returns `false`
    /// when suppressed.
    #[must_use]
    pub fn admit(&self, kind: &'static str, primary_id: &str, block: u64) -> bool {
        let mut map = self
            .last_seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match map.get(&(kind, primary_id.to_owned())) {
            Some(&seen) if block.saturating_sub(seen) < COOLDOWN_BLOCKS => false,
            _ => {
                map.insert((kind, primary_id.to_owned()), block);
                true
            }
        }
    }
}

/// Process-wide cooldown registry backing the keyed exception helper.
static COOLDOWNS: OnceLock<CooldownRegistry> = OnceLock::new();

pub(crate) fn cooldowns() -> &'static CooldownRegistry {
    COOLDOWNS.get_or_init(CooldownRegistry::new)
}

#[cfg(test)]
mod tests {
    #![expect(clippy::expect_used, clippy::unwrap_used)]

    use super::*;

    // --- matrix completeness (the runtime exhaustive check) ---

    /// Every declared `kind` — the telemetry consts and the matrix's own enum
    /// name the same set, and every one of them resolves WITHOUT a refusal — and
    /// every declared `kind.reason` pair resolves through the `sim_failure` row
    /// that declares it. This is the completeness check that makes an added
    /// kind-without-entry a loud test failure instead of a silent refusal.
    #[test]
    fn matrix_is_total_over_declared_buckets() {
        use crate::telemetry::error_kind;
        use crate::telemetry::error_reason;
        let kinds = [
            error_kind::WS_COMPLETENESS,
            error_kind::SIM_FAILURE,
            error_kind::SUBMIT_FAILURE,
            error_kind::MONITOR_FAILURE,
            error_kind::VERIFY_MISMATCH,
            error_kind::DRAIN_STALL,
            error_kind::DRAIN_DEAD,
            error_kind::LATE_LOG,
        ];
        for (kind, declared) in kinds.into_iter().zip(FailureKind::ALL) {
            assert_eq!(
                kind,
                declared.as_str(),
                "the error_kind consts and FailureKind name the same kinds, in order"
            );
            assert!(
                bucket(kind, None).is_ok(),
                "error_kind const {kind} missing from the failure matrix"
            );
        }
        // Every declared reason is a `sim_failure` row of its own.
        for (reason, declared) in [
            (error_reason::SIM_PRE_ENCODE, FailureReason::PreEncode),
            (
                error_reason::SIM_REVERT_POOL_STATE,
                FailureReason::RevertPoolState,
            ),
            (
                error_reason::SIM_REVERT_ECONOMICS,
                FailureReason::RevertEconomics,
            ),
            (error_reason::SIM_RPC, FailureReason::Rpc),
        ] {
            assert_eq!(reason, declared.as_str());
            assert!(FailureKind::SimFailure.declares_reason(declared));
            assert!(
                bucket(error_kind::SIM_FAILURE, Some(reason)).is_ok(),
                "reason {reason} missing from the sim row split"
            );
        }
    }

    /// ADR-040 decision-table spot checks (the load-bearing row semantics).
    #[test]
    fn matrix_rows_match_adr_040_table() {
        // sim reasons
        assert_eq!(
            action("sim_failure", Some("pre_encode")),
            Action::Quarantine
        );
        assert_eq!(scope("sim_failure", Some("pre_encode")), Ok(Scope::Path));
        assert_eq!(
            action("sim_failure", Some("revert_economics")),
            Action::Observe
        );
        assert_eq!(action("sim_failure", Some("rpc")), Action::Event);
        assert_eq!(
            action("sim_failure", Some("revert_pool_state")),
            Action::Event
        );
        // benign never touches errors (severity check)
        assert_eq!(
            bucket("sim_failure", Some("revert_economics"))
                .expect("declared sim reason")
                .severity,
            Severity::Benign
        );
        // process fatals
        for k in ["ws_completeness", "drain_stall", "drain_dead"] {
            assert_eq!(action(k, None), Action::Exit);
            assert_eq!(scope(k, None), Ok(Scope::Process));
        }
        // degraded defaults
        assert_eq!(action("submit_failure", None), Action::Event);
        assert_eq!(action("monitor_failure", None), Action::Event);
        assert_eq!(scope("monitor_failure", None), Ok(Scope::Path));
        // delivery-jitter lateness is DELIBERATELY never fatal — the
        // late-admit path drops + counts it; the deduped event keeps the
        // rate visible on the path scope (an out-of-order feed, not a
        // state-machine fault).
        assert_eq!(action("late_log", None), Action::Event);
        assert_eq!(scope("late_log", None), Ok(Scope::Path));
        assert_eq!(
            bucket("late_log", None).expect("declared kind").severity,
            Severity::Degraded
        );
        // verify mismatch = deny admission = quarantine-class severity
        assert_eq!(
            bucket("verify_mismatch", None)
                .expect("declared kind")
                .severity,
            Severity::Tainted
        );
    }

    /// An UNDECLARED reason is a REFUSAL with a named counter, never a declared
    /// row: the `rpc` row (`Degraded`/`Process`) is a CONCLUSION about the
    /// failure — the node failed the call, the path did not — so an unmodelled
    /// reason reading as it would turn evidence nobody classified into a
    /// permanent conclusion about the path.
    #[test]
    fn an_undeclared_reason_is_refused_and_counted() {
        let before = undeclared_bucket_refusals();
        let refusal = bucket("sim_failure", Some("no_such_reason"))
            .expect_err("an unmodelled reason has no row");
        assert_eq!(
            refusal,
            BucketRefusal::UnknownReason {
                kind: FailureKind::SimFailure,
                reason: UnknownVariant {
                    raw: "no_such_reason".to_owned(),
                    known: FailureReason::ALL
                        .iter()
                        .map(|reason| reason.as_str())
                        .collect(),
                },
            }
        );
        // The scope is refused too — there is no surface to quarantine.
        assert_eq!(scope("sim_failure", Some("no_such_reason")), Err(refusal));
        assert!(
            undeclared_bucket_refusals() > before,
            "the refusal is counted"
        );
        // The reaction is the undeclared-bucket reaction, not a severity's.
        assert_eq!(action("sim_failure", Some("no_such_reason")), Action::Event);
    }

    /// An UNDECLARED kind refuses for the same reason: the previous floor
    /// answered a declared row (`Degraded`/`Process`) for a label the matrix had
    /// never seen, which is an invented severity, not a classification.
    #[test]
    fn an_undeclared_kind_is_refused_and_counted() {
        let before = undeclared_bucket_refusals();
        let refusal = bucket("no_such_kind", None).expect_err("an unmodelled kind has no row");
        assert_eq!(
            refusal,
            BucketRefusal::UnknownKind(UnknownVariant {
                raw: "no_such_kind".to_owned(),
                known: FailureKind::ALL.iter().map(|kind| kind.as_str()).collect(),
            })
        );
        assert_eq!(action("no_such_kind", None), Action::Event);
        assert!(
            undeclared_bucket_refusals() > before,
            "the refusal is counted"
        );
    }

    // --- overrides ---

    #[test]
    fn overrides_validate_closed_keys_and_actions() {
        assert!(validate_pair("sim_failure.pre_encode", "observe").is_ok());
        assert!(validate_pair("sim_failure", "exit").is_ok());
        assert_eq!(
            validate_pair("nope", "exit"),
            Err(OverrideError::UnknownBucket("nope".to_owned()))
        );
        assert_eq!(
            validate_pair("sim_failure.nope", "exit"),
            Err(OverrideError::UnknownBucket("sim_failure.nope".to_owned()))
        );
        assert_eq!(
            validate_pair("sim_failure", "yolo"),
            Err(OverrideError::UnknownAction(
                "unknown variant \"yolo\": expected one of observe, event, quarantine, exit"
                    .to_owned()
            ))
        );
    }

    #[test]
    fn action_try_from_unknown_spelling_names_raw_and_known_set() {
        let err = Action::try_from("yolo").unwrap_err();
        assert_eq!(err.raw, "yolo");
        assert_eq!(
            err.known,
            Action::ALL.iter().map(|a| a.as_str()).collect::<Vec<_>>()
        );
        let message = err.to_string();
        assert!(
            message.contains("yolo") && message.contains("quarantine"),
            "raw value and known set missing from: {message}"
        );
    }

    #[test]
    fn action_try_from_accepts_the_operator_spellings() {
        assert_eq!(Action::try_from("observe"), Ok(Action::Observe));
        assert_eq!(Action::try_from(" Exit "), Ok(Action::Exit));
        assert_eq!(Action::try_from("QUARANTINE"), Ok(Action::Quarantine));
    }

    #[test]
    fn installed_override_governs_action() {
        static FIRST: OnceLock<()> = OnceLock::new();
        // Buckets deliberately NOT asserted by the table test above: the
        // override store is process-global and tests run in parallel.
        if FIRST.set(()).is_ok() {
            install_overrides([("verify_mismatch", "observe")]).expect("valid overrides");
        }
        // Override applied: the table default for verify_mismatch would be
        // Quarantine (tainted); the operator bucket override wins.
        assert_eq!(action("verify_mismatch", None), Action::Observe);
        // Non-overridden buckets keep table defaults.
        assert_eq!(action("sim_failure", Some("rpc")), Action::Event);
        assert_eq!(action("ws_completeness", None), Action::Exit);
    }

    // --- cooldown ---

    #[test]
    fn cooldown_admits_first_then_suppresses_within_window() {
        let reg = CooldownRegistry::new();
        assert!(reg.admit("sim_failure", "0xabc", 100));
        assert!(!reg.admit("sim_failure", "0xabc", 105)); // window is 10 blocks
        assert!(!reg.admit("sim_failure", "0xabc", 109));
        assert!(reg.admit("sim_failure", "0xabc", 110)); // elapsed
    }

    #[test]
    fn cooldown_keys_are_independent() {
        let reg = CooldownRegistry::new();
        assert!(reg.admit("sim_failure", "0xabc", 100));
        assert!(reg.admit("sim_failure", "0xdef", 100)); // different id
        assert!(reg.admit("ws_completeness", "0xabc", 100)); // different kind
    }
}
