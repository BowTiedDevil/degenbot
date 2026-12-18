//! Derived exchange status read over the `exchange_sync_status` view.
//!
//! The view is the discovery/liquidity read model for configured exchanges.
//! Run ownership and liveness stay on the `read_updater_status` spine: the
//! snapshot reader below composes this view onto that spine by projection key,
//! so a registry record whose exchange configuration row is gone remains
//! visible as an orphan with NULL discovery/liquidity fields.

use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;

use rusqlite::Connection;

use crate::error::DbError;
use crate::read_session::ReadError;
use crate::sync::fence::FenceProbe;
use crate::sync::identity::ProjectionFamily;
use crate::sync::lifecycle::{Health, TerminalDisposition};
use crate::sync::registry::RunRecord;
use crate::updater_status::read_updater_status;

/// The discovery completeness category of one configured exchange.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscoveryState {
    /// Baseline present and durably invalidated (precedence 1).
    LegacyBaselineInvalidated,
    /// Unadopted staged evidence / unresolved disposition (precedence 2).
    LegacyAdoptionRequired,
    /// Verified legacy baseline plus non-null scanned triple (precedence 3).
    BaselineScanned,
    /// Verified legacy baseline with NULL frontier and genesis claim = 1
    /// (precedence 4).
    ClaimBaseline,
    /// Verified legacy baseline only, genesis claim = 0 (precedence 5).
    BaselineOnly,
    /// Durable resnapshot resolution recorded (precedence 6).
    ResolvedByResnapshot,
    /// The scanned triple is present: discovery has an exact frontier.
    Scanned,
    /// A claim row exists with `covered_from_genesis=1` and no scanned triple
    /// (ADR-120 claim retained).
    ClaimOnly,
    /// A row exists with `covered_from_genesis=0` and no scanned triple.
    FrontierUnavailable,
    /// No discovery-state row exists for the exchange.
    NeverScanned,
}

impl DiscoveryState {
    /// Every classification, in the ADR-119 W11 precedence order.
    pub const ALL: &'static [Self] = &[
        Self::LegacyBaselineInvalidated,
        Self::LegacyAdoptionRequired,
        Self::BaselineScanned,
        Self::ClaimBaseline,
        Self::BaselineOnly,
        Self::ResolvedByResnapshot,
        Self::Scanned,
        Self::ClaimOnly,
        Self::FrontierUnavailable,
        Self::NeverScanned,
    ];

    /// The wire spelling used by CLI JSON and documentation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::LegacyBaselineInvalidated => "legacy_baseline_invalidated",
            Self::LegacyAdoptionRequired => "legacy_adoption_required",
            Self::BaselineScanned => "baseline_scanned",
            Self::ClaimBaseline => "claim_baseline",
            Self::BaselineOnly => "baseline_only",
            Self::ResolvedByResnapshot => "resolved_by_resnapshot",
            Self::Scanned => "scanned",
            Self::ClaimOnly => "claim_only",
            Self::FrontierUnavailable => "frontier_unavailable",
            Self::NeverScanned => "never_scanned",
        }
    }
}

impl fmt::Display for DiscoveryState {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// One exchange's discovery completeness, decoded from `exchange_sync_status`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[expect(clippy::struct_excessive_bools)]
pub struct DiscoveryStatus {
    /// The classified discovery state.
    pub state: DiscoveryState,
    /// Whether an `exchange_discovery_state` row exists.
    pub state_present: bool,
    /// The retained genesis completeness claim.
    pub from_genesis: bool,
    /// Whether the scanned triple is present.
    pub scanned: bool,
    /// The scanned frontier block, when scanned.
    pub scanned_block: Option<i64>,
    /// The scanned frontier hash, when scanned.
    pub scanned_hash: Option<String>,
    /// The scanned frontier origin (`genesis` or `windowed`), when scanned.
    pub origin: Option<String>,
    /// The stored legacy baseline block, when a baseline exists.
    pub legacy_baseline_block: Option<i64>,
    /// The stored legacy baseline hash, when a baseline exists.
    pub legacy_baseline_hash: Option<String>,
    /// The stored legacy baseline provenance source enum spelling.
    pub legacy_baseline_source: Option<String>,
    /// The stored six-value canonical verification result.
    pub legacy_baseline_verification: Option<String>,
    /// Whether the baseline is durably invalidated.
    pub legacy_baseline_invalidated: bool,
    /// Whether unadopted staged legacy evidence requires adoption/resolution.
    pub legacy_adoption_required: bool,
    /// Whether a durable resnapshot resolution was recorded.
    pub resolved_by_resnapshot: bool,
    /// The stored ADR-120 forward-completeness predicate (read-only surface).
    pub baseline_covered: bool,
}

impl DiscoveryStatus {
    /// The text rendering of the discovery group (without the group prefix).
    #[must_use]
    pub fn text(&self) -> String {
        match self.state {
            DiscoveryState::LegacyBaselineInvalidated => format!(
                "legacy_baseline_invalidated (legacy baseline at block {} invalidated; run degenbot pool adopt-legacy --resnapshot-unresolved)",
                self.legacy_baseline_block.unwrap_or_default()
            ),
            DiscoveryState::LegacyAdoptionRequired => {
                "legacy_adoption_required (legacy evidence staged; run degenbot pool adopt-legacy or --resnapshot-unresolved)".to_string()
            }
            DiscoveryState::BaselineScanned => format!(
                "legacy baseline at block {}; scanned through {} ({}, from genesis: {})",
                self.legacy_baseline_block.unwrap_or_default(),
                self.scanned_block.unwrap_or_default(),
                self.origin.as_deref().unwrap_or("unknown"),
                if self.from_genesis { "yes" } else { "no" }
            ),
            DiscoveryState::ClaimBaseline => format!(
                "legacy baseline at block {}; from genesis: yes; scan frontier unavailable (claim retained)",
                self.legacy_baseline_block.unwrap_or_default()
            ),
            DiscoveryState::BaselineOnly => format!(
                "legacy baseline at block {}; from genesis: no; scan frontier unavailable (baseline retained)",
                self.legacy_baseline_block.unwrap_or_default()
            ),
            DiscoveryState::ResolvedByResnapshot => {
                "resolved_by_resnapshot (forward scan may proceed; not genesis coverage)".to_string()
            }
            DiscoveryState::Scanned => format!(
                "scanned through {} ({}, from genesis: {})",
                self.scanned_block.unwrap_or_default(),
                self.origin.as_deref().unwrap_or("unknown"),
                if self.from_genesis { "yes" } else { "no" }
            ),
            DiscoveryState::ClaimOnly => {
                "from genesis: yes; scan frontier unavailable (claim retained)".to_string()
            }
            DiscoveryState::FrontierUnavailable => {
                "from genesis: no; scan frontier unavailable".to_string()
            }
            DiscoveryState::NeverScanned => "never scanned".to_string(),
        }
    }
}

/// One exchange's per-pool liquidity summary, decoded from `exchange_sync_status`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiquidityStatus {
    /// Registered subjects across `pools` and managed V4 pools.
    pub total_pools: u64,
    /// Subjects in `pending` (explicit or missing cursor).
    pub pending_pools: u64,
    /// Registered subjects with no cursor row.
    pub missing_cursor_pools: u64,
    /// Subjects in `snapshotting`.
    pub snapshotting_pools: u64,
    /// Subjects in `catching_up`.
    pub catching_up_pools: u64,
    /// Subjects in `ready`.
    pub ready_pools: u64,
    /// Subjects in `resnapshot_required`.
    pub resnapshot_required_pools: u64,
    /// `total_pools - ready_pools`, including missing cursors.
    pub incomplete_pools: u64,
    /// The sticky minimum synced-through floor, when every subject is live.
    pub liquidity_coverage_floor: Option<i64>,
    /// The sticky minimum snapshot floor, when every subject is live.
    pub snapshot_floor: Option<i64>,
}

impl LiquidityStatus {
    /// The text rendering of the liquidity group (without the group prefix).
    #[must_use]
    pub fn text(&self) -> String {
        format!(
            "{} ready, {} catching up, {} pending, {} snapshotting, {} resnapshot required, {} missing cursor, incomplete {}, coverage floor {}",
            self.ready_pools,
            self.catching_up_pools,
            self.pending_pools,
            self.snapshotting_pools,
            self.resnapshot_required_pools,
            self.missing_cursor_pools,
            self.incomplete_pools,
            self.liquidity_coverage_floor
                .map_or_else(|| "unknown".to_string(), |block| block.to_string())
        )
    }
}

/// The derived discovery and liquidity status of one configured exchange.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExchangeSyncStatus {
    /// The `exchanges.id`.
    pub exchange_id: i64,
    /// The chain the exchange lives on.
    pub chain_id: i64,
    /// The DEX name slug.
    pub name: String,
    /// Whether the exchange is activated.
    pub active: bool,
    /// Discovery completeness.
    pub discovery: DiscoveryStatus,
    /// Per-subject liquidity summary.
    pub liquidity: LiquidityStatus,
}

/// One pool-exchange status entry: a configured exchange or an orphan registry
/// record, with its run ownership and fence-derived health.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExchangeStatusEntry {
    /// The projection registry key (`pool-exchange:<chain>:<exchange>`).
    pub projection_key: String,
    /// The chain id parsed from the projection key.
    pub chain_id: i64,
    /// The exchange id parsed from the projection key.
    pub exchange_id: i64,
    /// Whether the exchange configuration row is missing.
    pub orphan: bool,
    /// The configured DEX name, absent for an orphan.
    pub name: Option<String>,
    /// The configured activation state, absent for an orphan.
    pub active: Option<bool>,
    /// The view-derived discovery/liquidity row, absent for an orphan.
    pub exchange_sync: Option<ExchangeSyncStatus>,
    /// The current run record, when one exists.
    pub record: Option<RunRecord>,
    /// The live fence probe beside the record.
    pub fence: FenceProbe,
    /// The health derived from the record and probe (never cursor lag).
    pub health: Health,
    /// Heartbeat age at the snapshot clock, when a heartbeat exists.
    pub heartbeat_age_ms: Option<i64>,
}

impl ExchangeStatusEntry {
    /// The disposition this entry still owes a supervisor: its record's own
    /// outcome, except that a cleared intervention owes nothing.
    #[must_use]
    pub fn supervisor_disposition(&self) -> Option<TerminalDisposition> {
        let record = self.record.as_ref()?;
        match record.disposition {
            TerminalDisposition::InterventionRequired if record.clear_satisfied() => None,
            disposition => Some(disposition),
        }
    }

    /// Whether this entry still owes a supervisor a non-clean disposition.
    #[must_use]
    pub fn has_outstanding_disposition(&self) -> bool {
        self.supervisor_disposition()
            .is_some_and(|disposition| disposition != TerminalDisposition::Clean)
    }
}

/// One chain's pool-exchange status snapshot, read at one clock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExchangeStatusSnapshot {
    entries: Vec<ExchangeStatusEntry>,
    taken_at_ms: i64,
}

impl ExchangeStatusSnapshot {
    const fn new(entries: Vec<ExchangeStatusEntry>, taken_at_ms: i64) -> Self {
        Self {
            entries,
            taken_at_ms,
        }
    }

    /// The entries, ordered by exchange id then projection key.
    #[must_use]
    pub fn entries(&self) -> &[ExchangeStatusEntry] {
        &self.entries
    }

    /// The clock heartbeat ages and health verdicts were judged at.
    #[must_use]
    pub const fn taken_at_ms(&self) -> i64 {
        self.taken_at_ms
    }

    /// How many entries the snapshot reports.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the chain has no configured exchange and no orphan record.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// How many entries carry a run record.
    #[must_use]
    pub fn recorded(&self) -> usize {
        self.entries
            .iter()
            .filter(|entry| entry.record.is_some())
            .count()
    }

    /// The most severe disposition still owed a supervisor, folded over every
    /// reported entry. `None` when no entry carries a record; a snapshot whose
    /// records are all clean or cleared folds to `Clean`.
    #[must_use]
    pub fn disposition(&self) -> Option<TerminalDisposition> {
        if self.entries.iter().all(|entry| entry.record.is_none()) {
            return None;
        }
        Some(
            self.entries
                .iter()
                .filter_map(ExchangeStatusEntry::supervisor_disposition)
                .max()
                .unwrap_or(TerminalDisposition::Clean),
        )
    }
}

/// Decode every `exchange_sync_status` row in one connection transaction.
///
/// # Errors
///
/// The underlying SQLite failure or a malformed count/flag column.
#[expect(clippy::too_many_lines)]
pub(crate) fn exchange_status_on(
    connection: &Connection,
) -> Result<BTreeMap<i64, ExchangeSyncStatus>, ReadError> {
    let mut statement = connection.prepare(
        "SELECT exchange_id, chain_id, name, active, \
                discovery_state_present, discovery_scanned_block, discovery_scanned_hash, \
                discovery_origin, discovery_from_genesis, discovery_scanned, \
                legacy_baseline_block, legacy_baseline_hash, legacy_baseline_source, \
                legacy_baseline_verification, legacy_baseline_invalidated, \
                legacy_adoption_required, resolved_by_resnapshot, \
                total_pools, pending_pools, missing_cursor_pools, snapshotting_pools, \
                catching_up_pools, ready_pools, resnapshot_required_pools, incomplete_pools, \
                liquidity_coverage_floor, snapshot_floor \
         FROM exchange_sync_status ORDER BY exchange_id",
    )?;
    let mut rows = statement.query([])?;
    let mut statuses = BTreeMap::new();
    while let Some(row) = rows.next()? {
        let exchange_id: i64 = row.get(0)?;
        let chain_id: i64 = row.get(1)?;
        let name: String = row.get(2)?;
        let active = row.get::<_, i64>(3)? != 0;
        let state_present = row.get::<_, i64>(4)? != 0;
        let scanned_block: Option<i64> = row.get(5)?;
        let scanned_hash: Option<String> = row.get(6)?;
        let origin: Option<String> = row.get(7)?;
        let from_genesis = row.get::<_, i64>(8)? != 0;
        let view_scanned = row.get::<_, i64>(9)? != 0;
        let scanned =
            view_scanned && scanned_block.is_some() && scanned_hash.is_some() && origin.is_some();
        let legacy_baseline_block: Option<i64> = row.get(10)?;
        let legacy_baseline_hash: Option<String> = row.get(11)?;
        let legacy_baseline_source: Option<String> = row.get(12)?;
        let legacy_baseline_verification: Option<String> = row.get(13)?;
        let legacy_baseline_invalidated_flag = row.get::<_, i64>(14)? != 0;
        let legacy_adoption_required_flag = row.get::<_, i64>(15)? != 0;
        let resolved_flag = row.get::<_, i64>(16)? != 0;
        let baseline_present = legacy_baseline_block.is_some() && legacy_baseline_hash.is_some();
        let legacy_baseline_invalidated = baseline_present
            && (legacy_baseline_invalidated_flag
                || legacy_baseline_verification.as_deref() == Some("mismatch"));
        let legacy_adoption_required = legacy_adoption_required_flag && !baseline_present;
        let valid_stored_baseline = baseline_present
            && !legacy_baseline_invalidated
            && legacy_baseline_verification.as_deref() == Some("verified");
        let resolved_by_resnapshot = resolved_flag;
        let state = if legacy_baseline_invalidated {
            DiscoveryState::LegacyBaselineInvalidated
        } else if legacy_adoption_required {
            DiscoveryState::LegacyAdoptionRequired
        } else if valid_stored_baseline {
            if scanned {
                DiscoveryState::BaselineScanned
            } else if from_genesis {
                DiscoveryState::ClaimBaseline
            } else {
                DiscoveryState::BaselineOnly
            }
        } else if resolved_by_resnapshot && !baseline_present {
            DiscoveryState::ResolvedByResnapshot
        } else if scanned {
            DiscoveryState::Scanned
        } else if state_present && from_genesis {
            DiscoveryState::ClaimOnly
        } else if state_present {
            DiscoveryState::FrontierUnavailable
        } else {
            DiscoveryState::NeverScanned
        };
        let lookback = crate::integer_column::integer_column(
            crate::discovery_coverage::family_discovery_lookback_blocks(&name),
        )
        .map_err(|error| ReadError::Db(DbError::IntegerColumn(error)))?;
        let baseline_covered = valid_stored_baseline
            && !legacy_adoption_required
            && !legacy_baseline_invalidated
            && legacy_baseline_block.is_some_and(|block| block > lookback)
            && scanned
            && legacy_baseline_block
                .zip(scanned_block)
                .is_some_and(|(block, scanned_through)| scanned_through >= block - lookback);
        let count = |index: usize, column: &str| -> Result<u64, ReadError> {
            let value: i64 = row.get(index)?;
            u64::try_from(value).map_err(|_| {
                ReadError::Db(DbError::Decode(format!(
                    "exchange {exchange_id} {column} count {value} is negative"
                )))
            })
        };
        let liquidity = LiquidityStatus {
            total_pools: count(17, "total_pools")?,
            pending_pools: count(18, "pending_pools")?,
            missing_cursor_pools: count(19, "missing_cursor_pools")?,
            snapshotting_pools: count(20, "snapshotting_pools")?,
            catching_up_pools: count(21, "catching_up_pools")?,
            ready_pools: count(22, "ready_pools")?,
            resnapshot_required_pools: count(23, "resnapshot_required_pools")?,
            incomplete_pools: count(24, "incomplete_pools")?,
            liquidity_coverage_floor: row.get(25)?,
            snapshot_floor: row.get(26)?,
        };
        statuses.insert(
            exchange_id,
            ExchangeSyncStatus {
                exchange_id,
                chain_id,
                name,
                active,
                discovery: DiscoveryStatus {
                    state,
                    state_present,
                    from_genesis,
                    scanned,
                    scanned_block: if scanned { scanned_block } else { None },
                    scanned_hash: if scanned { scanned_hash } else { None },
                    origin: if scanned { origin } else { None },
                    legacy_baseline_block,
                    legacy_baseline_hash,
                    legacy_baseline_source,
                    legacy_baseline_verification,
                    legacy_baseline_invalidated,
                    legacy_adoption_required,
                    resolved_by_resnapshot,
                    baseline_covered,
                },
                liquidity,
            },
        );
    }
    Ok(statuses)
}

/// Read the probe-backed pool status for one chain at `now_ms`.
///
/// Uses the `read_updater_status` spine (one query transaction plus live fence
/// probes) and filters pool-exchange projections to `chain_id` and, when
/// supplied, `name`. Orphan registry entries are included by parsed projection
/// key when they match the chain; a name filter only matches configured
/// exchanges. Pool-exchange and Aave projects already judged by the spine use
/// `RunRecord::health(probe, None, now_ms)`: this read takes no chain
/// observation, so lag is unmeasurable and health is `Unknown` rather than
/// `Live`.
///
/// # Errors
///
/// As `read_updater_status`.
pub fn read_exchange_status(
    database: &Path,
    chain_id: i64,
    name: Option<&str>,
    now_ms: i64,
) -> Result<ExchangeStatusSnapshot, ReadError> {
    let snapshot = read_updater_status(database, now_ms)?;
    let mut entries = Vec::new();
    for status in snapshot.entries() {
        let ProjectionFamily::PoolExchange {
            chain_id: entry_chain,
            exchange_id,
        } = status.family()
        else {
            continue;
        };
        if entry_chain != chain_id {
            continue;
        }
        let configured_name = status
            .registration()
            .map(|registration| registration.name().to_string());
        if let Some(filter) = name {
            if configured_name.as_deref() != Some(filter) {
                continue;
            }
        }
        let orphan = status.registration().is_none();
        entries.push(ExchangeStatusEntry {
            projection_key: status.key(),
            chain_id: entry_chain,
            exchange_id,
            orphan,
            name: configured_name,
            active: status
                .registration()
                .map(super::updater_status::Registration::active),
            exchange_sync: status.exchange_sync().cloned(),
            record: status.record().cloned(),
            fence: status.fence(),
            health: status.health(),
            heartbeat_age_ms: status.heartbeat_age_ms(),
        });
    }
    entries.sort_by(|left, right| {
        (left.exchange_id, left.projection_key.as_str())
            .cmp(&(right.exchange_id, right.projection_key.as_str()))
    });
    Ok(ExchangeStatusSnapshot::new(entries, snapshot.taken_at_ms()))
}
