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
    /// Every classification, in the plan's order.
    pub const ALL: &'static [Self] = &[
        Self::Scanned,
        Self::ClaimOnly,
        Self::FrontierUnavailable,
        Self::NeverScanned,
    ];

    /// The wire spelling used by CLI JSON and documentation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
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
}

impl DiscoveryStatus {
    /// The text rendering of the discovery group (without the group prefix).
    #[must_use]
    pub fn text(&self) -> String {
        match self.state {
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
pub(crate) fn exchange_status_on(
    connection: &Connection,
) -> Result<BTreeMap<i64, ExchangeSyncStatus>, ReadError> {
    let mut statement = connection.prepare(
        "SELECT exchange_id, chain_id, name, active,                 discovery_state_present, discovery_scanned_block, discovery_scanned_hash,                 discovery_origin, discovery_from_genesis, discovery_scanned,                 total_pools, pending_pools, missing_cursor_pools, snapshotting_pools,                 catching_up_pools, ready_pools, resnapshot_required_pools, incomplete_pools,                 liquidity_coverage_floor, snapshot_floor          FROM exchange_sync_status ORDER BY exchange_id",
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
        let state = if scanned {
            DiscoveryState::Scanned
        } else if state_present && from_genesis {
            DiscoveryState::ClaimOnly
        } else if state_present {
            DiscoveryState::FrontierUnavailable
        } else {
            DiscoveryState::NeverScanned
        };
        let count = |index: usize, column: &str| -> Result<u64, ReadError> {
            let value: i64 = row.get(index)?;
            u64::try_from(value).map_err(|_| {
                ReadError::Db(DbError::Decode(format!(
                    "exchange {exchange_id} {column} count {value} is negative"
                )))
            })
        };
        let liquidity = LiquidityStatus {
            total_pools: count(10, "total_pools")?,
            pending_pools: count(11, "pending_pools")?,
            missing_cursor_pools: count(12, "missing_cursor_pools")?,
            snapshotting_pools: count(13, "snapshotting_pools")?,
            catching_up_pools: count(14, "catching_up_pools")?,
            ready_pools: count(15, "ready_pools")?,
            resnapshot_required_pools: count(16, "resnapshot_required_pools")?,
            incomplete_pools: count(17, "incomplete_pools")?,
            liquidity_coverage_floor: row.get(18)?,
            snapshot_floor: row.get(19)?,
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
/// `RunRecord::health(probe, None, now_ms)`, never cursor lag.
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
                .map(|registration| registration.active()),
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
