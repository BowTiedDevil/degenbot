//! The Aave current-state strategy admission seam (ADR-112 D7 activation).
//!
//! A strategy that declares it consumes Aave market DB state
//! ([`AaveStateDependency`]) admits its work through one gate
//! ([`AaveStateGate`]) built over the market scopes' continuous updater
//! status. Startup fails closed with a typed, actionable refusal whenever no
//! healthy continuous updater exists ([`AaveStartupRefusal`]); after startup,
//! the same judgment blocks NEW work at the seam before it reads unpinned
//! current state ([`AaveWorkRefusal`]), while work already admitted finishes
//! against the pin it took at its own admission ([`PinnedAaveState`]) — the
//! pin carries the chain anchor and the market snapshot facts one admitted
//! transaction read, and nothing on it re-reads or downgrades.
//!
//! A strategy that declares no dependency carries no gate: pool-only work keeps
//! its `Observe` construction snapshots, live chain feed, and pinned anchors
//! untouched.

use std::fmt;
use std::sync::Arc;

use degenbot_core::op_warn;
use degenbot_db::read_session::{Observation, ObservationError, ReadError, ScopeStatus};
use degenbot_db::sync::require_current_admits;
use degenbot_db::{DegenbotDb, Health, Lifecycle, ProjectionId};

use crate::frame_pipeline::trace_jsonl;

/// The Aave market DB state one strategy declares it consumes.
///
/// The declaration is the activation switch: a strategy that names no market
/// scope imposes no updater requirement, and the gate is only built where a
/// declaration exists.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AaveStateDependency {
    scopes: Vec<ProjectionId>,
}

impl AaveStateDependency {
    /// The declaration over `scopes`: every market scope the strategy's work
    /// reads current state from.
    ///
    /// # Errors
    ///
    /// [`AaveDeclarationError::Empty`] for a declaration naming no market,
    /// and [`AaveDeclarationError::Duplicate`] for one naming a scope twice.
    pub fn new(
        scopes: impl IntoIterator<Item = ProjectionId>,
    ) -> Result<Self, AaveDeclarationError> {
        let scopes: Vec<ProjectionId> = scopes.into_iter().collect();
        if scopes.is_empty() {
            return Err(AaveDeclarationError::Empty);
        }
        for (index, scope) in scopes.iter().enumerate() {
            if scopes[..index].contains(scope) {
                return Err(AaveDeclarationError::Duplicate {
                    scope: scope.clone(),
                });
            }
        }
        Ok(Self { scopes })
    }

    /// The declared market scopes.
    #[must_use]
    pub fn scopes(&self) -> &[ProjectionId] {
        &self.scopes
    }
}

/// A declaration that can name no coherent dependency.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AaveDeclarationError {
    /// The declaration names no market scope.
    Empty,
    /// The declaration names one market scope twice.
    Duplicate {
        /// The scope named more than once.
        scope: ProjectionId,
    },
}

impl fmt::Display for AaveDeclarationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => {
                f.write_str("an Aave state dependency must name at least one market scope")
            }
            Self::Duplicate { scope } => write!(f, "the {scope} scope is declared twice"),
        }
    }
}

impl std::error::Error for AaveDeclarationError {}

/// The bounded reason labels health-loss telemetry carries.
///
/// One label per refusal arm and nothing else: the metric value set is closed
/// exactly like the frame decision reasons, so a dashboard never meets a
/// reason string outside this list.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HealthLossReason {
    /// No run record exists for the market scope.
    NoStatus,
    /// The run is starting: no unit has been produced yet.
    Starting,
    /// The run is catching up: the market state is not a coherent current world.
    CatchingUp,
    /// The run is recovering a noncanonical branch.
    Recovering,
    /// The run is paused, refusing new commits on purpose.
    Paused,
    /// The run is stopping.
    Stopping,
    /// The run has stopped.
    Stopped,
    /// The run failed.
    Failed,
    /// The writer is stale: free fence or an old heartbeat.
    Stale,
    /// The cursor lags the observed head past the lag threshold.
    Lagging,
    /// The fence cannot be reconciled with the record.
    Compromised,
    /// The caller's observation is older than the policy admits.
    ObservationStale,
    /// The status read itself failed.
    ReadFailure,
}

impl HealthLossReason {
    /// Every label, in declaration order: the closed metric value set.
    pub const ALL: &'static [Self] = &[
        Self::NoStatus,
        Self::Starting,
        Self::CatchingUp,
        Self::Recovering,
        Self::Paused,
        Self::Stopping,
        Self::Stopped,
        Self::Failed,
        Self::Stale,
        Self::Lagging,
        Self::Compromised,
        Self::ObservationStale,
        Self::ReadFailure,
    ];

    /// The label the telemetry event carries.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NoStatus => "no_status",
            Self::Starting => "starting",
            Self::CatchingUp => "catching_up",
            Self::Recovering => "recovering",
            Self::Paused => "paused",
            Self::Stopping => "stopping",
            Self::Stopped => "stopped",
            Self::Failed => "failed",
            Self::Stale => "stale",
            Self::Lagging => "lagging",
            Self::Compromised => "compromised",
            Self::ObservationStale => "observation_stale",
            Self::ReadFailure => "read_failure",
        }
    }

    /// The operator action that resolves this refusal.
    #[must_use]
    pub const fn remedy(self) -> &'static str {
        match self {
            Self::NoStatus | Self::Starting | Self::CatchingUp | Self::Recovering => {
                "start `degenbot aave sync` and wait for the market to reach following + live"
            }
            Self::Paused => {
                "read the paused run's reason in `degenbot database status`; it resumes or needs the named operator action"
            }
            Self::Stopping | Self::Stopped => {
                "restart the continuous updater (`degenbot aave sync`) to start a new run"
            }
            Self::Failed => {
                "read the failed run's last error in `degenbot database status`, resolve it, and restart the updater"
            }
            Self::Stale => {
                "the writer died or stalled: restart it, or clear a dead run's record with `degenbot database clear-updater` after stopping the old process"
            }
            Self::Lagging => "wait for the updater to catch up to the observed head",
            Self::Compromised => {
                "the projection fence cannot be reconciled: stop the old process, then `degenbot database clear-updater`"
            }
            Self::ObservationStale => "acquire a fresh chain observation and retry",
            Self::ReadFailure => "inspect the database error and retry",
        }
    }

    /// The label a refused read states.
    ///
    /// Total over every read refusal: the policy's own verdict carries the
    /// status it judged, so that status names one of the lifecycle or health
    /// labels, and every refusal that never reached a status judgment is the
    /// read-failure class.
    fn of_read_error(error: &ReadError) -> Self {
        match error {
            ReadError::Refused { status, .. } => Self::of_status(status),
            ReadError::ObservationStale { .. } => Self::ObservationStale,
            ReadError::Db(_)
            | ReadError::Sync(_)
            | ReadError::Cursor(_)
            | ReadError::Scope(_)
            | ReadError::HeldReadClosed
            | ReadError::UntrackedHandle
            | ReadError::NoMarket => Self::ReadFailure,
        }
    }

    /// The label one refused status states: a lifecycle that is not `Following`
    /// names itself, and a following status is refused by its derived health.
    ///
    /// This is the one home for the judgment: [`require_current_admits`] is the
    /// rule the policy itself applies, so a label can never disagree with the
    /// admission it explains.
    fn of_status(status: &ScopeStatus) -> Self {
        let Some(lifecycle) = status.lifecycle() else {
            return Self::NoStatus;
        };
        if require_current_admits(lifecycle, status.health()) {
            return Self::ReadFailure;
        }
        match lifecycle {
            Lifecycle::Starting => Self::Starting,
            Lifecycle::CatchingUp => Self::CatchingUp,
            Lifecycle::Recovering => Self::Recovering,
            Lifecycle::Paused => Self::Paused,
            Lifecycle::Stopping => Self::Stopping,
            Lifecycle::Stopped => Self::Stopped,
            Lifecycle::Failed => Self::Failed,
            Lifecycle::Following => match status.health() {
                Health::Compromised => Self::Compromised,
                Health::Stale => Self::Stale,
                Health::Lagging => Self::Lagging,
                Health::Live | Health::NotApplicable | Health::Unknown => Self::ReadFailure,
            },
        }
    }
}

/// Why an Aave-dependent strategy cannot start: the named scope's status does
/// not admit a current read, and `remedy` is the operator action that
/// resolves it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AaveStartupRefusal {
    /// The declared scope that refused.
    pub scope: ProjectionId,
    /// The bounded reason label.
    pub reason: HealthLossReason,
    /// The status's own verdict text, verbatim.
    pub detail: String,
}

impl AaveStartupRefusal {
    /// The operator action that resolves this refusal.
    #[must_use]
    pub const fn remedy(&self) -> &'static str {
        self.reason.remedy()
    }
}

impl fmt::Display for AaveStartupRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "the Aave-dependent strategy cannot start: {} does not admit a current read ({}); {}",
            self.scope,
            self.detail,
            self.remedy()
        )
    }
}

impl std::error::Error for AaveStartupRefusal {}

/// Why NEW Aave-dependent work is blocked after startup: the same status
/// judgment, taken before the work would read unpinned current state. Work
/// already admitted is not touched — it finishes against its own pin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AaveWorkRefusal {
    /// The declared scope that refused.
    pub scope: ProjectionId,
    /// The bounded reason label.
    pub reason: HealthLossReason,
    /// The status's own verdict text, verbatim.
    pub detail: String,
}

impl AaveWorkRefusal {
    /// The operator action that resolves this refusal.
    #[must_use]
    pub const fn remedy(&self) -> &'static str {
        self.reason.remedy()
    }
}

impl fmt::Display for AaveWorkRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "new Aave-dependent work is blocked: {} does not admit a current read ({}); {}",
            self.scope,
            self.detail,
            self.remedy()
        )
    }
}

impl std::error::Error for AaveWorkRefusal {}

/// The chain anchor one admitted work unit is pinned to: the head the
/// admission's observation saw, and when it saw it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PinnedAnchor {
    chain_head: i64,
    observed_at_ms: i64,
}

impl PinnedAnchor {
    /// The observed head this work unit replays against.
    #[must_use]
    pub const fn chain_head(self) -> i64 {
        self.chain_head
    }

    /// When the admission's observation was taken.
    #[must_use]
    pub const fn observed_at_ms(self) -> i64 {
        self.observed_at_ms
    }
}

/// One declared market scope's admitted snapshot facts, read inside the
/// admitting transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinnedScope {
    status: ScopeStatus,
}

impl PinnedScope {
    /// The scope's admitted status: lifecycle, derived health, fence, and the
    /// mirrored cursor the snapshot is stamped at.
    #[must_use]
    pub const fn status(&self) -> &ScopeStatus {
        &self.status
    }

    /// The market snapshot block the admitted transaction saw, when the record
    /// mirrors one.
    #[must_use]
    pub fn snapshot_block(&self) -> Option<i64> {
        self.status.record().and_then(|record| record.cursor)
    }
}

/// The pin admitted work holds: the chain anchor plus one admitted snapshot
/// per declared scope.
///
/// The pin states the position and the per-scope status the admission judged,
/// and carries no read door and no refresh: work that finishes late finishes on
/// this pin rather than re-reading current state under whatever policy is
/// convenient then. It is not a substitute for a current-state read — an
/// admitted frame holds no position observation by virtue of this pin, and a
/// current position read independently requires its own `RequireCurrent`
/// observation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinnedAaveState {
    anchor: PinnedAnchor,
    scopes: Vec<PinnedScope>,
}

impl PinnedAaveState {
    /// The chain anchor this work unit is pinned to.
    #[must_use]
    pub const fn anchor(&self) -> PinnedAnchor {
        self.anchor
    }

    /// The admitted snapshot facts, one per declared scope.
    #[must_use]
    pub fn scopes(&self) -> &[PinnedScope] {
        &self.scopes
    }

    /// The admitted snapshot for `scope`, when the dependency declares it.
    #[must_use]
    pub fn scope(&self, scope: &ProjectionId) -> Option<&PinnedScope> {
        self.scopes
            .iter()
            .find(|pinned| pinned.status.projection() == scope)
    }
}

/// The Aave current-state admission seam one Aave-dependent strategy drives.
pub struct AaveStateGate {
    db: Arc<DegenbotDb>,
    dependency: AaveStateDependency,
}

impl AaveStateGate {
    /// The gate over `dependency`'s declared market scopes on `db`.
    #[must_use]
    pub fn new(db: Arc<DegenbotDb>, dependency: AaveStateDependency) -> Self {
        Self { db, dependency }
    }

    /// The declaration this gate enforces.
    #[must_use]
    pub fn dependency(&self) -> &AaveStateDependency {
        &self.dependency
    }

    /// Startup admission: every declared scope must admit a current read, or
    /// the strategy fails closed with the typed, actionable refusal.
    ///
    /// # Errors
    ///
    /// [`AaveStartupRefusal`] naming the first scope that refused.
    pub fn startup(&self, observation: Observation) -> Result<PinnedAaveState, AaveStartupRefusal> {
        self.admit_all(observation)
            .map_err(|(scope, reason, detail)| AaveStartupRefusal {
                scope,
                reason,
                detail,
            })
    }

    /// The work-admission seam: called before NEW Aave-dependent work reads
    /// current state. Any health loss since startup refuses here — with
    /// strategy-visible telemetry — and the work never starts; work already
    /// admitted keeps its own pin.
    ///
    /// # Errors
    ///
    /// [`AaveWorkRefusal`] naming the first scope that refused.
    pub fn admit_new_work(
        &self,
        observation: Observation,
    ) -> Result<PinnedAaveState, AaveWorkRefusal> {
        self.admit_all(observation)
            .map_err(|(scope, reason, detail)| {
                emit_health_loss(&scope, reason, &detail);
                AaveWorkRefusal {
                    scope,
                    reason,
                    detail,
                }
            })
    }

    /// One admission round over every declared scope: each scope's own
    /// `RequireCurrent` transaction (disjoint projections advance
    /// concurrently), collecting the pin from the admitting cuts.
    fn admit_all(
        &self,
        observation: Observation,
    ) -> Result<PinnedAaveState, (ProjectionId, HealthLossReason, String)> {
        let mut scopes = Vec::with_capacity(self.dependency.scopes().len());
        for scope in self.dependency.scopes() {
            let admitted = self.db.require_current(scope, observation, |session| {
                Ok(session.current_status().clone())
            });
            match admitted {
                Ok(status) => scopes.push(PinnedScope { status }),
                Err(error) => return Err(refusal_triplet(scope, &error)),
            }
        }
        Ok(PinnedAaveState {
            anchor: PinnedAnchor {
                chain_head: observation.chain_head(),
                observed_at_ms: observation.observed_at_ms(),
            },
            scopes,
        })
    }
}

fn refusal_triplet(
    scope: &ProjectionId,
    error: &ReadError,
) -> (ProjectionId, HealthLossReason, String) {
    (
        scope.clone(),
        HealthLossReason::of_read_error(error),
        error.to_string(),
    )
}

/// Why the boot's declared Aave dependency could not be admitted: the facts the
/// declaration, the database handle, or the startup admission refused.
///
/// One typed category per boot fact, carried through
/// [`crate::backrun_driver::BackrunBootError::AaveAdmission`], so a host reports
/// the category it booted into instead of parsing a rendered message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AaveBootRefusal {
    /// The facet declared Aave market DB state, but the boot carries no
    /// database.
    MissingDatabase,
    /// The declared state needs a file-backed database: an in-memory handle
    /// carries no run record or projection fence to admit against.
    UntrackedDatabase,
    /// A declared entry is not a market id.
    MalformedDeclaration {
        /// The declared entry, verbatim.
        entry: String,
    },
    /// The declaration itself names no coherent dependency.
    Declaration(AaveDeclarationError),
    /// The declared market has no projection scope on this database: its path
    /// identity did not resolve.
    UnresolvableScope {
        /// The market the entry named.
        market_id: i64,
        /// Why the scope could not be named.
        reason: String,
    },
    /// The startup chain observation could not be acquired.
    Observation(ObservationError),
    /// The declared markets' startup admission refused.
    Startup(AaveStartupRefusal),
}

impl fmt::Display for AaveBootRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingDatabase => f.write_str(
                "the strategy declares Aave market DB state but the boot carries no database",
            ),
            Self::UntrackedDatabase => f.write_str(
                "the declared Aave market DB state needs a file-backed database: an in-memory \
                 handle carries no run record or fence to admit against",
            ),
            Self::MalformedDeclaration { entry } => {
                write!(
                    f,
                    "the declared Aave market id {entry:?} is not a market id"
                )
            }
            Self::Declaration(error) => error.fmt(f),
            Self::UnresolvableScope { market_id, reason } => write!(
                f,
                "the declared Aave market {market_id} has no projection scope on this database: \
                 {reason}"
            ),
            Self::Observation(error) => write!(
                f,
                "the startup chain observation could not be acquired: {error}"
            ),
            Self::Startup(refusal) => refusal.fmt(f),
        }
    }
}

impl std::error::Error for AaveBootRefusal {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Declaration(error) => Some(error),
            Self::Observation(error) => Some(error),
            Self::Startup(refusal) => Some(refusal),
            Self::MissingDatabase
            | Self::UntrackedDatabase
            | Self::MalformedDeclaration { .. }
            | Self::UnresolvableScope { .. } => None,
        }
    }
}

/// The boot's declared Aave dependency, admitted before any driver starts
/// (ADR-112 D7 activation at the composition root).
///
/// `declared` is the facet's `aave_markets` declaration, raw: an empty
/// declaration answers `Ok(None)` and imposes no updater requirement at all.
/// A non-empty declaration parses its market ids against `db`'s file, builds
/// the gate, and runs the startup admission against one fresh chain
/// observation — a refusal (typed, actionable) aborts the boot here rather
/// than starting a driver that cannot admit its work.
///
/// # Errors
///
/// [`AaveBootRefusal`] naming the absent or untracked database, the malformed
/// declaration entry, the incoherent declaration, the unresolvable market scope,
/// the failed startup observation, or the startup admission's own refusal.
pub async fn compose_boot_gate(
    declared: &[String],
    db: Option<&std::sync::Arc<DegenbotDb>>,
    provider: &degenbot_rpc::provider::AlloyProvider,
) -> Result<Option<Arc<AaveStateGate>>, AaveBootRefusal> {
    if declared.is_empty() {
        return Ok(None);
    }
    let db = db.ok_or(AaveBootRefusal::MissingDatabase)?;
    let database = db
        .main_database_file()
        .ok_or(AaveBootRefusal::UntrackedDatabase)?;
    let mut scopes = Vec::with_capacity(declared.len());
    for entry in declared {
        let market_id =
            entry
                .parse::<i64>()
                .map_err(|_| AaveBootRefusal::MalformedDeclaration {
                    entry: entry.clone(),
                })?;
        scopes.push(
            ProjectionId::aave_market(&database, market_id).map_err(|error| {
                AaveBootRefusal::UnresolvableScope {
                    market_id,
                    reason: error.to_string(),
                }
            })?,
        );
    }
    let dependency = AaveStateDependency::new(scopes).map_err(AaveBootRefusal::Declaration)?;
    let gate = AaveStateGate::new(Arc::clone(db), dependency);
    let observation =
        Observation::acquire(&degenbot_rpc::observation::AlloyObservationProvider::new(
            degenbot_rpc::provider::AlloyProvider::clone(provider),
        ))
        .await
        .map_err(AaveBootRefusal::Observation)?;
    gate.startup(observation)
        .map_err(AaveBootRefusal::Startup)?;
    Ok(Some(Arc::new(gate)))
}

/// Strategy-visible health-loss telemetry: one bounded-label event on the
/// operator channel and one on the offline-review capture.
fn emit_health_loss(scope: &ProjectionId, reason: HealthLossReason, detail: &str) {
    op_warn!(
        domain = aave,
        scope = %scope,
        reason = reason.as_str(),
        detail = %detail,
        "Aave current-state health loss: new strategy work blocked"
    );
    trace_jsonl(
        "aave_health_loss",
        serde_json::json!({
            "scope": scope.to_string(),
            "reason": reason.as_str(),
            "detail": detail,
        }),
    );
}
