//! The durable discovery-state store for one exchange: whether its scan ever
//! began at genesis and the frontier of the last verified scan.
//!
//! A row exists when the exchange has a verified scan frontier or a genesis
//! claim; an absent row means never scanned with no claim. The two fields are
//! independent: the frontier writer only moves the scanned triple, and the
//! claim writer only sets `covered_from_genesis`, so a crash between their
//! commits leaves the other dimension intact.
//!
//! Every read and write door is qualified by `(chain_id, exchange_id)` and
//! validates the exchange row in the same transaction. A wrong-chain or absent
//! exchange is the typed `DbError::MissingRow` refusal and writes nothing.

use alloy::primitives::B256;
use rusqlite::{params, Connection, OptionalExtension};

use crate::error::DbError;
use crate::sync::pool_sync::{BlockCoordinate, ScanFrontier, ScanFrontierOrigin};

/// The discovery-state classification shared by status readers and tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscoveryState {
    /// The exchange exists but has no discovery-state row yet.
    NeverScanned,
    /// The exchange claims genesis coverage and has no scanned frontier.
    ClaimOnly,
    /// A row exists with no claim and no scanned frontier.
    FrontierUnavailable,
    /// A verified scan frontier is stored; the claim may be true or false.
    Scanned {
        /// Whether the exchange also claims genesis coverage.
        covered_from_genesis: bool,
        /// The last verified scanned coordinate.
        coordinate: BlockCoordinate,
        /// The provenance of the frontier's verified interval.
        origin: ScanFrontierOrigin,
    },
}

impl DiscoveryState {
    /// The stable spelling status surfaces render.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::NeverScanned => "never_scanned",
            Self::ClaimOnly => "claim_only",
            Self::FrontierUnavailable => "frontier_unavailable",
            Self::Scanned { .. } => "scanned",
        }
    }

    /// Whether this state states the ADR-120 genesis-coverage claim.
    #[must_use]
    pub const fn covered_from_genesis(self) -> bool {
        match self {
            Self::ClaimOnly => true,
            Self::Scanned {
                covered_from_genesis,
                ..
            } => covered_from_genesis,
            Self::NeverScanned | Self::FrontierUnavailable => false,
        }
    }

    /// The stored scan frontier, when one exists.
    #[must_use]
    pub const fn frontier(self) -> Option<ScanFrontier> {
        match self {
            Self::Scanned {
                coordinate, origin, ..
            } => Some(ScanFrontier::new(coordinate, origin)),
            Self::NeverScanned | Self::ClaimOnly | Self::FrontierUnavailable => None,
        }
    }
}

struct StoredDiscovery {
    covered_from_genesis: bool,
    scanned_block: Option<i64>,
    scanned_hash: Option<String>,
    scanned_origin: Option<String>,
}

/// The discovery state of `exchange_id` on `chain_id`.
///
/// # Errors
///
/// `DbError::MissingRow` when the exchange row is absent or on another chain;
/// `DbError::Decode` when a stored scanned triple does not decode.
pub fn discovery_state_on_conn(
    conn: &Connection,
    chain_id: i64,
    exchange_id: i64,
) -> Result<DiscoveryState, DbError> {
    let Some(stored) = read_stored_on_conn(conn, chain_id, exchange_id)? else {
        return Ok(DiscoveryState::NeverScanned);
    };
    let claim = stored.covered_from_genesis;
    match (
        stored.scanned_block,
        stored.scanned_hash.as_deref(),
        stored.scanned_origin.as_deref(),
    ) {
        (None, None, None) if claim => Ok(DiscoveryState::ClaimOnly),
        (None, None, None) => Ok(DiscoveryState::FrontierUnavailable),
        (Some(block), Some(hash), Some(origin)) => {
            let block_number = u64::try_from(block).map_err(|_| {
                DbError::Decode(format!(
                    "discovery frontier block {block} for exchange {exchange_id} is not a block height"
                ))
            })?;
            let coordinate_hash = hash.parse::<B256>().map_err(|_| {
                DbError::Decode(format!(
                    "discovery frontier hash {hash:?} for exchange {exchange_id} is not a block hash"
                ))
            })?;
            let parsed_origin = ScanFrontierOrigin::parse(origin).ok_or_else(|| {
                DbError::Decode(format!(
                    "unknown discovery frontier origin {origin:?} for exchange {exchange_id}"
                ))
            })?;
            Ok(DiscoveryState::Scanned {
                covered_from_genesis: claim,
                coordinate: BlockCoordinate::new(block_number, coordinate_hash),
                origin: parsed_origin,
            })
        }
        _ => Err(DbError::Decode(format!(
            "exchange {exchange_id} discovery state stores a partial scanned triple"
        ))),
    }
}

#[expect(clippy::type_complexity)]
fn read_stored_on_conn(
    conn: &Connection,
    chain_id: i64,
    exchange_id: i64,
) -> Result<Option<StoredDiscovery>, DbError> {
    let row: Option<(Option<i64>, Option<i64>, Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT d.covered_from_genesis, d.scanned_block, d.scanned_hash, d.scanned_origin \
             FROM exchanges e \
             LEFT JOIN exchange_discovery_state d ON d.exchange_id = e.id \
             WHERE e.chain_id = ?1 AND e.id = ?2",
            params![chain_id, exchange_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?;
    let Some((claim, scanned_block, scanned_hash, scanned_origin)) = row else {
        return Err(DbError::MissingRow(format!(
            "exchanges id={exchange_id} chain={chain_id} (discovery state read)"
        )));
    };
    let Some(claim) = claim else {
        return Ok(None);
    };
    Ok(Some(StoredDiscovery {
        covered_from_genesis: claim == 1,
        scanned_block,
        scanned_hash,
        scanned_origin,
    }))
}

/// Read the verified scan frontier for `(chain_id, exchange_id)`, or `None`
/// when the exchange has no scanned triple yet.
///
/// # Errors
///
/// `DbError::MissingRow` for an absent or wrong-chain exchange; a decode
/// failure for a malformed stored triple.
pub fn read_frontier_on_conn(
    conn: &Connection,
    chain_id: i64,
    exchange_id: i64,
) -> Result<Option<ScanFrontier>, DbError> {
    Ok(discovery_state_on_conn(conn, chain_id, exchange_id)?.frontier())
}

/// Record that `exchange_id`'s discovery scan began at genesis. The claim
/// writer only touches `covered_from_genesis`, preserving any scanned triple.
///
/// # Errors
///
/// `DbError::MissingRow` when no row of `chain_id` carries `exchange_id`;
/// the write reaches no row and creates none.
pub fn mark_covered_on_conn(
    conn: &Connection,
    chain_id: i64,
    exchange_id: i64,
) -> Result<(), DbError> {
    let changed = conn.execute(
        "INSERT INTO exchange_discovery_state (exchange_id, covered_from_genesis) \
         SELECT e.id, 1 FROM exchanges e WHERE e.id = ?1 AND e.chain_id = ?2 \
         ON CONFLICT(exchange_id) DO UPDATE SET covered_from_genesis = 1",
        params![exchange_id, chain_id],
    )?;
    if changed == 0 {
        return Err(DbError::MissingRow(format!(
            "exchanges id={exchange_id} chain={chain_id} (discovery coverage record)"
        )));
    }
    Ok(())
}

/// Whether `exchange_id`'s discovery has ever begun at genesis.
///
/// # Errors
///
/// `DbError::MissingRow` when no row of `chain_id` carries `exchange_id`.
pub(crate) fn covers_genesis_on_conn(
    conn: &Connection,
    chain_id: i64,
    exchange_id: i64,
) -> Result<bool, DbError> {
    Ok(discovery_state_on_conn(conn, chain_id, exchange_id)?.covered_from_genesis())
}

/// Write the frontier triple only. An absent row is inserted with the schema
/// default `covered_from_genesis = 0`; a conflict update leaves any claim
/// intact.
///
/// # Errors
///
/// `DbError::MissingRow` when no row of `chain_id` carries `exchange_id`;
/// the guarded insert writes nothing.
pub fn write_frontier_on_conn(
    conn: &Connection,
    chain_id: i64,
    exchange_id: i64,
    frontier: ScanFrontier,
) -> Result<(), DbError> {
    let block = crate::integer_column::integer_column(frontier.coordinate().block_number())?;
    let hash = frontier.coordinate().block_hash().to_string();
    let origin = frontier.origin().as_str();
    let changed = conn.execute(
        "INSERT INTO exchange_discovery_state \
         (exchange_id, scanned_block, scanned_hash, scanned_origin) \
         SELECT e.id, ?3, ?4, ?5 FROM exchanges e WHERE e.id = ?1 AND e.chain_id = ?2 \
         ON CONFLICT(exchange_id) DO UPDATE SET \
           scanned_block = excluded.scanned_block, \
           scanned_hash = excluded.scanned_hash, \
           scanned_origin = excluded.scanned_origin",
        params![exchange_id, chain_id, block, hash, origin],
    )?;
    if changed == 0 {
        return Err(DbError::MissingRow(format!(
            "exchanges id={exchange_id} chain={chain_id} (discovery frontier record)"
        )));
    }
    Ok(())
}

/// The provenance source of a legacy adoption baseline (ADR-119 W1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LegacyBaselineSource {
    /// Staged v25 preservation evidence.
    V25Staging,
    /// A read-only pre-v24 backup marker.
    LegacyBackup,
    /// An explicit operator-attested marker.
    OperatorAttestation,
}

impl LegacyBaselineSource {
    /// The exact JSON spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::V25Staging => "v25_staging",
            Self::LegacyBackup => "legacy_backup",
            Self::OperatorAttestation => "operator_attestation",
        }
    }

    /// Parse the exact stored spelling.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "v25_staging" => Some(Self::V25Staging),
            "legacy_backup" => Some(Self::LegacyBackup),
            "operator_attestation" => Some(Self::OperatorAttestation),
            _ => None,
        }
    }
}

/// The six-value legacy baseline canonical verification result (ADR-119 W2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CanonicalVerification {
    /// The supplied marker hash equals the canonical hash at its block.
    Verified,
    /// The canonical hash differs from the supplied marker hash.
    Mismatch,
    /// The canonical block lookup was unavailable.
    Unavailable,
    /// No marker hash was supplied.
    MissingHash,
    /// The supplied marker hash is not 0x + 64 hex characters.
    MalformedHash,
    /// The RPC endpoint's chain id differs from the exchange chain.
    WrongChain,
}

impl CanonicalVerification {
    /// The exact JSON/stored spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Verified => "verified",
            Self::Mismatch => "mismatch",
            Self::Unavailable => "unavailable",
            Self::MissingHash => "missing_hash",
            Self::MalformedHash => "malformed_hash",
            Self::WrongChain => "wrong_chain",
        }
    }

    /// Parse the exact stored spelling.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "verified" => Some(Self::Verified),
            "mismatch" => Some(Self::Mismatch),
            "unavailable" => Some(Self::Unavailable),
            "missing_hash" => Some(Self::MissingHash),
            "malformed_hash" => Some(Self::MalformedHash),
            "wrong_chain" => Some(Self::WrongChain),
            _ => None,
        }
    }
}

/// The durable legacy adoption baseline for one exchange.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacyBaseline {
    block: u64,
    hash: B256,
    source: LegacyBaselineSource,
    verification: CanonicalVerification,
    invalidated: bool,
}

impl LegacyBaseline {
    /// Construct a durable baseline view (fixture/adoption tests and readers).
    #[must_use]
    pub const fn new(
        block: u64,
        hash: B256,
        source: LegacyBaselineSource,
        verification: CanonicalVerification,
        invalidated: bool,
    ) -> Self {
        Self {
            block,
            hash,
            source,
            verification,
            invalidated,
        }
    }

    /// The adopted marker block.
    #[must_use]
    pub const fn block(&self) -> u64 {
        self.block
    }

    /// The adopted marker hash.
    #[must_use]
    pub const fn hash(&self) -> B256 {
        self.hash
    }

    /// The provenance source.
    #[must_use]
    pub const fn source(&self) -> LegacyBaselineSource {
        self.source
    }

    /// The stored verification result (verified at creation; mismatch on
    /// durable invalidation).
    #[must_use]
    pub const fn verification(&self) -> CanonicalVerification {
        self.verification
    }

    /// Whether the baseline was durably invalidated.
    #[must_use]
    pub const fn invalidated(&self) -> bool {
        self.invalidated
    }

    /// Whether the stored baseline is verified and not durably invalidated.
    #[must_use]
    pub const fn is_valid_stored(&self) -> bool {
        !self.invalidated && matches!(self.verification, CanonicalVerification::Verified)
    }
}

/// The discovery lookback (blocks) of the V4 family adapter (ADR-119).
/// V2/V3 families enumerate candidates and have lookback 0.
pub const V4_DISCOVERY_LOOKBACK_BLOCKS: u64 = 5_000;

/// The family discovery lookback for a configured exchange, resolved through
/// the species manifest family (the same family vocabulary the coordinator
/// adapters project) rather than an exchange-name literal.
#[must_use]
pub fn family_discovery_lookback_blocks(exchange_name: &str) -> u64 {
    crate::species::manifest()
        .get(exchange_name)
        .map_or(0, |species| {
            if species.family == crate::species::Family::V4 {
                V4_DISCOVERY_LOOKBACK_BLOCKS
            } else {
                0
            }
        })
}

/// The durable legacy adoption/resolution state of one exchange.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LegacyAdoptionState {
    /// The stored baseline, when one exists (valid or invalidated).
    pub baseline: Option<LegacyBaseline>,
    /// Unadopted staged evidence / unresolved step-25 disposition exists and
    /// no baseline is present.
    pub adoption_required: bool,
    /// Unresolved staged evidence row exists for the exchange (regardless of
    /// baseline presence).
    pub staged_evidence: bool,
    /// A durable resnapshot resolution was recorded.
    pub resolved_by_resnapshot: bool,
}

impl LegacyAdoptionState {
    /// No legacy adoption state (fresh exchange).
    #[must_use]
    pub const fn none() -> Self {
        Self {
            baseline: None,
            adoption_required: false,
            staged_evidence: false,
            resolved_by_resnapshot: false,
        }
    }

    /// Whether a legacy baseline is present and durably invalidated.
    #[must_use]
    pub fn baseline_invalidated(&self) -> bool {
        self.baseline
            .as_ref()
            .is_some_and(LegacyBaseline::invalidated)
    }

    /// Whether the exchange must refuse coordination for unadopted staged
    /// evidence (not shadowed by an invalidated baseline, which outranks it).
    #[must_use]
    pub fn blocks_as_adoption_required(&self) -> bool {
        self.adoption_required && !self.baseline_invalidated()
    }
}

/// Read the durable legacy adoption/resolution state for (`chain_id`, `exchange_id`).
///
/// # Errors
///
/// `DbError::MissingRow` for an absent or wrong-chain exchange; `DbError::Decode`
/// for a malformed stored baseline.
#[expect(clippy::type_complexity)]
pub fn legacy_adoption_state_on_conn(
    conn: &Connection,
    chain_id: i64,
    exchange_id: i64,
) -> Result<LegacyAdoptionState, DbError> {
    let row: Option<(
        Option<i64>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<i64>,
        Option<i64>,
        i64,
    )> = conn
        .query_row(
            "SELECT d.legacy_adopted_block, d.legacy_adopted_hash, d.legacy_adopted_source, \
                    d.legacy_baseline_verification, d.legacy_baseline_invalidated, \
                    d.resolved_by_resnapshot, e.active \
             FROM exchanges e \
             LEFT JOIN exchange_discovery_state d ON d.exchange_id = e.id \
             WHERE e.chain_id = ?1 AND e.id = ?2",
            params![chain_id, exchange_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                ))
            },
        )
        .optional()?;
    let Some((block, hash, source, verification, invalidated, resolved, active)) = row else {
        return Err(DbError::MissingRow(format!(
            "exchanges id={exchange_id} chain={chain_id} (legacy adoption state read)"
        )));
    };
    let baseline = match (block, hash, source, verification) {
        (None, None, None, None) => None,
        (Some(block), Some(hash), Some(source), Some(verification)) => {
            let block = u64::try_from(block).map_err(|_| {
                DbError::Decode(format!(
                    "legacy baseline block {block} for exchange {exchange_id} is negative"
                ))
            })?;
            let hash = hash.parse::<B256>().map_err(|_| {
                DbError::Decode(format!(
                    "legacy baseline hash {hash:?} for exchange {exchange_id} is not a block hash"
                ))
            })?;
            let source = LegacyBaselineSource::parse(&source).ok_or_else(|| {
                DbError::Decode(format!(
                    "unknown legacy baseline source {source:?} for exchange {exchange_id}"
                ))
            })?;
            let verification = CanonicalVerification::parse(&verification).ok_or_else(|| {
                DbError::Decode(format!(
                    "unknown legacy baseline verification {verification:?} for exchange {exchange_id}"
                ))
            })?;
            Some(LegacyBaseline {
                block,
                hash,
                source,
                verification,
                invalidated: invalidated.unwrap_or(0) != 0
                    || matches!(verification, CanonicalVerification::Mismatch),
            })
        }
        _ => {
            return Err(DbError::Decode(format!(
                "exchange {exchange_id} stores a partial legacy adoption baseline"
            )));
        }
    };
    let staged_evidence: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM legacy_exchange_sync_evidence ev \
         WHERE ev.exchange_id = ?1 AND ev.resolution_state = 'unresolved')",
        params![exchange_id],
        |row| row.get::<_, i64>(0),
    )? != 0;
    let adoption_required = staged_evidence && baseline.is_none() && active != 0;
    Ok(LegacyAdoptionState {
        baseline,
        adoption_required,
        staged_evidence,
        resolved_by_resnapshot: resolved.unwrap_or(0) != 0,
    })
}

/// Durably mark the adopted legacy baseline of (`chain_id`, `exchange_id`)
/// invalidated after a canonical mismatch. Touches only the baseline
/// verification/invalidation fields; claim, frontier, and cursors are
/// unchanged.
///
/// # Errors
///
/// `DbError::MissingRow` for an absent/wrong-chain exchange or an exchange with
/// no adopted baseline.
pub fn mark_legacy_baseline_invalidated_on_conn(
    conn: &Connection,
    chain_id: i64,
    exchange_id: i64,
) -> Result<(), DbError> {
    let updated = conn.execute(
        "UPDATE exchange_discovery_state \
         SET legacy_baseline_invalidated = 1, legacy_baseline_verification = 'mismatch' \
         WHERE exchange_id = ?1 AND legacy_adopted_block IS NOT NULL \
           AND exchange_id IN (SELECT id FROM exchanges WHERE id = ?1 AND chain_id = ?2)",
        params![exchange_id, chain_id],
    )?;
    if updated == 0 {
        let exists: bool = conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM exchanges WHERE id = ?1 AND chain_id = ?2)",
            params![exchange_id, chain_id],
            |row| row.get::<_, i64>(0),
        )? != 0;
        if !exists {
            return Err(DbError::MissingRow(format!(
                "exchanges id={exchange_id} chain={chain_id} (legacy baseline invalidation)"
            )));
        }
        return Err(DbError::MissingRow(format!(
            "exchange id={exchange_id} has no adopted legacy baseline to invalidate"
        )));
    }
    Ok(())
}

/// Clear a legacy baseline's provenance membership for one subject (called by
/// an independent snapshot commit so provenance never carries onto a new
/// snapshot; ADR-119 W9).
///
/// # Errors
///
/// The underlying SQLite failure.
pub(crate) fn retire_baseline_provenance_on_conn(
    conn: &Connection,
    subject_kind: &str,
    subject_id: i64,
) -> Result<(), DbError> {
    conn.execute(
        "DELETE FROM legacy_baseline_subjects WHERE subject_kind = ?1 AND subject_id = ?2",
        params![subject_kind, subject_id],
    )?;
    Ok(())
}

/// Record a verified legacy adoption baseline directly (fixtures and the
/// adoption door). Only `CanonicalVerification::Verified` may create a baseline.
///
/// # Errors
///
/// `DbError::Decode` for a non-verified result; `DbError::MissingRow` for an
/// absent/wrong-chain exchange.
pub fn record_adopted_baseline_on_conn(
    conn: &Connection,
    chain_id: i64,
    exchange_id: i64,
    block: u64,
    hash: B256,
    source: LegacyBaselineSource,
    verification: CanonicalVerification,
) -> Result<(), DbError> {
    if !matches!(verification, CanonicalVerification::Verified) {
        return Err(DbError::Decode(format!(
            "legacy baseline adoption requires canonical_verification=verified, got {}",
            verification.as_str()
        )));
    }
    let block_column = crate::integer_column::integer_column(block)?;
    let changed = conn.execute(
        "INSERT INTO exchange_discovery_state \
         (exchange_id, legacy_adopted_block, legacy_adopted_hash, legacy_adopted_source, \
          legacy_baseline_verification, legacy_baseline_invalidated, resolved_by_resnapshot) \
         SELECT e.id, ?3, ?4, ?5, ?6, 0, 0 FROM exchanges e WHERE e.id = ?1 AND e.chain_id = ?2 \
         ON CONFLICT(exchange_id) DO UPDATE SET \
           legacy_adopted_block = excluded.legacy_adopted_block, \
           legacy_adopted_hash = excluded.legacy_adopted_hash, \
           legacy_adopted_source = excluded.legacy_adopted_source, \
           legacy_baseline_verification = excluded.legacy_baseline_verification, \
           legacy_baseline_invalidated = 0, \
           resolved_by_resnapshot = 0",
        params![
            exchange_id,
            chain_id,
            block_column,
            hash.to_string(),
            source.as_str(),
            verification.as_str()
        ],
    )?;
    if changed == 0 {
        return Err(DbError::MissingRow(format!(
            "exchanges id={exchange_id} chain={chain_id} (legacy baseline record)"
        )));
    }
    conn.execute(
        "UPDATE legacy_exchange_sync_evidence \
         SET resolution_state = 'adopted', adopted_block = ?2, adopted_hash = ?3 \
         WHERE exchange_id = ?1",
        params![exchange_id, block_column, hash.to_string()],
    )?;
    Ok(())
}

/// The subject kind a legacy adoption baseline provenance row names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LegacySubjectKind {
    /// A V2/V3 `pools` subject.
    Pool,
    /// A V4 managed-pool subject through `pool_managers`.
    ManagedPool,
}

impl LegacySubjectKind {
    /// The exact stored `subject_kind` spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pool => "pool",
            Self::ManagedPool => "managed_pool",
        }
    }

    /// Parse the exact stored spelling.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "pool" => Some(Self::Pool),
            "managed_pool" => Some(Self::ManagedPool),
            _ => None,
        }
    }
}

/// The baseline-provenance membership rows of one exchange, ordered by
/// subject kind then id.
///
/// # Errors
///
/// `DbError::MissingRow` for an absent/wrong-chain exchange; `DbError::Decode` for
/// an unknown stored subject kind.
pub fn legacy_baseline_subjects_on_conn(
    conn: &Connection,
    chain_id: i64,
    exchange_id: i64,
) -> Result<Vec<(LegacySubjectKind, i64)>, DbError> {
    let exists: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM exchanges WHERE id = ?1 AND chain_id = ?2)",
        params![exchange_id, chain_id],
        |row| row.get::<_, i64>(0),
    )? != 0;
    if !exists {
        return Err(DbError::MissingRow(format!(
            "exchanges id={exchange_id} chain={chain_id} (legacy baseline subject read)"
        )));
    }
    let rows = conn
        .prepare(
            "SELECT subject_kind, subject_id FROM legacy_baseline_subjects \
             WHERE exchange_id = ?1 ORDER BY subject_kind, subject_id",
        )
        .map_err(DbError::Sqlite)?
        .query_map(params![exchange_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    rows.into_iter()
        .map(|(kind, id)| {
            let parsed = LegacySubjectKind::parse(&kind).ok_or_else(|| {
                DbError::Decode(format!("unknown legacy baseline subject kind {kind:?}"))
            })?;
            Ok((parsed, id))
        })
        .collect()
}

/// Record baseline-provenance membership for subjects adopted under the
/// exchange's stored verified legacy baseline. Every subject must be a
/// registered subject of the exchange; membership is bound to the stored
/// baseline's `(block, hash)` coordinate. Validates the whole batch before
/// writing any row.
///
/// # Errors
///
/// `DbError::MissingRow` for an absent/wrong-chain exchange, a missing baseline,
/// or an unregistered subject; `DbError::Decode` for a non-verified baseline or
/// a subject already owned by another exchange.
pub fn record_legacy_baseline_subjects_on_conn(
    conn: &Connection,
    chain_id: i64,
    exchange_id: i64,
    subjects: &[(LegacySubjectKind, i64)],
) -> Result<(), DbError> {
    let state = legacy_adoption_state_on_conn(conn, chain_id, exchange_id)?;
    let Some(baseline) = state.baseline else {
        return Err(DbError::MissingRow(format!(
            "exchange id={exchange_id} has no adopted legacy baseline for subject provenance"
        )));
    };
    if !baseline.is_valid_stored() {
        return Err(DbError::Decode(format!(
            "exchange id={exchange_id} legacy baseline is not verified/valid for subject provenance"
        )));
    }
    let block_column = crate::integer_column::integer_column(baseline.block())?;
    let hash = baseline.hash().to_string();
    for (kind, id) in subjects {
        let registered: bool = match kind {
            LegacySubjectKind::Pool => {
                conn.query_row(
                    "SELECT EXISTS (SELECT 1 FROM pools WHERE id = ?1 AND exchange_id = ?2)",
                    params![id, exchange_id],
                    |row| row.get::<_, i64>(0),
                )? != 0
            }
            LegacySubjectKind::ManagedPool => {
                conn.query_row(
                    "SELECT EXISTS (SELECT 1 FROM managed_pools mp \
                 JOIN pool_managers pm ON pm.id = mp.manager_id \
                 WHERE mp.id = ?1 AND pm.exchange_id = ?2)",
                    params![id, exchange_id],
                    |row| row.get::<_, i64>(0),
                )? != 0
            }
        };
        if !registered {
            return Err(DbError::MissingRow(format!(
                "legacy baseline subject {}:{id} is not registered to exchange {exchange_id}",
                kind.as_str()
            )));
        }
        let owner: Option<i64> = conn
            .query_row(
                "SELECT exchange_id FROM legacy_baseline_subjects \
                 WHERE subject_kind = ?1 AND subject_id = ?2",
                params![kind.as_str(), id],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(owner) = owner {
            if owner != exchange_id {
                return Err(DbError::Decode(format!(
                    "legacy baseline subject {}:{id} is already owned by exchange {owner}",
                    kind.as_str()
                )));
            }
        }
    }
    for (kind, id) in subjects {
        conn.execute(
            "INSERT INTO legacy_baseline_subjects \
             (subject_kind, subject_id, exchange_id, adopted_block, adopted_hash) \
             VALUES (?1, ?2, ?3, ?4, ?5) \
             ON CONFLICT(subject_kind, subject_id) DO UPDATE SET \
               exchange_id = excluded.exchange_id, \
               adopted_block = excluded.adopted_block, \
               adopted_hash = excluded.adopted_hash",
            params![kind.as_str(), id, exchange_id, block_column, hash],
        )?;
    }
    Ok(())
}

/// The counts a --resnapshot-unresolved resolution reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LegacyResolutionCounts {
    /// Registered subjects whose state, coordinates, and independent
    /// provenance are unchanged after resolution.
    pub preserved_count: i64,
    /// Registered subjects whose baseline membership was retired or whose
    /// state moved to `resnapshot_required`.
    pub reset_count: i64,
    /// Whether unadopted staged evidence / the step-25 unresolved disposition
    /// was cleared.
    pub cleared_staged_evidence: bool,
    /// Whether an adopted/invalidated legacy baseline was cleared.
    pub cleared_baseline: bool,
}

/// Record the durable `resolved_by_resnapshot` resolution for one exchange:
/// clears only its unadopted staged evidence or its adopted/invalidated
/// baseline and baseline-provenance membership, retires both blocking legacy
/// states, and preserves independent cursors, claim, and frontier. Baseline-
/// dependent live/ready/snapshotting cursors move to `resnapshot_required`;
/// pending/unproven rows stay pending. The caller owns the fenced transaction.
///
/// # Errors
///
/// `DbError::MissingRow` for an absent/wrong-chain exchange.
pub fn record_resnapshot_resolution_on_conn(
    conn: &Connection,
    chain_id: i64,
    exchange_id: i64,
) -> Result<LegacyResolutionCounts, DbError> {
    let state = legacy_adoption_state_on_conn(conn, chain_id, exchange_id)?;
    let had_unresolved_staged: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM legacy_exchange_sync_evidence ev \
         WHERE ev.exchange_id = ?1 AND ev.resolution_state = 'unresolved')",
        params![exchange_id],
        |row| row.get::<_, i64>(0),
    )? != 0;
    let baseline_present = state.baseline.is_some();
    let registered: i64 = conn.query_row(
        "SELECT COALESCE((SELECT COUNT(*) FROM pools p WHERE p.exchange_id = ?1), 0) \
              + COALESCE((SELECT COUNT(*) FROM managed_pools mp \
                  JOIN pool_managers pm ON pm.id = mp.manager_id \
                  WHERE pm.exchange_id = ?1), 0)",
        params![exchange_id],
        |row| row.get(0),
    )?;
    let membership_keys: Vec<(String, i64)> = conn
        .prepare(
            "SELECT subject_kind, subject_id FROM legacy_baseline_subjects WHERE exchange_id = ?1",
        )
        .map_err(DbError::Sqlite)?
        .query_map(params![exchange_id], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<Result<Vec<_>, _>>()?;
    let mut moved_to_resnapshot = 0_i64;
    for (kind, id) in &membership_keys {
        let movable: bool = conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM pool_sync_cursors \
             WHERE subject_kind = ?1 AND subject_id = ?2 AND exchange_id = ?3 \
               AND state IN ('catching_up', 'ready', 'snapshotting'))",
            params![kind, id, exchange_id],
            |row| row.get::<_, i64>(0),
        )? != 0;
        if !movable {
            continue;
        }
        // ADR-119 W10/D7: moving a baseline-dependent live row to
        // resnapshot_required invalidates every receipt it held at marking
        // time (the same rule mark_resnapshot_on enforces, B2-C2).
        conn.execute(
            "DELETE FROM pool_sync_event_receipts \
             WHERE subject_kind = ?1 AND subject_id = ?2 AND exchange_id = ?3",
            params![kind, id, exchange_id],
        )?;
        let updated = conn.execute(
            "UPDATE pool_sync_cursors SET state = 'resnapshot_required' \
             WHERE subject_kind = ?1 AND subject_id = ?2 AND exchange_id = ?3 \
               AND state IN ('catching_up', 'ready', 'snapshotting')",
            params![kind, id, exchange_id],
        )?;
        moved_to_resnapshot += crate::integer_column::integer_column(updated)?;
    }
    conn.execute(
        "DELETE FROM legacy_baseline_subjects WHERE exchange_id = ?1",
        params![exchange_id],
    )?;
    conn.execute(
        "DELETE FROM legacy_exchange_sync_evidence WHERE exchange_id = ?1",
        params![exchange_id],
    )?;
    let changed = conn.execute(
        "INSERT INTO exchange_discovery_state \
         (exchange_id, resolved_by_resnapshot, legacy_baseline_invalidated) \
         SELECT e.id, 1, 0 FROM exchanges e WHERE e.id = ?1 AND e.chain_id = ?2 \
         ON CONFLICT(exchange_id) DO UPDATE SET \
           resolved_by_resnapshot = 1, \
           legacy_baseline_invalidated = 0, \
           legacy_adopted_block = NULL, \
           legacy_adopted_hash = NULL, \
           legacy_adopted_source = NULL, \
           legacy_baseline_verification = NULL",
        params![exchange_id, chain_id],
    )?;
    if changed == 0 {
        return Err(DbError::MissingRow(format!(
            "exchanges id={exchange_id} chain={chain_id} (legacy resolution)"
        )));
    }
    let membership_retired = crate::integer_column::integer_column(membership_keys.len())?;
    let reset_count = membership_retired.max(moved_to_resnapshot).min(registered);
    let preserved_count = (registered - reset_count).max(0);
    Ok(LegacyResolutionCounts {
        preserved_count,
        reset_count,
        cleared_staged_evidence: had_unresolved_staged,
        cleared_baseline: baseline_present,
    })
}
