//! Legacy adoption evidence readers and admission policy (ADR-119 W1-W10).

use std::collections::{HashMap, HashSet};
use std::path::Path;

use alloy::primitives::B256;
use degenbot_db::discovery_coverage::{
    family_discovery_lookback_blocks, CanonicalVerification, LegacyBaselineSource,
    LegacySubjectKind,
};
use degenbot_db::sync::pool_sync::PoolSyncState;
use degenbot_db::sync::pool_sync_migration::{
    AdoptionCursor, AdoptionExchange, AdoptionFamily, AdoptionSnapshot, ResolutionPreview,
    StagedLegacyEvidence,
};
use rusqlite::{Connection, OpenFlags};

/// The exact report command spelling.
pub const COMMAND: &str = "pool adopt-legacy";
/// The adoption mode spelling.
pub const MODE_ADOPT: &str = "adopt";
/// The recovery mode spelling.
pub const MODE_RESOLUTION: &str = "resnapshot_unresolved";

/// One refusal entry (whole-run or per-subject).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub subject: Option<String>,
    pub class: &'static str,
    pub reason: String,
    pub scope: &'static str,
}

impl Refusal {
    #[must_use]
    pub fn whole_run(class: &'static str, reason: String) -> Self {
        Self {
            subject: None,
            class,
            reason,
            scope: "whole_run",
        }
    }

    #[must_use]
    pub fn subject(subject: String, class: &'static str, reason: String) -> Self {
        Self {
            subject: Some(subject),
            class,
            reason,
            scope: "subject",
        }
    }
}

/// The baseline outcome portion of the report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaselineOutcome {
    pub block: u64,
    pub hash: B256,
    pub source: LegacyBaselineSource,
    pub already_present: bool,
}

/// The resolution outcome portion of the report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolutionOutcome {
    pub preserved_count: i64,
    pub reset_count: i64,
    pub cleared_staged_evidence: bool,
    pub cleared_baseline: bool,
}

/// The complete deterministic adoption/recovery report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdoptionReport {
    pub mode: &'static str,
    pub dry_run: bool,
    pub chain_id: i64,
    pub exchange_id: Option<i64>,
    pub name: String,
    pub evidence_source: Option<LegacyBaselineSource>,
    pub marker_block: Option<u64>,
    pub marker_hash: Option<String>,
    pub canonical_verification: Option<CanonicalVerification>,
    pub adoptable_count: u64,
    pub pending_count: u64,
    pub resnapshot_required_count: u64,
    pub refusals: Vec<Refusal>,
    pub baseline: Option<BaselineOutcome>,
    pub resolution: Option<ResolutionOutcome>,
}

impl AdoptionReport {
    /// The single whole-run refusal entry, when present.
    #[must_use]
    pub fn whole_run_refusal(&self) -> Option<&Refusal> {
        self.refusals
            .iter()
            .find(|refusal| refusal.scope == "whole_run")
    }
}

/// The write sets an admitted adoption plan applies in one transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdoptionWritePlan {
    pub already_present: bool,
    pub baseline_block: u64,
    pub baseline_hash: B256,
    pub source: LegacyBaselineSource,
    pub new_membership: Vec<(LegacySubjectKind, i64)>,
    pub insert_cursors: Vec<(LegacySubjectKind, i64)>,
    pub reseed_cursors: Vec<(LegacySubjectKind, i64)>,
    pub evidence_behind_live: Vec<(LegacySubjectKind, i64)>,
}

/// The policy's decision: the report plus the atomic write plan when appliable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdoptionDecision {
    pub report: AdoptionReport,
    pub plan: Option<AdoptionWritePlan>,
}

/// The selected evidence class's marker read, before local validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EvidenceMarkerRead {
    Absent {
        source: LegacyBaselineSource,
        reason: String,
    },
    Conflict {
        source: LegacyBaselineSource,
        reason: String,
        marker_block: Option<u64>,
        marker_hash: Option<String>,
    },
    Present {
        source: LegacyBaselineSource,
        block: Option<u64>,
        hash: Option<String>,
        cursor_origin: Option<String>,
    },
}

/// The result of reading a pre-v24 legacy backup's exchange marker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackupMarkerLookup {
    Absent {
        reason: String,
    },
    Conflict {
        reason: String,
        marker_block: Option<u64>,
        marker_hash: Option<String>,
    },
    Present {
        exchange_id: i64,
        chain_id: i64,
        name: String,
        marker_block: Option<u64>,
        marker_hash: Option<String>,
        cursor_origin: Option<String>,
        old_cursor_states: Vec<String>,
    },
}

/// The validated marker state before/after local hash checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarkerValidation {
    pub source: LegacyBaselineSource,
    pub marker_block: Option<u64>,
    pub marker_hash: Option<String>,
    pub canonical_verification: Option<CanonicalVerification>,
    pub refusal: Option<Refusal>,
    pub verified: Option<(u64, B256)>,
    pub cursor_origin: Option<String>,
}

/// The outcome counts for a recovery report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolutionReportCounts {
    pub preserved_count: i64,
    pub reset_count: i64,
    pub cleared_staged_evidence: bool,
    pub cleared_baseline: bool,
    pub pending_count: u64,
    pub resnapshot_required_count: u64,
}

impl From<ResolutionPreview> for ResolutionReportCounts {
    fn from(preview: ResolutionPreview) -> Self {
        Self {
            preserved_count: preview.preserved_count,
            reset_count: preview.reset_count,
            cleared_staged_evidence: preview.cleared_staged_evidence,
            cleared_baseline: preview.cleared_baseline,
            pending_count: preview.pending_count,
            resnapshot_required_count: preview.resnapshot_required_count,
        }
    }
}

fn kind_index(kind: LegacySubjectKind) -> u8 {
    match kind {
        LegacySubjectKind::Pool => 0,
        LegacySubjectKind::ManagedPool => 1,
    }
}

fn subject_key(kind: LegacySubjectKind, id: i64) -> (u8, i64) {
    (kind_index(kind), id)
}

fn key_set(entries: &[(LegacySubjectKind, i64)]) -> HashSet<(u8, i64)> {
    entries
        .iter()
        .map(|(kind, id)| subject_key(*kind, *id))
        .collect()
}

/// The current pending and resnapshot_required counts over registered subjects.
#[must_use]
pub fn current_state_counts(snapshot: &AdoptionSnapshot) -> (u64, u64) {
    let cursor_map: HashMap<(u8, i64), &AdoptionCursor> = snapshot
        .cursors
        .iter()
        .map(|cursor| (subject_key(cursor.kind, cursor.id), cursor))
        .collect();
    let mut pending = 0_u64;
    let mut resnapshot = 0_u64;
    for subject in &snapshot.subjects {
        let state = cursor_map
            .get(&subject_key(subject.kind, subject.id))
            .map_or(PoolSyncState::Pending, |cursor| cursor.state);
        match state {
            PoolSyncState::Pending => pending += 1,
            PoolSyncState::ResnapshotRequired => resnapshot += 1,
            _ => {}
        }
    }
    (pending, resnapshot)
}

/// Build a whole-run refusal report with the unchanged current counts.
#[expect(
    clippy::too_many_arguments,
    reason = "explicit report inputs keep the refusal report deterministic"
)]
#[must_use]
pub fn whole_run_report(
    snapshot: Option<&AdoptionSnapshot>,
    dry_run: bool,
    chain_id: i64,
    name: &str,
    source: LegacyBaselineSource,
    marker_block: Option<u64>,
    marker_hash: Option<String>,
    verification: Option<CanonicalVerification>,
    refusal: Refusal,
) -> AdoptionReport {
    let (pending, resnapshot) = snapshot.map_or((0, 0), current_state_counts);
    AdoptionReport {
        mode: MODE_ADOPT,
        dry_run,
        chain_id,
        exchange_id: snapshot.map(|s| s.exchange.id),
        name: name.to_string(),
        evidence_source: Some(source),
        marker_block,
        marker_hash,
        canonical_verification: verification,
        adoptable_count: 0,
        pending_count: pending,
        resnapshot_required_count: resnapshot,
        refusals: vec![refusal],
        baseline: None,
        resolution: None,
    }
}

/// Build a recovery-mode report from the computed post-resolution counts.
#[must_use]
pub fn resolution_report(
    dry_run: bool,
    chain_id: i64,
    exchange_id: i64,
    name: String,
    counts: ResolutionReportCounts,
) -> AdoptionReport {
    AdoptionReport {
        mode: MODE_RESOLUTION,
        dry_run,
        chain_id,
        exchange_id: Some(exchange_id),
        name,
        evidence_source: None,
        marker_block: None,
        marker_hash: None,
        canonical_verification: None,
        adoptable_count: 0,
        pending_count: counts.pending_count,
        resnapshot_required_count: counts.resnapshot_required_count,
        refusals: Vec::new(),
        baseline: None,
        resolution: Some(ResolutionOutcome {
            preserved_count: counts.preserved_count,
            reset_count: counts.reset_count,
            cleared_staged_evidence: counts.cleared_staged_evidence,
            cleared_baseline: counts.cleared_baseline,
        }),
    }
}

/// Build the recovery-mode whole-run refusal when the exchange carries no
/// legacy adoption state at all (ADR-119 W4/W10).
#[expect(
    clippy::too_many_arguments,
    reason = "explicit report inputs keep the refusal report deterministic"
)]
#[must_use]
pub fn resolution_no_evidence_report(
    dry_run: bool,
    chain_id: i64,
    exchange_id: i64,
    name: String,
    pending_count: u64,
    resnapshot_required_count: u64,
    reason: String,
) -> AdoptionReport {
    AdoptionReport {
        mode: MODE_RESOLUTION,
        dry_run,
        chain_id,
        exchange_id: Some(exchange_id),
        name,
        evidence_source: None,
        marker_block: None,
        marker_hash: None,
        canonical_verification: None,
        adoptable_count: 0,
        pending_count,
        resnapshot_required_count,
        refusals: vec![Refusal::whole_run("no_legacy_evidence", reason)],
        baseline: None,
        resolution: None,
    }
}

fn parse_marker_hash(text: &str) -> Option<B256> {
    let body = text.strip_prefix("0x")?;
    if body.len() != 64 || !body.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    text.parse::<B256>().ok()
}

/// Validate a selected evidence marker locally, before any RPC call.
#[must_use]
pub fn validate_marker(evidence: EvidenceMarkerRead) -> MarkerValidation {
    match evidence {
        EvidenceMarkerRead::Absent { source, reason } => MarkerValidation {
            source,
            marker_block: None,
            marker_hash: None,
            canonical_verification: None,
            refusal: Some(Refusal::whole_run("no_legacy_evidence", reason)),
            verified: None,
            cursor_origin: None,
        },
        EvidenceMarkerRead::Conflict {
            source,
            reason,
            marker_block,
            marker_hash,
        } => MarkerValidation {
            source,
            marker_block,
            marker_hash,
            canonical_verification: None,
            refusal: Some(Refusal::whole_run("exchange_evidence_conflict", reason)),
            verified: None,
            cursor_origin: None,
        },
        EvidenceMarkerRead::Present {
            source,
            block,
            hash,
            cursor_origin,
        } => {
            let Some(hash_text) = hash else {
                return MarkerValidation {
                    source,
                    marker_block: block,
                    marker_hash: None,
                    canonical_verification: Some(CanonicalVerification::MissingHash),
                    refusal: Some(Refusal::whole_run(
                        "missing_marker_hash",
                        "marker evidence carries no hash; a verified marker hash is required"
                            .to_string(),
                    )),
                    verified: None,
                    cursor_origin,
                };
            };
            let Some(parsed) = parse_marker_hash(&hash_text) else {
                return MarkerValidation {
                    source,
                    marker_block: block,
                    marker_hash: Some(hash_text.clone()),
                    canonical_verification: Some(CanonicalVerification::MalformedHash),
                    refusal: Some(Refusal::whole_run(
                        "malformed_marker_hash",
                        format!(
                            "marker hash {hash_text:?} is not 0x followed by 64 hex characters"
                        ),
                    )),
                    verified: None,
                    cursor_origin,
                };
            };
            let Some(block) = block else {
                return MarkerValidation {
                    source,
                    marker_block: None,
                    marker_hash: Some(parsed.to_string()),
                    canonical_verification: None,
                    refusal: Some(Refusal::whole_run(
                        "exchange_evidence_conflict",
                        format!("marker hash {hash_text} has no marker block; the marker cannot be verified"),
                    )),
                    verified: None,
                    cursor_origin,
                };
            };
            MarkerValidation {
                source,
                marker_block: Some(block),
                marker_hash: Some(parsed.to_string()),
                canonical_verification: None,
                refusal: None,
                verified: Some((block, parsed)),
                cursor_origin,
            }
        }
    }
}

/// A canonical-hash verification refusal for a non-verified result.
#[must_use]
pub fn canonical_refusal(verification: CanonicalVerification, detail: &str) -> Option<Refusal> {
    match verification {
        CanonicalVerification::Verified => None,
        CanonicalVerification::MissingHash => Some(Refusal::whole_run(
            "missing_marker_hash",
            "marker evidence carries no hash; a verified marker hash is required".to_string(),
        )),
        CanonicalVerification::MalformedHash => Some(Refusal::whole_run(
            "malformed_marker_hash",
            "marker hash is not 0x followed by 64 hex characters".to_string(),
        )),
        CanonicalVerification::WrongChain => {
            Some(Refusal::whole_run("wrong_chain_rpc", detail.to_string()))
        }
        CanonicalVerification::Unavailable => Some(Refusal::whole_run(
            "canonical_unavailable",
            detail.to_string(),
        )),
        CanonicalVerification::Mismatch => {
            Some(Refusal::whole_run("canonical_mismatch", detail.to_string()))
        }
    }
}

/// The lookback refusal when the marker block would force a block-0 scan.
#[must_use]
pub fn lookback_refusal(exchange_name: &str, marker_block: u64) -> Option<Refusal> {
    let lookback = family_discovery_lookback_blocks(exchange_name);
    if marker_block <= lookback {
        Some(Refusal::whole_run(
            "anchor_within_lookback",
            format!(
                "marker block {marker_block} is at or below the family discovery lookback {lookback}; the forward scan floor would be <= 0"
            ),
        ))
    } else {
        None
    }
}

/// The staged v25 marker read as local evidence.
#[must_use]
pub fn marker_from_staged(
    exchange: &AdoptionExchange,
    row: Option<&StagedLegacyEvidence>,
) -> EvidenceMarkerRead {
    let Some(row) = row else {
        return EvidenceMarkerRead::Absent {
            source: LegacyBaselineSource::V25Staging,
            reason: format!(
                "no v25 staged legacy evidence for exchange {} ({}) on chain {}",
                exchange.id, exchange.name, exchange.chain_id
            ),
        };
    };
    let block = match row.marker_block {
        None => None,
        Some(block) => match u64::try_from(block) {
            Ok(block) => Some(block),
            Err(_) => {
                return EvidenceMarkerRead::Conflict {
                    source: LegacyBaselineSource::V25Staging,
                    reason: format!("staged marker block {block} is negative"),
                    marker_block: None,
                    marker_hash: row.marker_hash.clone(),
                };
            }
        },
    };
    EvidenceMarkerRead::Present {
        source: LegacyBaselineSource::V25Staging,
        block,
        hash: row.marker_hash.clone(),
        cursor_origin: row.cursor_origin.clone(),
    }
}

/// The backup marker lookup mapped to local evidence against the main exchange.
#[must_use]
pub fn marker_from_backup(
    exchange: &AdoptionExchange,
    lookup: &BackupMarkerLookup,
) -> EvidenceMarkerRead {
    match lookup {
        BackupMarkerLookup::Absent { reason } => EvidenceMarkerRead::Absent {
            source: LegacyBaselineSource::LegacyBackup,
            reason: reason.clone(),
        },
        BackupMarkerLookup::Conflict {
            reason,
            marker_block,
            marker_hash,
        } => EvidenceMarkerRead::Conflict {
            source: LegacyBaselineSource::LegacyBackup,
            reason: reason.clone(),
            marker_block: *marker_block,
            marker_hash: marker_hash.clone(),
        },
        BackupMarkerLookup::Present {
            exchange_id,
            chain_id,
            name,
            marker_block,
            marker_hash,
            cursor_origin,
            ..
        } => {
            if *chain_id != exchange.chain_id || name != &exchange.name {
                return EvidenceMarkerRead::Conflict {
                    source: LegacyBaselineSource::LegacyBackup,
                    reason: format!(
                        "legacy backup marker belongs to chain {chain_id} exchange {name:?}, not chain {} exchange {:?}",
                        exchange.chain_id, exchange.name
                    ),
                    marker_block: *marker_block,
                    marker_hash: marker_hash.clone(),
                };
            }
            if *exchange_id != exchange.id {
                return EvidenceMarkerRead::Conflict {
                    source: LegacyBaselineSource::LegacyBackup,
                    reason: format!(
                        "legacy backup marker belongs to exchange id {exchange_id}, not main exchange {}",
                        exchange.id
                    ),
                    marker_block: *marker_block,
                    marker_hash: marker_hash.clone(),
                };
            }
            EvidenceMarkerRead::Present {
                source: LegacyBaselineSource::LegacyBackup,
                block: *marker_block,
                hash: marker_hash.clone(),
                cursor_origin: cursor_origin.clone(),
            }
        }
    }
}

/// The operator-attested marker as local evidence.
#[must_use]
pub fn marker_from_operator(block: u64, hash: &str) -> EvidenceMarkerRead {
    EvidenceMarkerRead::Present {
        source: LegacyBaselineSource::OperatorAttestation,
        block: Some(block),
        hash: Some(hash.to_string()),
        cursor_origin: None,
    }
}

/// Read a pre-v24 legacy backup's exchange marker read-only. Never modifies the
/// backup.
#[must_use]
pub fn read_legacy_backup(path: &Path, chain_id: i64, name: &str) -> BackupMarkerLookup {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY
        | OpenFlags::SQLITE_OPEN_URI
        | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = match Connection::open_with_flags(path, flags) {
        Ok(conn) => conn,
        Err(error) => {
            return BackupMarkerLookup::Absent {
                reason: format!(
                    "legacy backup {} could not be opened read-only: {error}",
                    path.display()
                ),
            };
        }
    };
    if let Err(error) = conn.execute_batch("PRAGMA query_only = ON;") {
        return BackupMarkerLookup::Absent {
            reason: format!(
                "legacy backup {} could not be put in query_only mode: {error}",
                path.display()
            ),
        };
    }
    let has_exchanges: bool = conn
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'exchanges')",
            [],
            |row| row.get::<_, i64>(0),
        )
        .map_or(0, |v| v)
        != 0;
    if !has_exchanges {
        return BackupMarkerLookup::Absent {
            reason: format!("legacy backup {} has no exchanges table", path.display()),
        };
    }
    let columns: Vec<String> = match conn.prepare("PRAGMA table_info(exchanges)") {
        Ok(mut statement) => statement
            .query_map([], |row| row.get::<_, String>(1))
            .map_err(|error| error.to_string())
            .and_then(|rows| {
                rows.collect::<Result<Vec<_>, _>>()
                    .map_err(|error| error.to_string())
            })
            .unwrap_or_default(),
        Err(_) => Vec::new(),
    };
    let has_column = |column: &str| columns.iter().any(|c| c == column);
    if !has_column("last_update_block") || !has_column("last_update_block_hash") {
        return BackupMarkerLookup::Absent {
            reason: format!(
                "legacy backup {} has no legacy exchange marker columns (schema-21 required)",
                path.display()
            ),
        };
    }
    let origin_expr = if has_column("cursor_origin") {
        "cursor_origin"
    } else {
        "NULL"
    };
    let sql = format!(
        "SELECT id, chain_id, name, last_update_block, last_update_block_hash, {origin_expr} \
         FROM exchanges WHERE name = ?1 ORDER BY id"
    );
    let rows: Vec<(
        i64,
        i64,
        String,
        Option<i64>,
        Option<String>,
        Option<String>,
    )> = match conn.prepare(&sql).ok().and_then(|mut statement| {
        statement
            .query_map(rusqlite::params![name], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            })
            .ok()
            .map(|rows| rows.filter_map(Result::ok).collect())
    }) {
        Some(rows) => rows,
        None => Vec::new(),
    };
    if rows.is_empty() {
        return BackupMarkerLookup::Absent {
            reason: format!(
                "legacy backup {} has no exchange named {name:?}",
                path.display()
            ),
        };
    }
    let same_chain: Vec<_> = rows.iter().filter(|row| row.1 == chain_id).collect();
    if same_chain.len() > 1 {
        return BackupMarkerLookup::Conflict {
            reason: format!(
                "legacy backup {} holds {} exchange rows named {name:?} on chain {chain_id}",
                path.display(),
                same_chain.len()
            ),
            marker_block: None,
            marker_hash: None,
        };
    }
    let Some(row) = same_chain.first().copied().or_else(|| rows.first()) else {
        return BackupMarkerLookup::Absent {
            reason: format!(
                "legacy backup {} has no exchange named {name:?}",
                path.display()
            ),
        };
    };
    let marker_block = match row.3 {
        None => None,
        Some(block) => match u64::try_from(block) {
            Ok(block) => Some(block),
            Err(_) => {
                return BackupMarkerLookup::Conflict {
                    reason: format!(
                        "legacy backup exchange marker block {block} for {name:?} is negative"
                    ),
                    marker_block: None,
                    marker_hash: row.4.clone(),
                };
            }
        },
    };
    let mut old_cursor_states = Vec::new();
    let has_cursors: bool = conn
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'pool_sync_cursors')",
            [],
            |row| row.get::<_, i64>(0),
        )
        .map_or(0, |v| v)
        != 0;
    if has_cursors {
        if let Ok(mut statement) =
            conn.prepare("SELECT state FROM pool_sync_cursors WHERE exchange_id = ?1 ORDER BY subject_kind, subject_id")
        {
            if let Ok(rows) = statement.query_map(rusqlite::params![row.0], |r| r.get::<_, String>(0)) {
                old_cursor_states = rows.filter_map(Result::ok).collect();
            }
        }
    }
    BackupMarkerLookup::Present {
        exchange_id: row.0,
        chain_id: row.1,
        name: row.2.clone(),
        marker_block,
        marker_hash: row.4.clone(),
        cursor_origin: row.5.clone(),
        old_cursor_states,
    }
}

/// Verify the marker's canonical hash through the bound RPC provider.
///
/// The provider is built and bound BEFORE the writer fence or any SQLite
/// transaction (ADR-119 W2 / ADR-112).
pub async fn verify_marker_canonical(
    provider: &degenbot_rpc::provider::AlloyProvider,
    expected_chain_id: i64,
    marker_block: u64,
    marker_hash: B256,
) -> (CanonicalVerification, String) {
    let actual_chain = match provider.get_chain_id().await {
        Ok(chain) => chain,
        Err(error) => {
            return (
                CanonicalVerification::Unavailable,
                format!("chain id lookup failed: {error}"),
            );
        }
    };
    let expected = u64::try_from(expected_chain_id).unwrap_or(u64::MAX);
    if actual_chain != expected {
        return (
            CanonicalVerification::WrongChain,
            format!(
                "RPC endpoint serves chain {actual_chain}, exchange requires chain {expected_chain_id}"
            ),
        );
    }
    match provider.get_block_hash_at(marker_block).await {
        Err(error) => (
            CanonicalVerification::Unavailable,
            format!("canonical block lookup at {marker_block} failed: {error}"),
        ),
        Ok(None) => (
            CanonicalVerification::Unavailable,
            format!("no canonical block response at block {marker_block}"),
        ),
        Ok(Some(canonical)) if canonical != marker_hash => (
            CanonicalVerification::Mismatch,
            format!(
                "canonical hash at block {marker_block} is {canonical}, marker hash is {marker_hash}"
            ),
        ),
        Ok(Some(_)) => (
            CanonicalVerification::Verified,
            format!("canonical hash at block {marker_block} matched the marker hash"),
        ),
    }
}

fn coordinate_mismatch(hash: &str, marker_hash: B256) -> bool {
    hash.parse::<B256>()
        .map_or(true, |parsed| parsed != marker_hash)
}

fn cursor_coordinates_text(cursor: &AdoptionCursor) -> String {
    let format_coord = |coord: &Option<(u64, String)>| match coord {
        Some((block, hash)) => format!("{block} {hash}"),
        None => "none".to_string(),
    };
    format!(
        "snapshot {}, synced_through {}",
        format_coord(&cursor.snapshot),
        format_coord(&cursor.synced_through)
    )
}

/// Admission classification and the atomic write plan for a verified marker
/// (ADR-119 W3/W4/W6).
#[expect(
    clippy::too_many_lines,
    reason = "the single admission precedence table is clearest as one match"
)]
#[must_use]
pub fn decide_admission(
    snapshot: &AdoptionSnapshot,
    dry_run: bool,
    marker_block: u64,
    marker_hash: B256,
    marker_hash_text: String,
    source: LegacyBaselineSource,
    verification: CanonicalVerification,
) -> AdoptionDecision {
    let cursor_map: HashMap<(u8, i64), &AdoptionCursor> = snapshot
        .cursors
        .iter()
        .map(|cursor| (subject_key(cursor.kind, cursor.id), cursor))
        .collect();
    let member_set: HashSet<(u8, i64)> = snapshot
        .baseline_subjects
        .iter()
        .map(|(kind, id)| subject_key(*kind, *id))
        .collect();
    let (current_pending, current_resnapshot) = current_state_counts(snapshot);
    let existing_baseline = snapshot.adoption_state.baseline.as_ref();
    let mut already_present = false;
    let mut baseline_source_out = source;
    if let Some(baseline) = existing_baseline {
        if !baseline.is_valid_stored() {
            let refusal = Refusal::whole_run(
                "exchange_evidence_conflict",
                format!(
                    "exchange {} has a legacy baseline at block {} that is invalidated or not verified; run 'degenbot pool adopt-legacy --resnapshot-unresolved' first",
                    snapshot.exchange.id,
                    baseline.block()
                ),
            );
            return AdoptionDecision {
                report: whole_run_report(
                    Some(snapshot),
                    dry_run,
                    snapshot.exchange.chain_id,
                    &snapshot.exchange.name,
                    source,
                    Some(marker_block),
                    Some(marker_hash_text),
                    Some(verification),
                    refusal,
                ),
                plan: None,
            };
        }
        if baseline.block() != marker_block || baseline.hash() != marker_hash {
            let refusal = Refusal::whole_run(
                "exchange_evidence_conflict",
                format!(
                    "exchange {} has a valid legacy baseline at block {} ({}), not the selected marker at block {marker_block} ({marker_hash}); never silently replace or mix baselines; run 'degenbot pool adopt-legacy --resnapshot-unresolved' first",
                    snapshot.exchange.id,
                    baseline.block(),
                    baseline.hash()
                ),
            );
            return AdoptionDecision {
                report: whole_run_report(
                    Some(snapshot),
                    dry_run,
                    snapshot.exchange.chain_id,
                    &snapshot.exchange.name,
                    source,
                    Some(marker_block),
                    Some(marker_hash_text),
                    Some(verification),
                    refusal,
                ),
                plan: None,
            };
        }
        already_present = true;
        baseline_source_out = baseline.source();
    } else if let Some(evidence) = &snapshot.staged_evidence {
        if evidence.resolution_state == "adopted" {
            let refusal = Refusal::whole_run(
                "exchange_evidence_conflict",
                format!(
                    "exchange {} stages adopted legacy evidence but has no adopted baseline; the stored facts contradict each other",
                    snapshot.exchange.id
                ),
            );
            return AdoptionDecision {
                report: whole_run_report(
                    Some(snapshot),
                    dry_run,
                    snapshot.exchange.chain_id,
                    &snapshot.exchange.name,
                    source,
                    Some(marker_block),
                    Some(marker_hash_text),
                    Some(verification),
                    refusal,
                ),
                plan: None,
            };
        }
    }

    let mut refusals = Vec::new();
    let mut new_membership = Vec::new();
    let mut insert_cursors = Vec::new();
    let mut reseed_cursors = Vec::new();
    let mut evidence_behind_live = Vec::new();
    let mut adoptable_count = 0_u64;

    for subject in &snapshot.subjects {
        let key = subject_key(subject.kind, subject.id);
        if already_present && member_set.contains(&key) {
            adoptable_count += 1;
            continue;
        }
        if let Some(cursor) = cursor_map.get(&key) {
            let ahead = cursor
                .snapshot
                .iter()
                .chain(cursor.synced_through.iter())
                .any(|(block, _)| *block > marker_block);
            if ahead {
                refusals.push(Refusal::subject(
                    subject.identity.clone(),
                    "evidence_ahead",
                    format!(
                        "stored cursor is ahead of marker block {marker_block}: {}",
                        cursor_coordinates_text(cursor)
                    ),
                ));
                continue;
            }
            let behind = cursor
                .snapshot
                .iter()
                .chain(cursor.synced_through.iter())
                .any(|(block, hash)| {
                    *block < marker_block
                        || (*block == marker_block && coordinate_mismatch(hash, marker_hash))
                });
            if behind {
                if matches!(
                    cursor.state,
                    PoolSyncState::CatchingUp | PoolSyncState::Ready | PoolSyncState::Snapshotting
                ) {
                    evidence_behind_live.push((subject.kind, subject.id));
                }
                refusals.push(Refusal::subject(
                    subject.identity.clone(),
                    "evidence_behind",
                    format!(
                        "stored cursor is behind or mismatched with marker block {marker_block} ({}): {}",
                        marker_hash,
                        cursor_coordinates_text(cursor)
                    ),
                ));
                continue;
            }
        }
        match subject.family {
            AdoptionFamily::V2 => {
                refusals.push(Refusal::subject(
                    subject.identity.clone(),
                    "family_no_per_subject_stamp",
                    "V2 subject has no per-subject stamp or liquidity map".to_string(),
                ));
                continue;
            }
            AdoptionFamily::NoPerSubjectStamp => {
                refusals.push(Refusal::subject(
                    subject.identity.clone(),
                    "family_no_per_subject_stamp",
                    "family has no per-subject stamp or liquidity map".to_string(),
                ));
                continue;
            }
            AdoptionFamily::Unknown => {
                refusals.push(Refusal::subject(
                    subject.identity.clone(),
                    "ambiguous_family_state",
                    subject
                        .unreadable_reason
                        .clone()
                        .unwrap_or_else(|| "unknown family evidence".to_string()),
                ));
                continue;
            }
            AdoptionFamily::V3 | AdoptionFamily::V4 => {
                if let Some(reason) = &subject.unreadable_reason {
                    refusals.push(Refusal::subject(
                        subject.identity.clone(),
                        "ambiguous_family_state",
                        reason.clone(),
                    ));
                    continue;
                }
                match (subject.stamp_block, subject.stamp_log_index) {
                    (None, None) => {
                        if subject.map_rows > 0 {
                            refusals.push(Refusal::subject(
                                subject.identity.clone(),
                                "ambiguous_family_state",
                                format!(
                                    "family stamp is NULL while the liquidity map has {} row(s)",
                                    subject.map_rows
                                ),
                            ));
                        } else {
                            refusals.push(Refusal::subject(
                                subject.identity.clone(),
                                "null_stamp",
                                "family stamp is NULL and the liquidity map is empty".to_string(),
                            ));
                        }
                        continue;
                    }
                    (Some(block), Some(_log_index)) => {
                        let Ok(stamp_block) = u64::try_from(block) else {
                            refusals.push(Refusal::subject(
                                subject.identity.clone(),
                                "ambiguous_family_state",
                                format!("family stamp block {block} is negative"),
                            ));
                            continue;
                        };
                        if !subject.detail_present {
                            refusals.push(Refusal::subject(
                                subject.identity.clone(),
                                "ambiguous_family_state",
                                "family detail row is missing".to_string(),
                            ));
                            continue;
                        }
                        if stamp_block > marker_block {
                            refusals.push(Refusal::subject(
                                subject.identity.clone(),
                                "stamp_after_anchor",
                                format!(
                                    "family stamp block {stamp_block} is after marker block {marker_block}"
                                ),
                            ));
                            continue;
                        }
                    }
                    _ => {
                        refusals.push(Refusal::subject(
                            subject.identity.clone(),
                            "ambiguous_family_state",
                            "family stamp has a partial block/log-index pair".to_string(),
                        ));
                        continue;
                    }
                }
            }
        }
        new_membership.push((subject.kind, subject.id));
        adoptable_count += 1;
        match cursor_map.get(&key) {
            None => insert_cursors.push((subject.kind, subject.id)),
            Some(_) => reseed_cursors.push((subject.kind, subject.id)),
        }
    }
    refusals.sort_by(|a, b| a.subject.cmp(&b.subject));
    let zero_adoptable = !already_present && adoptable_count == 0;
    if zero_adoptable {
        let mut all_refusals = vec![Refusal::whole_run(
            "no_adoptable_subjects",
            "verified plan has no adoptable subjects; run 'degenbot pool adopt-legacy --resnapshot-unresolved'"
                .to_string(),
        )];
        all_refusals.extend(refusals);
        return AdoptionDecision {
            report: AdoptionReport {
                mode: MODE_ADOPT,
                dry_run,
                chain_id: snapshot.exchange.chain_id,
                exchange_id: Some(snapshot.exchange.id),
                name: snapshot.exchange.name.clone(),
                evidence_source: Some(source),
                marker_block: Some(marker_block),
                marker_hash: Some(marker_hash_text),
                canonical_verification: Some(verification),
                adoptable_count: 0,
                pending_count: current_pending,
                resnapshot_required_count: current_resnapshot,
                refusals: all_refusals,
                baseline: None,
                resolution: None,
            },
            plan: None,
        };
    }
    let insert_set = key_set(&insert_cursors);
    let reseed_set = key_set(&reseed_cursors);
    let behind_set = key_set(&evidence_behind_live);
    let mut pending_count = 0_u64;
    let mut resnapshot_required_count = 0_u64;
    for subject in &snapshot.subjects {
        let key = subject_key(subject.kind, subject.id);
        let state = if insert_set.contains(&key) || reseed_set.contains(&key) {
            PoolSyncState::CatchingUp
        } else if behind_set.contains(&key) {
            PoolSyncState::ResnapshotRequired
        } else {
            cursor_map
                .get(&key)
                .map_or(PoolSyncState::Pending, |cursor| cursor.state)
        };
        match state {
            PoolSyncState::Pending => pending_count += 1,
            PoolSyncState::ResnapshotRequired => resnapshot_required_count += 1,
            _ => {}
        }
    }
    let report = AdoptionReport {
        mode: MODE_ADOPT,
        dry_run,
        chain_id: snapshot.exchange.chain_id,
        exchange_id: Some(snapshot.exchange.id),
        name: snapshot.exchange.name.clone(),
        evidence_source: Some(source),
        marker_block: Some(marker_block),
        marker_hash: Some(marker_hash_text),
        canonical_verification: Some(verification),
        adoptable_count,
        pending_count,
        resnapshot_required_count,
        refusals,
        baseline: Some(BaselineOutcome {
            block: marker_block,
            hash: marker_hash,
            source: baseline_source_out,
            already_present,
        }),
        resolution: None,
    };
    let plan = AdoptionWritePlan {
        already_present,
        baseline_block: marker_block,
        baseline_hash: marker_hash,
        source,
        new_membership,
        insert_cursors,
        reseed_cursors,
        evidence_behind_live,
    };
    AdoptionDecision {
        report,
        plan: Some(plan),
    }
}
