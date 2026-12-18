//! The whole-database updater status read (ADR-112 D11).
//!
//! One snapshot of every registered projection and every current run record,
//! taken in one query-only transaction under the shared maintenance
//! participation every read takes — never the exclusive maintenance hold. The
//! read takes no chain observation, so it issues no RPC and judges no cursor
//! lag: health is derived from the fence probe and the record's own heartbeat.
//!
//! Two sources answer one status. The projection's own row is authoritative for
//! where the cursor stands and for continuous eligibility (ADR-111 D3, ADR-112
//! D8); the registry row is the run's record — its identity, lifecycle,
//! disposition, evidence usage, predecessor, and pinned clear. A projection with
//! no registry record is reported as such, and a registry record whose
//! projection row is gone is still reported, because an intervention must stay
//! visible even when the market or exchange behind it was deleted.

use std::collections::BTreeMap;
use std::path::Path;

use rusqlite::Connection;

use crate::connection::DegenbotDb;
use crate::exchange_status::{exchange_status_on, ExchangeSyncStatus};
use crate::maintenance::ParticipantGuard;
use crate::read_session::ReadError;
use crate::schema::table;
use crate::sync::fence::{self, FenceProbe};
use crate::sync::identity::{ProjectionFamily, ProjectionId};
use crate::sync::lifecycle::{ContinuousEligibility, CursorOrigin, Health, TerminalDisposition};
use crate::sync::registry::{ContinuousObservation, RunRecord, RunRegistry};
use crate::sync::SyncError;

/// What a projection's stored continuous eligibility can prove.
///
/// The distinction between `NotEvaluated`, an evaluation that produced
/// evidence, and `Unavailable` is the point: a stored claim whose observation is
/// missing proves nothing, and a reader must not present it as an eligible
/// projection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContinuousEvidence {
    /// No continuous attempt has ever evaluated this projection.
    NotEvaluated,
    /// Exact branch progress exists, observed at a finalized watermark.
    Eligible {
        /// The finalized watermark the evaluation observed.
        observed_finalized: i64,
        /// When the evaluation took that observation.
        observed_at_ms: i64,
    },
    /// The stored forward cursor sits above the observed finalized watermark, so
    /// continuous resume needs a reset (ADR-111 D5).
    ResetRequired {
        /// The finalized watermark the evaluation observed.
        observed_finalized: i64,
        /// When the evaluation took that observation.
        observed_at_ms: i64,
    },
    /// The row's stored eligibility names a state its observation does not
    /// support: no finalized height or time was recorded with it.
    Unavailable {
        /// The stored eligibility that carries no observation.
        eligibility: ContinuousEligibility,
    },
}

/// Where one projection's cursor stands, read from the projection's own row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectionCursor {
    origin: Option<CursorOrigin>,
    block: Option<i64>,
    hash: Option<String>,
    continuous: ContinuousObservation,
}

impl ProjectionCursor {
    /// The completeness claim the row carries, when it has classified one.
    #[must_use]
    pub const fn origin(&self) -> Option<CursorOrigin> {
        self.origin
    }

    /// The row's numeric position: a forward marker, a bootstrap stamp, or
    /// nothing.
    #[must_use]
    pub const fn block(&self) -> Option<i64> {
        self.block
    }

    /// The row's terminal resume anchor or continuous branch hash.
    #[must_use]
    pub fn hash(&self) -> Option<&str> {
        self.hash.as_deref()
    }

    /// The row's stored continuous eligibility and the observation beside it.
    #[must_use]
    pub const fn continuous(&self) -> &ContinuousObservation {
        &self.continuous
    }

    /// What the stored eligibility proves, never what it merely asserts.
    #[must_use]
    pub fn evidence(&self) -> ContinuousEvidence {
        if self.continuous.eligibility == ContinuousEligibility::NotEvaluated {
            return ContinuousEvidence::NotEvaluated;
        }
        let Some((observed_finalized, observed_at_ms)) = self
            .continuous
            .observed_finalized
            .zip(self.continuous.observed_at_ms)
        else {
            return ContinuousEvidence::Unavailable {
                eligibility: self.continuous.eligibility,
            };
        };
        match self.continuous.eligibility {
            ContinuousEligibility::Eligible => ContinuousEvidence::Eligible {
                observed_finalized,
                observed_at_ms,
            },
            ContinuousEligibility::ContinuousResetRequired => ContinuousEvidence::ResetRequired {
                observed_finalized,
                observed_at_ms,
            },
            ContinuousEligibility::NotEvaluated => ContinuousEvidence::NotEvaluated,
        }
    }
}

/// The registered identity a projection row carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Registration {
    chain_id: i64,
    name: String,
    active: bool,
}

impl Registration {
    /// The chain the projection belongs to.
    #[must_use]
    pub const fn chain_id(&self) -> i64 {
        self.chain_id
    }

    /// The registered name (an exchange's DEX slug or a market's name).
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Whether this projection is activated.
    #[must_use]
    pub const fn active(&self) -> bool {
        self.active
    }
}

/// One projection scope's status: what is registered, where its cursor stands,
/// its current run record, and the health the fence probe derives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdaterStatus {
    projection: ProjectionId,
    registration: Option<Registration>,
    cursor: Option<ProjectionCursor>,
    exchange_sync: Option<ExchangeSyncStatus>,
    record: Option<RunRecord>,
    fence: FenceProbe,
    health: Health,
    heartbeat_age_ms: Option<i64>,
}

impl UpdaterStatus {
    /// The scope this status describes.
    #[must_use]
    pub const fn projection(&self) -> &ProjectionId {
        &self.projection
    }

    /// The scope's family and member id.
    #[must_use]
    pub const fn family(&self) -> ProjectionFamily {
        self.projection.family()
    }

    /// The registry key and console spelling of the scope.
    #[must_use]
    pub fn key(&self) -> String {
        self.projection.key()
    }

    /// The projection row that registered this scope, when one exists.
    #[must_use]
    pub const fn registration(&self) -> Option<&Registration> {
        self.registration.as_ref()
    }

    /// Where the projection's own row says its cursor stands, when it has one.
    #[must_use]
    pub const fn cursor(&self) -> Option<&ProjectionCursor> {
        self.cursor.as_ref()
    }

    /// What the projection's stored continuous eligibility proves.
    #[must_use]
    pub fn evidence(&self) -> Option<ContinuousEvidence> {
        self.cursor.as_ref().map(ProjectionCursor::evidence)
    }

    /// The derived discovery/liquidity status for a configured pool exchange.
    #[must_use]
    pub fn exchange_sync(&self) -> Option<&ExchangeSyncStatus> {
        self.exchange_sync.as_ref()
    }

    /// The scope's current run record, when it has one.
    #[must_use]
    pub const fn record(&self) -> Option<&RunRecord> {
        self.record.as_ref()
    }

    /// What the fence probe saw beside this record.
    #[must_use]
    pub const fn fence(&self) -> FenceProbe {
        self.fence
    }

    /// The health derived from the record and the probe.
    #[must_use]
    pub const fn health(&self) -> Health {
        self.health
    }

    /// How old the recorded heartbeat is at the snapshot's clock.
    #[must_use]
    pub const fn heartbeat_age_ms(&self) -> Option<i64> {
        self.heartbeat_age_ms
    }

    /// Whether the scope still owes a supervisor a non-clean disposition: the
    /// predicate form of [`Self::supervisor_disposition`].
    ///
    /// It is not a restart-refusal claim. A `Retryable` record admits the next
    /// acquisition, and an `OperatorActionRequired` record refuses one only when
    /// the caller's request repeats the pending action the record names — a
    /// judgment about a request this read never takes. What it does say is that
    /// the scope's reported verdict is not `Clean`, so a supervisor that saw
    /// this snapshot has something to act on.
    #[must_use]
    pub fn has_outstanding_disposition(&self) -> bool {
        self.supervisor_disposition()
            .is_some_and(|disposition| disposition != TerminalDisposition::Clean)
    }

    /// The disposition this scope still owes a supervisor: its record's own
    /// outcome, except that a cleared intervention owes nothing.
    #[must_use]
    pub fn supervisor_disposition(&self) -> Option<TerminalDisposition> {
        let record = self.record.as_ref()?;
        match record.disposition {
            TerminalDisposition::InterventionRequired if record.clear_satisfied() => None,
            disposition => Some(disposition),
        }
    }
}

/// Every projection's status, read from one query-only snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdaterStatusSnapshot {
    entries: Vec<UpdaterStatus>,
    taken_at_ms: i64,
}

impl UpdaterStatusSnapshot {
    const fn new(entries: Vec<UpdaterStatus>, taken_at_ms: i64) -> Self {
        Self {
            entries,
            taken_at_ms,
        }
    }

    /// The statuses, ordered by projection family.
    #[must_use]
    pub fn entries(&self) -> &[UpdaterStatus] {
        &self.entries
    }

    /// The clock the heartbeat ages and health verdicts were judged at.
    #[must_use]
    pub const fn taken_at_ms(&self) -> i64 {
        self.taken_at_ms
    }

    /// How many projections the snapshot reports.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the database has no registered projection and no run record.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// How many projections carry a run record.
    #[must_use]
    pub fn recorded(&self) -> usize {
        self.entries
            .iter()
            .filter(|entry| entry.record().is_some())
            .count()
    }

    /// One projection's status, when the snapshot covers it.
    #[must_use]
    pub fn find(&self, family: ProjectionFamily) -> Option<&UpdaterStatus> {
        self.entries.iter().find(|entry| entry.family() == family)
    }

    /// The most severe disposition still owed a supervisor, folded over every
    /// projection (ADR-112 D7/D11).
    ///
    /// `None` means no projection carries a run record at all; a snapshot whose
    /// records are all clean — or whose only interventions were cleared at their
    /// current record version — folds to `TerminalDisposition::Clean`, so a
    /// cleared record never pins a supervisor at intervention severity forever.
    #[must_use]
    pub fn disposition(&self) -> Option<TerminalDisposition> {
        if self.entries.iter().all(|entry| entry.record().is_none()) {
            return None;
        }
        Some(
            self.entries
                .iter()
                .filter_map(UpdaterStatus::supervisor_disposition)
                .max()
                .unwrap_or(TerminalDisposition::Clean),
        )
    }
}

/// Read every projection's updater status from `database` at `now_ms`.
///
/// The read is one snapshot: shared maintenance participation is taken before
/// the file is opened, the projection rows and the registry records come from
/// one read transaction, and the fence probes are live holds taken beside it —
/// the same pairing every read session's status makes.
///
/// # Errors
///
/// `ReadError::Db` when the schema gate, the participation, or the transaction
/// refuses (an unmigrated file refuses `MigrationRequired`, an exclusive
/// maintenance operation refuses `MaintenanceHeld`), and `ReadError::Sync` when a
/// row, a record, or a fence probe cannot be read.
pub fn read_updater_status(
    database: &Path,
    now_ms: i64,
) -> Result<UpdaterStatusSnapshot, ReadError> {
    let _participant = ParticipantGuard::acquire(database)?;
    let (handle, _state) = DegenbotDb::open(database)?;
    let mut guard = handle.lock();
    let transaction = guard.transaction()?;
    let registry = RunRegistry::new(database)?;
    let registered = registered_on(&transaction)?;
    let records = RunRegistry::records_on(&transaction)?;
    let exchange_status = exchange_status_on(&transaction)?;
    compose(&registry, registered, records, exchange_status, now_ms)
}

/// One registered projection row's cursor state and identity.
#[derive(Debug, Clone)]
struct RegisteredRow {
    registration: Registration,
    cursor: ProjectionCursor,
}

#[expect(clippy::needless_pass_by_value)]
fn compose(
    registry: &RunRegistry,
    registered: BTreeMap<ProjectionFamily, RegisteredRow>,
    records: Vec<RunRecord>,
    exchange_status: BTreeMap<i64, ExchangeSyncStatus>,
    now_ms: i64,
) -> Result<UpdaterStatusSnapshot, ReadError> {
    let mut scopes: BTreeMap<ProjectionFamily, (Option<RegisteredRow>, Option<RunRecord>)> =
        BTreeMap::new();
    for (family, row) in registered {
        scopes.entry(family).or_default().0 = Some(row);
    }
    for record in records {
        let family = ProjectionFamily::parse(&record.projection)?;
        scopes.entry(family).or_default().1 = Some(record);
    }

    let mut entries = Vec::with_capacity(scopes.len());
    for (family, (registered, record)) in scopes {
        let projection = projection_on(registry.database(), family)?;
        let probe = fence::probe(&projection.lock_path())?;
        let health = record.as_ref().map_or(Health::NotApplicable, |record| {
            record.health(probe, None, now_ms)
        });
        let heartbeat_age_ms = record
            .as_ref()
            .and_then(|record| record.heartbeat_at_ms)
            .map(|beat| now_ms.saturating_sub(beat));
        let exchange_sync = match (family, registered.as_ref()) {
            (
                ProjectionFamily::PoolExchange {
                    chain_id,
                    exchange_id,
                },
                Some(_),
            ) => exchange_status
                .get(&exchange_id)
                .filter(|status| status.chain_id == chain_id)
                .cloned(),
            _ => None,
        };
        let (registration, cursor) = registered.map_or((None, None), |row| {
            (Some(row.registration), Some(row.cursor))
        });
        entries.push(UpdaterStatus {
            projection,
            registration,
            cursor,
            exchange_sync,
            record,
            fence: probe,
            health,
            heartbeat_age_ms,
        });
    }
    Ok(UpdaterStatusSnapshot::new(entries, now_ms))
}

fn projection_on(database: &Path, family: ProjectionFamily) -> Result<ProjectionId, SyncError> {
    match family {
        ProjectionFamily::AaveMarket(market_id) => ProjectionId::aave_market(database, market_id),
        ProjectionFamily::PoolExchange {
            chain_id,
            exchange_id,
        } => ProjectionId::pool_exchange(database, chain_id, exchange_id),
    }
}

fn registered_on(
    connection: &Connection,
) -> Result<BTreeMap<ProjectionFamily, RegisteredRow>, ReadError> {
    let mut registered = registered_markets_on(connection)?;
    registered.extend(registered_exchanges_on(connection)?);
    Ok(registered)
}

fn registered_markets_on(
    connection: &Connection,
) -> Result<BTreeMap<ProjectionFamily, RegisteredRow>, ReadError> {
    let sql = format!(
        "SELECT id, chain_id, name, active, last_update_block, last_update_block_hash, \
         cursor_origin, continuous_eligibility, continuous_observed_finalized, \
         continuous_observed_at_ms FROM {}",
        table::AAVE_V3_MARKETS
    );
    let mut statement = connection.prepare(&sql)?;
    let mut rows = statement.query([])?;
    let mut registered = BTreeMap::new();
    while let Some(row) = rows.next()? {
        let market_id: i64 = row.get(0)?;
        let origin = CursorOrigin::parse(&row.get::<_, String>(6)?)?;
        registered.insert(
            ProjectionFamily::AaveMarket(market_id),
            RegisteredRow {
                registration: Registration {
                    chain_id: row.get(1)?,
                    name: row.get(2)?,
                    active: row.get(3)?,
                },
                cursor: ProjectionCursor {
                    origin: Some(origin),
                    block: row.get(4)?,
                    hash: row.get(5)?,
                    continuous: ContinuousObservation {
                        eligibility: ContinuousEligibility::parse(&row.get::<_, String>(7)?)?,
                        observed_finalized: row.get(8)?,
                        observed_at_ms: row.get(9)?,
                    },
                },
            },
        );
    }
    Ok(registered)
}

fn registered_exchanges_on(
    connection: &Connection,
) -> Result<BTreeMap<ProjectionFamily, RegisteredRow>, ReadError> {
    let sql = format!(
        "SELECT id, chain_id, name, active FROM {}",
        table::EXCHANGES
    );
    let mut statement = connection.prepare(&sql)?;
    let mut rows = statement.query([])?;
    let mut registered = BTreeMap::new();
    while let Some(row) = rows.next()? {
        let exchange_id: i64 = row.get(0)?;
        let chain_id: i64 = row.get(1)?;
        registered.insert(
            ProjectionFamily::PoolExchange {
                chain_id,
                exchange_id,
            },
            RegisteredRow {
                registration: Registration {
                    chain_id,
                    name: row.get(2)?,
                    active: row.get(3)?,
                },
                cursor: ProjectionCursor {
                    origin: None,
                    block: None,
                    hash: None,
                    continuous: ContinuousObservation::default(),
                },
            },
        );
    }
    Ok(registered)
}
