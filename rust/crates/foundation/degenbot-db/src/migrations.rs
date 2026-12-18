//! Rust-owned forward-only schema migrations — the ADR-052 verdict
//! mechanism.
//!
//! The schema is Rust-owned (ADR-052). A [`RUST_SCHEMA_VERSION`] bump is
//! advanced by the explicit, maintenance-fenced
//! [`crate::ops::upgrade_database`] (ADR-112 D11): the pending embedded steps
//! apply strictly in order under the D2 forward version-lock: each step in its
//! own transaction, a failed step rolls back to the last-good stamp and
//! refuses loudly, a stamp NEWER than the binary refuses with the exact text
//! below, and nothing is ever written ahead of the running binary. An ordinary
//! open of a stamp behind the binary refuses `MigrationRequired` instead of
//! applying them.
//!
//! The mechanical bump ritual (bump [`crate::schema::RUST_SCHEMA_VERSION`],
//! append a [`MigrationStep`] to [`RUST_MIGRATIONS`], extend the
//! release fixture matrix) is documented on
//! [`crate::schema::RUST_SCHEMA_VERSION`].
//!
//! The `rusqlite_migration` rejection verdict is recorded in ADR-052 D3.
//!
//! # Precondition
//!
//! The step-application functions are crate-private on purpose: the ONLY
//! public way to apply schema steps is [`crate::ops::upgrade_database`], which
//! holds the exclusive maintenance fence (ADR-112 D5/D9). A public
//! `apply_*` would let any consumer migrate a live file and bypass the fence.
//! They assume the caller has already classified the DB as Rust-owned
//! (post-heal / post-cutover) and is authorized to write — they never set
//! `query_only`. Version `0` means "no stamp row" (a fresh Rust-owned file);
//! the baseline step (version 1) applies [`SCHEMA_HEAD`].

use rusqlite::{Connection, OptionalExtension};

use crate::error::DbError;
use crate::schema::{RUST_SCHEMA_VERSION, SCHEMA_VERSION_TABLE};

/// The frozen released baseline schema head (v1 baseline DDL): the v23
/// `schema_head.sql` concatenated with its unchanged `continuous_evidence.sql`.
///
/// Migration step 1 executes this immutable snapshot so a version-0 replay
/// starts from the released baseline shape rather than the moving target head.
/// The fresh-standalone path never executes it (it applies `SCHEMA_HEAD`).
pub const V1_BASELINE_DDL: &str = include_str!("v1_baseline.sql");

/// What one migration step actually does, inside its own transaction.
///
/// Most steps are DDL text. A step whose work is a classification of stored
/// evidence cannot be expressed as SQL, so it names a typed executor instead of
/// smuggling the work through a special-cased version comparison in
/// [`apply_forward_migrations`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MigrationBody {
    /// Plain DDL/DML text, executed as one batch.
    Sql(&'static str),
    /// The cursor-state migration (ADR-111 D3/D7): classify the stored Aave and
    /// exchange evidence, add the cursor columns when they are absent, and write
    /// each classification. It preserves every registry and relational row and
    /// keeps the legacy projection tables — their retirement is a later step.
    CursorState,
    /// The cursor cutover (ADR-111 D3/D7): the same classification and column
    /// writes as [`Self::CursorState`], followed by the drop of every retired
    /// projection table inside the same transaction.
    CursorCutover,
    /// The identity-evidence cut-over (card LPRXIO, ADR-111 D12): the durable
    /// identity sequence and the identity-creation journal, the sequence floor
    /// every stored id already occupies, and the typed
    /// `continuous_reset_required` outcome for the markets whose retained
    /// evidence predates the identity fix.
    IdentityEvidence,
    /// The pool continuous evidence (ADR-111 D3/D7, Q12): the exchange's
    /// hash-bearing anchor, the widened cursor-origin and stop-reason CHECKs, and
    /// the pool family's frames, deltas, and checkpoints.
    PoolContinuous,
    /// The family-neutral managed-pool sync store (ADR-119): per-pool
    /// snapshot/synced-through coordinates and sync states, backfilled
    /// `Discovered` for every pool the registry already holds.
    PoolSync,
    /// The V4 pool identity record: the `(manager, pool_hash) ->
    /// managed pool` mapping a pre-v18 file gains, backfilled from its existing
    /// V4 rows. A legacy file carrying ONE identity on TWO managed pools is
    /// REFUSED by name — see
    /// [`crate::discovery::apply_managed_pool_identities_step`].
    ManagedPoolIdentities,
    /// The strict-hash rebuild of that record: the same
    /// identities, but the hash CHECK now demands canonical lowercase hex — a
    /// `0x` + 64-character string that is not hex is refused instead of stored —
    /// and the backfill canonicalises every legacy hash before writing it, so an
    /// UPPERCASE legacy spelling cannot hide from the naming lookup.
    ManagedPoolIdentitiesStrictHash,
    /// The exchange's durable discovery-coverage record (ADR-120 P2): the
    /// nullable `exchanges.discovered_from_genesis` flag a discovery scan
    /// starting at block 0 writes and a resumed run reads. The body is code, not
    /// a DDL batch, because `SQLite` has no `ADD COLUMN IF NOT EXISTS` and a file
    /// whose baseline step replayed the current head already carries the column
    /// — see [`crate::discovery_coverage`].
    DiscoveryCoverage,
    /// The v22 repair of that record: the v21 step shipped matching by column
    /// name, so a file it stamped with a plain unconstrained `BOOLEAN` column
    /// never replays v21. This step re-runs the definition-aware guard, rebuilding
    /// such a table to the head's checked shape while leaving a valid checked v21
    /// file untouched.
    DiscoveryCoverageRepair,
    /// The versioned v23-to-v24 cutover: backfill `exchange_discovery_state`
    /// from the v23 discovery columns/table, rebuild `pool_sync_cursors` from
    /// `discovered` to `pending`, contract `exchanges` to configuration-only,
    /// drop the legacy frontier table, and create the target view/indexes.
    V24Cutover,
    /// The v25 legacy adoption surface: create the preservation staging and
    /// provenance relations for pre-existing v24 files, rebuild
    /// `exchange_discovery_state` to the v25 baseline/invalidation/resolution
    /// shape, recreate the status view, and record the unresolved
    /// `legacy_adoption_required` disposition for eligible pre-existing
    /// exchanges with no cursor seeding or baseline fabrication.
    V25LegacyAdoption,
}

impl MigrationBody {
    /// Run this step's body on `conn`, the step's own transaction.
    ///
    /// # Errors
    ///
    /// The step's `SQLite` failure, or the cursor-state executor's typed
    /// refusal carried inside the `SQLite` payload — either way the caller
    /// states it in the step's failure context.
    fn apply(&self, conn: &Connection) -> Result<(), rusqlite::Error> {
        match self {
            Self::Sql(sql) => conn.execute_batch(sql),
            Self::CursorState => crate::sync::cursor_migration::apply_cursor_state(conn)
                .map(|_plan| ())
                .map_err(rusqlite::Error::from),
            Self::CursorCutover => crate::sync::cursor_migration::apply_cursor_cutover(conn)
                .map(|_plan| ())
                .map_err(rusqlite::Error::from),
            Self::IdentityEvidence => crate::identity::apply_identity_evidence_step(conn),
            Self::PoolContinuous => crate::sync::pool_continuous::apply_pool_continuous_step(conn),
            Self::PoolSync => crate::sync::pool_sync::apply_pool_sync_step(conn),
            Self::ManagedPoolIdentities => {
                crate::connection::DegenbotDb::apply_managed_pool_identities_step(conn)
            }
            Self::ManagedPoolIdentitiesStrictHash => {
                crate::connection::DegenbotDb::apply_managed_pool_identities_strict_hash_step(conn)
            }
            Self::DiscoveryCoverage | Self::DiscoveryCoverageRepair => {
                apply_historical_discovery_coverage_step(conn)
            }
            Self::V24Cutover => apply_v24_cutover(conn),
            Self::V25LegacyAdoption => apply_v25_legacy_adoption(conn),
        }
    }
}

/// The released v21/v22 `exchanges` DDL, frozen so the historical coverage
/// steps execute on the shape they shipped rather than the v24 target head.
const V21_EXCHANGES_DDL: &str = "\
CREATE TABLE IF NOT EXISTS exchanges (
	id INTEGER NOT NULL,
	chain_id INTEGER NOT NULL,
	name TEXT NOT NULL,
	active BOOLEAN NOT NULL,
	last_update_block INTEGER,
	factory VARCHAR(42) NOT NULL,
	deployer VARCHAR(42),
	cursor_origin TEXT CHECK (cursor_origin IS NULL OR cursor_origin IN ('cold_boot', 'forward', 'continuous')),
	last_update_block_hash VARCHAR(66) CHECK (last_update_block_hash IS NULL OR (substr(last_update_block_hash, 1, 2) = '0x' AND length(last_update_block_hash) = 66)),
	discovered_from_genesis BOOLEAN CHECK (discovered_from_genesis IS NULL OR discovered_from_genesis = 1),
	PRIMARY KEY (id)
);";

/// The v21 coverage column definition, frozen with its checked shape.
const V21_DISCOVERY_COLUMN_DEF: &str =
    "discovered_from_genesis BOOLEAN CHECK (discovered_from_genesis IS NULL OR discovered_from_genesis = 1)";

/// Column names of `table` in declaration order (SQLite error form).
fn table_columns(conn: &Connection, table: &str) -> Result<Vec<String>, rusqlite::Error> {
    let mut statement = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let names = statement
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(names)
}

/// Whether `table` exists in `conn`'s catalog (SQLite error form).
fn sqlite_table_exists(conn: &Connection, table_name: &str) -> Result<bool, rusqlite::Error> {
    let exists: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
        rusqlite::params![table_name],
        |row| row.get(0),
    )?;
    Ok(exists > 0)
}

fn table_has_column(conn: &Connection, table: &str, column: &str) -> Result<bool, rusqlite::Error> {
    if !sqlite_table_exists(conn, table)? {
        return Ok(false);
    }
    Ok(table_columns(conn, table)?
        .iter()
        .any(|name| name == column))
}

/// The frozen v21/v22 discovery-coverage body: add the checked
/// `discovered_from_genesis` column when absent, and rebuild a preexisting
/// plain/unchecked column to the historical v21 table shape. The v24 target no
/// longer carries the column; the v24 step moves the claim into
/// `exchange_discovery_state`.
fn apply_historical_discovery_coverage_step(conn: &Connection) -> Result<(), rusqlite::Error> {
    let old_columns = table_columns(conn, "exchanges")?;
    if !old_columns
        .iter()
        .any(|name| name == "discovered_from_genesis")
    {
        conn.execute_batch(&format!(
            "ALTER TABLE exchanges ADD COLUMN {V21_DISCOVERY_COLUMN_DEF};"
        ))?;
        return Ok(());
    }
    let stored: Option<String> = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'exchanges'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    if stored
        .as_deref()
        .is_some_and(|ddl| ddl.contains(V21_DISCOVERY_COLUMN_DEF))
    {
        return Ok(());
    }
    let rebuilt_ddl = V21_EXCHANGES_DDL.replacen(
        "CREATE TABLE IF NOT EXISTS exchanges",
        "CREATE TABLE exchanges_rebuild",
        1,
    );
    conn.execute_batch(&rebuilt_ddl)?;
    let new_columns = table_columns(conn, "exchanges_rebuild")?;
    let columns = new_columns
        .into_iter()
        .filter(|name| old_columns.contains(name))
        .map(|name| format!("\"{}\"", name.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(", ");
    conn.execute_batch(&format!(
        "INSERT INTO exchanges_rebuild ({columns}) SELECT {columns} FROM exchanges;\
         DROP TABLE exchanges;\
         ALTER TABLE exchanges_rebuild RENAME TO exchanges;"
    ))
}

/// The v24 target `exchanges` DDL, kept token-identical to `schema_head.sql`;
/// the rebuild stages it under a temporary name, drops the legacy table, and
/// renames it onto the target name so child foreign keys keep naming
/// `exchanges`.
const V24_EXCHANGES_DDL: &str = "\
CREATE TABLE exchanges__v24 (
	id INTEGER NOT NULL,
	chain_id INTEGER NOT NULL,
	name TEXT NOT NULL,
	active BOOLEAN NOT NULL,
	factory VARCHAR(42) NOT NULL,
	deployer VARCHAR(42),
	PRIMARY KEY (id)
);";

/// The v24 target `pool_sync_cursors` table DDL.
const V24_POOL_SYNC_TABLE_DDL: &str = "\
CREATE TABLE pool_sync_cursors (
	subject_kind TEXT NOT NULL CHECK (subject_kind IN ('pool', 'managed_pool')),
	subject_id INTEGER NOT NULL,
	exchange_id INTEGER NOT NULL,
	state TEXT NOT NULL CHECK (state IN ('pending', 'snapshotting', 'catching_up', 'ready', 'resnapshot_required')),
	snapshot_block INTEGER,
	snapshot_hash VARCHAR(66),
	synced_through_block INTEGER,
	synced_through_hash VARCHAR(66),
	PRIMARY KEY (subject_kind, subject_id),
	FOREIGN KEY(exchange_id) REFERENCES exchanges (id),
	CHECK ((snapshot_block IS NULL) = (snapshot_hash IS NULL)),
	CHECK ((synced_through_block IS NULL) = (synced_through_hash IS NULL)),
	CHECK (snapshot_block IS NULL OR snapshot_block >= 0),
	CHECK (synced_through_block IS NULL OR synced_through_block >= 0),
	CHECK (snapshot_hash IS NULL OR (substr(snapshot_hash, 1, 2) = '0x' AND length(snapshot_hash) = 66)),
	CHECK (synced_through_hash IS NULL OR (substr(synced_through_hash, 1, 2) = '0x' AND length(synced_through_hash) = 66))
);";

/// The v24 target `pool_sync_cursors` indexes: the exchange/state cursor index
/// plus the benchmark-selected covering summary index (replacing the redundant
/// coverage index, keeping two cursor indexes for the write/storage budgets).
const V24_POOL_SYNC_INDEX_DDL: &str = "\
CREATE INDEX IF NOT EXISTS ix_pool_sync_cursors_exchange_state ON pool_sync_cursors (exchange_id, state, subject_kind, subject_id);
CREATE INDEX IF NOT EXISTS ix_pool_sync_cursors_exchange_summary ON pool_sync_cursors (exchange_id, state, snapshot_block, synced_through_block) WHERE state IN ('catching_up', 'ready');";

const V25_LEGACY_EVIDENCE_DDL: &str = "\
CREATE TABLE IF NOT EXISTS legacy_exchange_sync_evidence (
	exchange_id INTEGER NOT NULL,
	marker_block INTEGER,
	marker_hash VARCHAR(66),
	cursor_origin TEXT,
	discovered_from_genesis INTEGER CHECK (discovered_from_genesis IS NULL OR discovered_from_genesis IN (0, 1)),
	scanned_block INTEGER,
	scanned_hash VARCHAR(66),
	scanned_origin TEXT,
	cursor_provenance TEXT,
	captured_at_ms INTEGER NOT NULL CHECK (captured_at_ms >= 0),
	source TEXT NOT NULL CHECK (source IN ('v25_staging', 'legacy_backup', 'operator_attestation')),
	resolution_state TEXT NOT NULL DEFAULT 'unresolved' CHECK (resolution_state IN ('unresolved', 'adopted', 'resolved_by_resnapshot')),
	adopted_block INTEGER,
	adopted_hash VARCHAR(66),
	PRIMARY KEY (exchange_id),
	FOREIGN KEY(exchange_id) REFERENCES exchanges (id),
	CHECK (marker_block IS NULL OR marker_block >= 0),
	CHECK (scanned_block IS NULL OR scanned_block >= 0),
	CHECK ((adopted_block IS NULL) = (adopted_hash IS NULL)),
	CHECK (adopted_block IS NULL OR adopted_block >= 0),
	CHECK (adopted_hash IS NULL OR (substr(adopted_hash, 1, 2) = '0x' AND length(adopted_hash) = 66))
);";

const V25_BASELINE_SUBJECTS_DDL: &str = "\
CREATE TABLE IF NOT EXISTS legacy_baseline_subjects (
	subject_kind TEXT NOT NULL CHECK (subject_kind IN ('pool', 'managed_pool')),
	subject_id INTEGER NOT NULL,
	exchange_id INTEGER NOT NULL,
	adopted_block INTEGER NOT NULL CHECK (adopted_block >= 0),
	adopted_hash VARCHAR(66) NOT NULL CHECK (substr(adopted_hash, 1, 2) = '0x' AND length(adopted_hash) = 66),
	PRIMARY KEY (subject_kind, subject_id),
	FOREIGN KEY(exchange_id) REFERENCES exchanges (id)
);
CREATE INDEX IF NOT EXISTS ix_legacy_baseline_subjects_exchange ON legacy_baseline_subjects (exchange_id);";

/// The staged v25 discovery-state table DDL (renamed onto the target name).
/// Token-identical to `schema_v25.sql` modulo the staging table name.
const V25_DISCOVERY_STATE_TABLE_DDL: &str = "\
CREATE TABLE exchange_discovery_state__v25 (
	exchange_id INTEGER NOT NULL,
	covered_from_genesis INTEGER NOT NULL DEFAULT 0 CHECK (covered_from_genesis IN (0, 1)),
	scanned_block INTEGER,
	scanned_hash TEXT,
	scanned_origin TEXT CHECK (scanned_origin IN ('genesis', 'windowed')),
	legacy_adopted_block INTEGER,
	legacy_adopted_hash VARCHAR(66),
	legacy_adopted_source TEXT CHECK (legacy_adopted_source IS NULL OR legacy_adopted_source IN ('v25_staging', 'legacy_backup', 'operator_attestation')),
	legacy_baseline_verification TEXT CHECK (legacy_baseline_verification IS NULL OR legacy_baseline_verification IN ('verified', 'mismatch', 'unavailable', 'missing_hash', 'malformed_hash', 'wrong_chain')),
	legacy_baseline_invalidated INTEGER NOT NULL DEFAULT 0 CHECK (legacy_baseline_invalidated IN (0, 1)),
	resolved_by_resnapshot INTEGER NOT NULL DEFAULT 0 CHECK (resolved_by_resnapshot IN (0, 1)),
	PRIMARY KEY (exchange_id),
	FOREIGN KEY(exchange_id) REFERENCES exchanges (id),
	CHECK ((scanned_block IS NULL) = (scanned_hash IS NULL)),
	CHECK ((scanned_block IS NULL) = (scanned_origin IS NULL)),
	CHECK (scanned_block IS NULL OR scanned_block >= 0),
	CHECK (scanned_hash IS NULL OR (substr(scanned_hash, 1, 2) = '0x' AND length(scanned_hash) = 66)),
	CHECK ((legacy_adopted_block IS NULL) = (legacy_adopted_hash IS NULL)),
	CHECK ((legacy_adopted_block IS NULL) = (legacy_adopted_source IS NULL)),
	CHECK ((legacy_adopted_block IS NULL) = (legacy_baseline_verification IS NULL)),
	CHECK (legacy_adopted_block IS NULL OR legacy_adopted_block >= 0),
	CHECK (legacy_adopted_hash IS NULL OR (substr(legacy_adopted_hash, 1, 2) = '0x' AND length(legacy_adopted_hash) = 66)),
	CHECK (legacy_baseline_invalidated = 0 OR legacy_adopted_block IS NOT NULL)
);";

/// The v25 legacy adoption surface step: idempotently creates the staging and
/// provenance relations for a pre-existing v24 file, rebuilds
/// `exchange_discovery_state` to the v25 shape, recreates the status view, and
/// records the unresolved `legacy_adoption_required` disposition for eligible
/// pre-existing exchanges. Never seeds cursors or fabricates a baseline.
pub(crate) fn apply_v25_legacy_adoption(conn: &Connection) -> Result<(), rusqlite::Error> {
    conn.execute_batch(V25_LEGACY_EVIDENCE_DDL)?;
    conn.execute_batch(V25_BASELINE_SUBJECTS_DDL)?;
    conn.execute_batch("DROP VIEW IF EXISTS exchange_sync_status;")?;
    if sqlite_table_exists(conn, "exchange_discovery_state")? {
        let columns = table_columns(conn, "exchange_discovery_state")?;
        if !columns.iter().any(|name| name == "legacy_adopted_block") {
            conn.execute_batch(V25_DISCOVERY_STATE_TABLE_DDL)?;
            conn.execute_batch(
                "INSERT INTO exchange_discovery_state__v25 \
                 (exchange_id, covered_from_genesis, scanned_block, scanned_hash, scanned_origin) \
                 SELECT exchange_id, covered_from_genesis, scanned_block, scanned_hash, scanned_origin \
                 FROM exchange_discovery_state;",
            )?;
            conn.execute_batch(
                "DROP TABLE exchange_discovery_state; \
                 ALTER TABLE exchange_discovery_state__v25 RENAME TO exchange_discovery_state;",
            )?;
        }
    }
    conn.execute_batch(include_str!("schema_v25.sql"))?;
    record_v25_unresolved_dispositions(conn)?;
    Ok(())
}

fn record_v25_unresolved_dispositions(conn: &Connection) -> Result<(), rusqlite::Error> {
    let mut subject_clauses: Vec<String> = Vec::new();
    if table_has_column(conn, "pools", "exchange_id")? {
        subject_clauses
            .push("EXISTS (SELECT 1 FROM pools p WHERE p.exchange_id = e.id)".to_string());
    }
    if sqlite_table_exists(conn, "managed_pools")?
        && table_has_column(conn, "pool_managers", "exchange_id")?
    {
        subject_clauses.push(
            "EXISTS (SELECT 1 FROM managed_pools mp JOIN pool_managers pm ON pm.id = mp.manager_id WHERE pm.exchange_id = e.id)"
                .to_string(),
        );
    }
    if subject_clauses.is_empty() {
        return Ok(());
    }
    let mut family_clauses: Vec<String> = Vec::new();
    if table_has_column(conn, "pools", "exchange_id")? {
        for table in [
            "uniswap_v3_pools",
            "sushiswap_v3_pools",
            "pancakeswap_v3_pools",
            "aerodrome_v3_pools",
        ] {
            if sqlite_table_exists(conn, table)? {
                family_clauses.push(format!(
                    "EXISTS (SELECT 1 FROM pools p JOIN {table} t ON t.pool_id = p.id \
                     WHERE p.exchange_id = e.id AND (t.liquidity_update_block IS NOT NULL \
                     OR t.liquidity_update_log_index IS NOT NULL))"
                ));
            }
        }
        if sqlite_table_exists(conn, "liquidity_positions")? {
            family_clauses.push(
                "EXISTS (SELECT 1 FROM liquidity_positions lp JOIN pools p ON p.id = lp.pool_id WHERE p.exchange_id = e.id)"
                    .to_string(),
            );
        }
    }
    if sqlite_table_exists(conn, "uniswap_v4_pools")?
        && sqlite_table_exists(conn, "managed_pools")?
        && table_has_column(conn, "pool_managers", "exchange_id")?
    {
        family_clauses.push(
            "EXISTS (SELECT 1 FROM managed_pools mp JOIN pool_managers pm ON pm.id = mp.manager_id JOIN uniswap_v4_pools v ON v.managed_pool_id = mp.id WHERE pm.exchange_id = e.id AND (v.liquidity_update_block IS NOT NULL OR v.liquidity_update_log_index IS NOT NULL))"
                .to_string(),
        );
        if sqlite_table_exists(conn, "managed_pool_liquidity_positions")? {
            family_clauses.push(
                "EXISTS (SELECT 1 FROM managed_pool_liquidity_positions ml JOIN managed_pools mp ON mp.id = ml.managed_pool_id JOIN pool_managers pm ON pm.id = mp.manager_id WHERE pm.exchange_id = e.id)"
                    .to_string(),
            );
        }
    }
    if sqlite_table_exists(conn, "pool_sync_migration_checkpoints")? {
        family_clauses.push(
            "EXISTS (SELECT 1 FROM pool_sync_migration_checkpoints ck WHERE ck.exchange_id = e.id)"
                .to_string(),
        );
    }
    if family_clauses.is_empty() {
        return Ok(());
    }
    let cursor_guard = if sqlite_table_exists(conn, "pool_sync_cursors")? {
        " AND NOT EXISTS (SELECT 1 FROM pool_sync_cursors c WHERE c.exchange_id = e.id \
           AND c.state IN ('catching_up', 'ready', 'snapshotting'))"
    } else {
        ""
    };
    let sql = format!(
        "INSERT INTO legacy_exchange_sync_evidence \
         (exchange_id, captured_at_ms, source, resolution_state) \
         SELECT e.id, CAST(strftime('%s', 'now') AS INTEGER) * 1000, 'v25_staging', 'unresolved' \
         FROM exchanges e \
         WHERE e.active = 1 \
           AND NOT EXISTS (SELECT 1 FROM legacy_exchange_sync_evidence ev WHERE ev.exchange_id = e.id) \
           AND ({}) \
           AND NOT EXISTS (SELECT 1 FROM exchange_discovery_state d WHERE d.exchange_id = e.id \
                AND (d.covered_from_genesis = 1 OR d.scanned_block IS NOT NULL)) \
           {cursor_guard} \
           AND ({})",
        subject_clauses.join(" OR "),
        family_clauses.join(" OR ")
    );
    conn.execute_batch(&sql)
}

/// Populate the v24 preservation staging relation from the legacy exchange
/// marker, discovery claim/frontier, and old cursor provenance BEFORE the
/// exchanges rebuild and frontier drop. Never seeds cursors or writes a
/// baseline. Existing staged rows are preserved.
#[expect(clippy::too_many_lines)]
fn populate_v24_legacy_evidence(conn: &Connection) -> Result<(), rusqlite::Error> {
    let exchange_columns = table_columns(conn, "exchanges")?;
    let has_marker = exchange_columns
        .iter()
        .any(|name| name == "last_update_block");
    let has_marker_hash = exchange_columns
        .iter()
        .any(|name| name == "last_update_block_hash");
    let has_origin = exchange_columns.iter().any(|name| name == "cursor_origin");
    let has_claim = exchange_columns
        .iter()
        .any(|name| name == "discovered_from_genesis");
    let has_frontier = sqlite_table_exists(conn, "exchange_scan_frontiers")?;
    let has_cursors = sqlite_table_exists(conn, "pool_sync_cursors")?;
    let has_checkpoints = sqlite_table_exists(conn, "pool_sync_migration_checkpoints")?;
    let marker_block = if has_marker {
        "e.last_update_block"
    } else {
        "NULL"
    };
    let marker_hash = if has_marker_hash {
        "e.last_update_block_hash"
    } else {
        "NULL"
    };
    let cursor_origin = if has_origin {
        "e.cursor_origin"
    } else {
        "NULL"
    };
    let claim = if has_claim {
        "CASE WHEN e.discovered_from_genesis = 1 THEN 1 ELSE 0 END"
    } else {
        "(SELECT d.covered_from_genesis FROM exchange_discovery_state d WHERE d.exchange_id = e.id)"
    };
    let frontier_join = if has_frontier {
        "LEFT JOIN exchange_scan_frontiers f ON f.exchange_id = e.id"
    } else {
        ""
    };
    let scanned_block = if has_frontier {
        "f.last_scanned_block"
    } else {
        "NULL"
    };
    let scanned_hash = if has_frontier {
        "f.last_scanned_hash"
    } else {
        "NULL"
    };
    let scanned_origin = if has_frontier { "f.origin" } else { "NULL" };
    let cursor_provenance = if has_cursors {
        "CASE WHEN EXISTS (SELECT 1 FROM pool_sync_cursors c WHERE c.exchange_id = e.id) THEN \
         (SELECT 'count=' || COUNT(*) || ';states=' || COALESCE(group_concat(state, ','), '') \
          FROM (SELECT DISTINCT state FROM pool_sync_cursors c WHERE c.exchange_id = e.id ORDER BY state)) \
         ELSE NULL END"
    } else {
        "NULL"
    };
    let mut evidence_conditions = vec![
        format!("{marker_block} IS NOT NULL"),
        format!("{marker_hash} IS NOT NULL"),
        format!("{cursor_origin} IS NOT NULL"),
        format!("{claim} = 1"),
    ];
    if has_frontier {
        evidence_conditions.push("f.exchange_id IS NOT NULL".to_string());
    }
    // Placeholder cursor rows alone are not surviving legacy/fixed-pin
    // evidence: a brand-new never-scanned all-pending v23 exchange keeps its
    // cursors (rewritten to pending) and first-syncs normally.
    if has_checkpoints {
        evidence_conditions.push(
            "EXISTS (SELECT 1 FROM pool_sync_migration_checkpoints ck WHERE ck.exchange_id = e.id)"
                .to_string(),
        );
    }
    let has_table =
        |name: &str| -> Result<bool, rusqlite::Error> { sqlite_table_exists(conn, name) };
    let mut family_clauses: Vec<String> = Vec::new();
    if table_has_column(conn, "pools", "exchange_id")? {
        for table in [
            "uniswap_v3_pools",
            "sushiswap_v3_pools",
            "pancakeswap_v3_pools",
            "aerodrome_v3_pools",
        ] {
            if has_table(table)? {
                family_clauses.push(format!(
                    "EXISTS (SELECT 1 FROM pools p JOIN {table} t ON t.pool_id = p.id \
                     WHERE p.exchange_id = e.id AND (t.liquidity_update_block IS NOT NULL \
                     OR t.liquidity_update_log_index IS NOT NULL))"
                ));
            }
        }
        if has_table("liquidity_positions")? {
            family_clauses.push(
                "EXISTS (SELECT 1 FROM liquidity_positions lp JOIN pools p ON p.id = lp.pool_id WHERE p.exchange_id = e.id)"
                    .to_string(),
            );
        }
    }
    if has_table("uniswap_v4_pools")?
        && has_table("managed_pools")?
        && table_has_column(conn, "pool_managers", "exchange_id")?
    {
        family_clauses.push(
            "EXISTS (SELECT 1 FROM managed_pools mp JOIN pool_managers pm ON pm.id = mp.manager_id JOIN uniswap_v4_pools v ON v.managed_pool_id = mp.id WHERE pm.exchange_id = e.id AND (v.liquidity_update_block IS NOT NULL OR v.liquidity_update_log_index IS NOT NULL))"
                .to_string(),
        );
        if has_table("managed_pool_liquidity_positions")? {
            family_clauses.push(
                "EXISTS (SELECT 1 FROM managed_pool_liquidity_positions ml JOIN managed_pools mp ON mp.id = ml.managed_pool_id JOIN pool_managers pm ON pm.id = mp.manager_id WHERE pm.exchange_id = e.id)"
                    .to_string(),
            );
        }
    }
    if has_checkpoints {
        family_clauses.push(
            "EXISTS (SELECT 1 FROM pool_sync_migration_checkpoints ck WHERE ck.exchange_id = e.id)"
                .to_string(),
        );
    }
    if !family_clauses.is_empty() {
        evidence_conditions.push(format!("({})", family_clauses.join(" OR ")));
    }
    let sql = format!(
        "INSERT INTO legacy_exchange_sync_evidence \
         (exchange_id, marker_block, marker_hash, cursor_origin, discovered_from_genesis, \
          scanned_block, scanned_hash, scanned_origin, cursor_provenance, captured_at_ms, \
          source, resolution_state) \
         SELECT e.id, {marker_block}, {marker_hash}, {cursor_origin}, {claim}, \
                {scanned_block}, {scanned_hash}, {scanned_origin}, {cursor_provenance}, \
                CAST(strftime('%s', 'now') AS INTEGER) * 1000, 'v25_staging', 'unresolved' \
         FROM exchanges e {frontier_join} \
         WHERE {}
         ON CONFLICT(exchange_id) DO NOTHING",
        evidence_conditions.join(" OR ")
    );
    conn.execute_batch(&sql)
}

/// The versioned v23-to-v24 migration body, referenced only by step 24 (and
/// any full-target heal path that needs the same cutover); never by
/// `SCHEMA_HEAD`. Runs inside the step's maintenance-fenced transaction.
pub(crate) fn apply_v24_cutover(conn: &Connection) -> Result<(), rusqlite::Error> {
    // Create the target discovery-state table first (and the view, which is
    // dropped and re-created around the table rebuilds below).
    conn.execute_batch(include_str!("schema_v24.sql"))?;

    let has_claim = table_columns(conn, "exchanges")?
        .iter()
        .any(|name| name == "discovered_from_genesis");
    let has_frontier = sqlite_table_exists(conn, "exchange_scan_frontiers")?;
    if has_claim && has_frontier {
        conn.execute_batch(
            "INSERT OR IGNORE INTO exchange_discovery_state              (exchange_id, covered_from_genesis, scanned_block, scanned_hash, scanned_origin)              SELECT e.id,                     CASE WHEN e.discovered_from_genesis = 1 THEN 1 ELSE 0 END,                     f.last_scanned_block, f.last_scanned_hash, f.origin              FROM exchanges e              LEFT JOIN exchange_scan_frontiers f ON f.exchange_id = e.id              WHERE e.discovered_from_genesis = 1 OR f.exchange_id IS NOT NULL;",
        )?;
    } else if has_claim {
        conn.execute_batch(
            "INSERT OR IGNORE INTO exchange_discovery_state              (exchange_id, covered_from_genesis)              SELECT id, 1 FROM exchanges WHERE discovered_from_genesis = 1;",
        )?;
    } else if has_frontier {
        conn.execute_batch(
            "INSERT OR IGNORE INTO exchange_discovery_state              (exchange_id, covered_from_genesis, scanned_block, scanned_hash, scanned_origin)              SELECT e.id, 0, f.last_scanned_block, f.last_scanned_hash, f.origin              FROM exchanges e              JOIN exchange_scan_frontiers f ON f.exchange_id = e.id;",
        )?;
    }

    populate_v24_legacy_evidence(conn)?;

    let pool_sql: Option<String> = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'pool_sync_cursors'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    match pool_sql {
        Some(sql) if sql.contains("'discovered'") => {
            conn.execute_batch("ALTER TABLE pool_sync_cursors RENAME TO pool_sync_cursors__v23;")?;
            conn.execute_batch(V24_POOL_SYNC_TABLE_DDL)?;
            conn.execute_batch(
                "INSERT INTO pool_sync_cursors                  (subject_kind, subject_id, exchange_id, state, snapshot_block, snapshot_hash,                   synced_through_block, synced_through_hash)                  SELECT subject_kind, subject_id, exchange_id,                         CASE state WHEN 'discovered' THEN 'pending' ELSE state END,                         snapshot_block, snapshot_hash, synced_through_block, synced_through_hash                  FROM pool_sync_cursors__v23;",
            )?;
            conn.execute_batch("DROP TABLE pool_sync_cursors__v23;")?;
            conn.execute_batch(V24_POOL_SYNC_INDEX_DDL)?;
        }
        Some(_) => {}
        None => {
            conn.execute_batch(V24_POOL_SYNC_TABLE_DDL)?;
            conn.execute_batch(V24_POOL_SYNC_INDEX_DDL)?;
        }
    }

    conn.execute_batch("DROP VIEW IF EXISTS exchange_sync_status;")?;

    let exchange_columns = table_columns(conn, "exchanges")?;
    let has_legacy_exchange_column = [
        "last_update_block",
        "last_update_block_hash",
        "cursor_origin",
        "discovered_from_genesis",
    ]
    .iter()
    .any(|legacy| exchange_columns.iter().any(|name| name == legacy));
    if has_legacy_exchange_column {
        conn.execute_batch(V24_EXCHANGES_DDL)?;
        conn.execute_batch(
            "INSERT INTO exchanges__v24 (id, chain_id, name, active, factory, deployer)              SELECT id, chain_id, name, active, factory, deployer FROM exchanges;",
        )?;
        conn.execute_batch(
            "DROP TABLE exchanges; \
             ALTER TABLE exchanges__v24 RENAME TO exchanges;",
        )?;
    }

    conn.execute_batch("DROP TABLE IF EXISTS exchange_scan_frontiers;")?;
    conn.execute_batch(include_str!("schema_v24.sql"))?;
    Ok(())
}

/// One forward-only Rust-owned schema step.
///
/// Step `version` is the schema version the step *produces* (the version stamped
/// after it commits). The production registry is strictly ascending and
/// contiguous from `1`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MigrationStep {
    /// The schema version this step produces.
    pub version: u32,
    /// Stable label for logs and the failure error.
    pub name: &'static str,
    /// The step's body, executed inside its own transaction.
    pub body: MigrationBody,
}

/// The production forward-only registry.
///
/// Step 1 is the consolidated baseline ([`SCHEMA_HEAD`], the same DDL the
/// fresh-standalone path applies); a future [`RUST_SCHEMA_VERSION`] bump appends
/// the next step here. `RUST_MIGRATIONS.last().version == RUST_SCHEMA_VERSION`
/// is asserted in this module's tests. The mechanical bump ritual lives on
/// [`crate::schema::RUST_SCHEMA_VERSION`].
pub const RUST_MIGRATIONS: &[MigrationStep] = &[
    MigrationStep {
        version: 1,
        name: "baseline",
        body: MigrationBody::Sql(V1_BASELINE_DDL),
    },
    MigrationStep {
        version: 2,
        name: "lfj_pools",
        body: MigrationBody::Sql(
            "CREATE TABLE IF NOT EXISTS lfj_pools (\n\tpool_id INTEGER NOT NULL, \n\tbin_step INTEGER NOT NULL, \n\tPRIMARY KEY (pool_id), \n\tFOREIGN KEY(pool_id) REFERENCES pools (id)\n);",
        ),
    },
    MigrationStep {
        version: 3,
        name: "drop_word_bitmap_tables",
        body: MigrationBody::Sql(
            "DROP TABLE IF EXISTS initialization_maps;\nDROP TABLE IF EXISTS managed_pool_initialization_maps;",
        ),
    },
    MigrationStep {
        version: 4,
        name: "projection_cursors_and_delta_journal",
        body: MigrationBody::Sql(PROJECTION_PERSISTENCE_DDL),
    },
    MigrationStep {
        version: 5,
        name: "projection_checkpoints",
        body: MigrationBody::Sql(PROJECTION_CHECKPOINTS_DDL),
    },
    MigrationStep {
        version: 6,
        name: "projection_checkpoint_resume_state",
        body: MigrationBody::Sql(PROJECTION_CHECKPOINT_RESUME_DDL),
    },
    MigrationStep {
        version: 7,
        name: "projection_checkpoint_restore_fidelity",
        body: MigrationBody::Sql(PROJECTION_CHECKPOINT_FIDELITY_DDL),
    },
    MigrationStep {
        version: 8,
        name: "projection_checkpoint_collateral_and_emode_state",
        body: MigrationBody::Sql(PROJECTION_CHECKPOINT_COLLATERAL_EMODE_DDL),
    },
    MigrationStep {
        version: 9,
        name: "updater_run_registry",
        body: MigrationBody::Sql(RUN_REGISTRY_DDL),
    },
    MigrationStep {
        version: 10,
        name: "updater_cursor_state",
        body: MigrationBody::CursorState,
    },
    MigrationStep {
        version: 11,
        name: "retire_projection_persistence",
        body: MigrationBody::CursorCutover,
    },
    MigrationStep {
        version: 12,
        name: "continuous_evidence",
        body: MigrationBody::Sql(include_str!("continuous_evidence.sql")),
    },
    MigrationStep {
        version: 13,
        name: "identity_evidence",
        body: MigrationBody::IdentityEvidence,
    },
    MigrationStep {
        version: 14,
        name: "pool_continuous_evidence",
        body: MigrationBody::PoolContinuous,
    },
    MigrationStep {
        version: 15,
        name: "liquidity_verification_passes",
        body: MigrationBody::Sql(crate::verification::VERIFICATION_PASSES_DDL),
    },
    MigrationStep {
        version: 16,
        name: "cancelled_stop_reason",
        body: MigrationBody::Sql(CANCELLED_STOP_REASON_DDL),
    },
    MigrationStep {
        version: 17,
        name: "pool_sync_cursors",
        body: MigrationBody::PoolSync,
    },
    MigrationStep {
        version: 18,
        name: "managed_pool_identities",
        body: MigrationBody::ManagedPoolIdentities,
    },
    MigrationStep {
        version: 19,
        name: "managed_pool_identities_strict_hash",
        body: MigrationBody::ManagedPoolIdentitiesStrictHash,
    },
    MigrationStep {
        version: 20,
        name: "pool_sync_migration_checkpoints",
        body: MigrationBody::Sql(crate::sync::pool_sync_migration::MIGRATION_CHECKPOINTS_DDL),
    },
    MigrationStep {
        version: 21,
        name: "exchange_discovery_coverage",
        body: MigrationBody::DiscoveryCoverage,
    },
    MigrationStep {
        version: 22,
        name: "exchange_discovery_coverage_repair",
        body: MigrationBody::DiscoveryCoverageRepair,
    },
    MigrationStep {
        version: 23,
        name: "exchange_scan_frontiers",
        body: MigrationBody::Sql(crate::sync::pool_sync::EXCHANGE_SCAN_FRONTIERS_DDL),
    },
    MigrationStep {
        version: 24,
        name: "v24_exchange_sync_cutover",
        body: MigrationBody::V24Cutover,
    },
    MigrationStep {
        version: 25,
        name: "v25_legacy_adoption",
        body: MigrationBody::V25LegacyAdoption,
    },
    MigrationStep {
        version: 26,
        name: "contention_stop_reason",
        body: MigrationBody::Sql(CONTENTION_STOP_REASON_DDL),
    },
];

/// The v18 step's table DDL — the same text the schema head states, so a fresh
/// file and an upgraded one cannot disagree.
///
/// The BACKFILL lives in code, not here:
/// [`crate::discovery::apply_managed_pool_identities_step`] pre-checks for one
/// identity carried by two managed pools and refuses by name, then inserts
/// without `OR IGNORE`, because suppressing the UNIQUE violation would silently
/// drop a managed pool's identity record — leaving that pool un-nameable and
/// re-introducing exactly the cross-wiring this record exists to remove.
pub const MANAGED_POOL_IDENTITIES_DDL: &str = "\
CREATE TABLE IF NOT EXISTS managed_pool_identities (\n\
\tmanaged_pool_id INTEGER NOT NULL,\n\
\tmanager_id INTEGER NOT NULL,\n\
\tpool_hash VARCHAR(66) NOT NULL,\n\
\tPRIMARY KEY (managed_pool_id),\n\
\tUNIQUE (manager_id, pool_hash),\n\
\tFOREIGN KEY(managed_pool_id) REFERENCES managed_pools (id),\n\
\tFOREIGN KEY(manager_id) REFERENCES pool_managers (id),\n\
\tCHECK (substr(pool_hash, 1, 2) = '0x' AND length(pool_hash) = 66)\n\
);\n\
";

/// The v4 → v5 step: the per-market relational Projection checkpoint — the exact
/// cursor it captures, the generation relationships the projection read under,
/// and the settled per-position state (ADR-105 D8, D9).
///
/// History only, on the same terms as [`PROJECTION_PERSISTENCE_DDL`].
const PROJECTION_CHECKPOINTS_DDL: &str = "\
CREATE TABLE IF NOT EXISTS aave_v3_projection_checkpoints (
\tid INTEGER NOT NULL,
\tmarket_id INTEGER NOT NULL,
\tjournal_sequence INTEGER NOT NULL,
\tchain_id INTEGER NOT NULL,
\tblock_number INTEGER NOT NULL,
\tblock_hash VARCHAR(66) NOT NULL,
\tparent_hash VARCHAR(66) NOT NULL,
\ttx_hash VARCHAR(66) NOT NULL,
\ttx_index INTEGER NOT NULL,
\tlog_index INTEGER NOT NULL,
\trange_end_block INTEGER NOT NULL,
\tencoding_version TEXT NOT NULL,
\tPRIMARY KEY (id),
\tUNIQUE (id, market_id),
\tUNIQUE (market_id, journal_sequence),
\tFOREIGN KEY(market_id) REFERENCES aave_v3_markets (id),
\tFOREIGN KEY(market_id, journal_sequence) REFERENCES aave_v3_delta_journal (market_id, sequence),
\tFOREIGN KEY(chain_id, block_hash, block_number, parent_hash) REFERENCES aave_v3_block_anchors (chain_id, block_hash, block_number, parent_hash),
\tFOREIGN KEY(chain_id, tx_hash, block_hash, tx_index) REFERENCES aave_v3_transaction_anchors (chain_id, tx_hash, block_hash, tx_index),
\tCHECK (journal_sequence > 0),
\tCHECK (block_number >= 0 AND tx_index >= 0 AND log_index >= 0),
\tCHECK (range_end_block >= block_number),
\tCHECK (substr(block_hash, 1, 2) = '0x' AND length(block_hash) = 66),
\tCHECK (substr(parent_hash, 1, 2) = '0x' AND length(parent_hash) = 66),
\tCHECK (substr(tx_hash, 1, 2) = '0x' AND length(tx_hash) = 66),
\tCHECK (length(encoding_version) > 0)
);
CREATE TABLE IF NOT EXISTS aave_v3_checkpoint_generations (
\tcheckpoint_id INTEGER NOT NULL,
\tmarket_id INTEGER NOT NULL,
\tgeneration_id INTEGER NOT NULL,
\tPRIMARY KEY (checkpoint_id, generation_id),
\tFOREIGN KEY(checkpoint_id, market_id) REFERENCES aave_v3_projection_checkpoints (id, market_id),
\tFOREIGN KEY(market_id, generation_id) REFERENCES aave_v3_generations (market_id, id)
);
CREATE TABLE IF NOT EXISTS aave_v3_checkpoint_positions (
\tcheckpoint_id INTEGER NOT NULL,
\tposition TEXT NOT NULL,
\tposition_id INTEGER NOT NULL,
\tbalance VARCHAR(78) NOT NULL,
\tlast_index VARCHAR(78),
\tPRIMARY KEY (checkpoint_id, position, position_id),
\tFOREIGN KEY(checkpoint_id) REFERENCES aave_v3_projection_checkpoints (id),
\tCHECK (position IN ('collateral', 'debt')),
\tCHECK (length(balance) > 0 AND (last_index IS NULL OR length(last_index) > 0))
);";

/// The v5 → v6 step: the resolution state a checkpoint must carry beside the
/// position/generation families - the reserve identities, the contract endpoints
/// and revisions, the GHO row's link and discount columns, and the per-user
/// discount state (ADR-105 D8, D9).
///
/// History only, on the same terms as [`PROJECTION_PERSISTENCE_DDL`].
const PROJECTION_CHECKPOINT_RESUME_DDL: &str = "\
CREATE TABLE IF NOT EXISTS aave_v3_checkpoint_assets (
\tcheckpoint_id INTEGER NOT NULL,
\tasset_id INTEGER NOT NULL,
\tunderlying_address VARCHAR(42) NOT NULL,
\ta_token_address VARCHAR(42) NOT NULL,
\tv_token_address VARCHAR(42) NOT NULL,
\ta_token_revision INTEGER NOT NULL,
\tv_token_revision INTEGER NOT NULL,
\tPRIMARY KEY (checkpoint_id, asset_id),
\tFOREIGN KEY(checkpoint_id) REFERENCES aave_v3_projection_checkpoints (id),
\tCHECK (length(underlying_address) > 0 AND length(a_token_address) > 0 AND length(v_token_address) > 0),
\tCHECK (a_token_revision >= 0 AND v_token_revision >= 0)
);
CREATE TABLE IF NOT EXISTS aave_v3_checkpoint_contracts (
\tcheckpoint_id INTEGER NOT NULL,
\tname TEXT NOT NULL,
\taddress VARCHAR(42) NOT NULL,
\trevision INTEGER,
\tPRIMARY KEY (checkpoint_id, name),
\tFOREIGN KEY(checkpoint_id) REFERENCES aave_v3_projection_checkpoints (id),
\tCHECK (length(name) > 0 AND length(address) > 0),
\tCHECK (revision IS NULL OR revision >= 0)
);
CREATE TABLE IF NOT EXISTS aave_v3_checkpoint_gho (
\tcheckpoint_id INTEGER NOT NULL,
\tgho_id INTEGER NOT NULL,
\ttoken_id INTEGER NOT NULL,
\tv_token_id INTEGER,
\tgho_token_address VARCHAR(42) NOT NULL,
\tv_token_address VARCHAR(42),
\tdiscount_rate_strategy VARCHAR(42),
\tdiscount_token VARCHAR(42),
\tPRIMARY KEY (checkpoint_id),
\tFOREIGN KEY(checkpoint_id) REFERENCES aave_v3_projection_checkpoints (id),
\tCHECK (length(gho_token_address) > 0),
\tCHECK ((v_token_id IS NULL) = (v_token_address IS NULL)),
\tCHECK (discount_rate_strategy IS NULL OR length(discount_rate_strategy) > 0),
\tCHECK (discount_token IS NULL OR length(discount_token) > 0)
);
CREATE TABLE IF NOT EXISTS aave_v3_checkpoint_users (
\tcheckpoint_id INTEGER NOT NULL,
\tuser_id INTEGER NOT NULL,
\taddress VARCHAR(42) NOT NULL,
\tgho_discount INTEGER NOT NULL,
\tstk_aave_balance VARCHAR(78),
\tPRIMARY KEY (checkpoint_id, user_id),
\tUNIQUE (checkpoint_id, address),
\tFOREIGN KEY(checkpoint_id) REFERENCES aave_v3_projection_checkpoints (id),
\tCHECK (length(address) > 0),
\tCHECK (gho_discount >= 0),
\tCHECK (stk_aave_balance IS NULL OR length(stk_aave_balance) > 0)
);";
/// The v6 -> v7 step: the checkpoint payload's restore fidelity (ADR-105 D9).
///
/// A restored checkpoint must state every field an abandoned unit may have
/// written, or the abandoned value survives recovery: the per-user e-mode and
/// isolation state, the reserve's own configuration (price source, indices,
/// rates, last update block, e-mode category), and the collateral configuration
/// the reserve's bitmap decodes into.
///
/// The two payload tables are re-created rather than altered: the payload's
/// version advanced with them, so a v6 checkpoint was already unreadable.
///
/// History only, on the same terms as [`PROJECTION_PERSISTENCE_DDL`].
const PROJECTION_CHECKPOINT_FIDELITY_DDL: &str = "\
DROP TABLE IF EXISTS aave_v3_checkpoint_assets;
DROP TABLE IF EXISTS aave_v3_checkpoint_users;
CREATE TABLE IF NOT EXISTS aave_v3_checkpoint_assets (
	checkpoint_id INTEGER NOT NULL,
	asset_id INTEGER NOT NULL,
	underlying_address VARCHAR(42) NOT NULL,
	a_token_address VARCHAR(42) NOT NULL,
	v_token_address VARCHAR(42) NOT NULL,
	a_token_revision INTEGER NOT NULL,
	v_token_revision INTEGER NOT NULL,
	e_mode_category_id INTEGER,
	price_source VARCHAR(42),
	last_update_block INTEGER,
	liquidity_index VARCHAR(78) NOT NULL DEFAULT '0',
	liquidity_rate VARCHAR(78) NOT NULL DEFAULT '0',
	borrow_index VARCHAR(78) NOT NULL DEFAULT '0',
	borrow_rate VARCHAR(78) NOT NULL DEFAULT '0',
	PRIMARY KEY (checkpoint_id, asset_id),
	FOREIGN KEY(checkpoint_id) REFERENCES aave_v3_projection_checkpoints (id),
	CHECK (length(underlying_address) > 0 AND length(a_token_address) > 0 AND length(v_token_address) > 0),
	CHECK (a_token_revision >= 0 AND v_token_revision >= 0)
);
CREATE TABLE IF NOT EXISTS aave_v3_checkpoint_users (
	checkpoint_id INTEGER NOT NULL,
	user_id INTEGER NOT NULL,
	address VARCHAR(42) NOT NULL,
	gho_discount INTEGER NOT NULL,
	stk_aave_balance VARCHAR(78),
	e_mode INTEGER NOT NULL,
	isolation_mode_collateral_asset_id INTEGER,
	isolation_mode_debt VARCHAR(78) NOT NULL,
	PRIMARY KEY (checkpoint_id, user_id),
	UNIQUE (checkpoint_id, address),
	FOREIGN KEY(checkpoint_id) REFERENCES aave_v3_projection_checkpoints (id),
	CHECK (length(address) > 0),
	CHECK (gho_discount >= 0),
	CHECK (stk_aave_balance IS NULL OR length(stk_aave_balance) > 0)
);
CREATE TABLE IF NOT EXISTS aave_v3_checkpoint_asset_configs (
	checkpoint_id INTEGER NOT NULL,
	asset_id INTEGER NOT NULL,
	ltv INTEGER NOT NULL,
	liquidation_threshold INTEGER NOT NULL,
	liquidation_bonus INTEGER NOT NULL,
	e_mode_category_id INTEGER,
	borrowing_enabled BOOLEAN NOT NULL,
	stable_borrowing_enabled BOOLEAN NOT NULL,
	flash_loan_enabled BOOLEAN NOT NULL,
	isolation_mode BOOLEAN NOT NULL,
	borrowable_in_isolation BOOLEAN NOT NULL,
	debt_ceiling VARCHAR(78),
	PRIMARY KEY (checkpoint_id, asset_id),
	FOREIGN KEY(checkpoint_id) REFERENCES aave_v3_projection_checkpoints (id)
);";

/// The v7 → v8 step: the two resolution families a checkpoint must state beside
/// the per-user and per-reserve fields - the user-to-asset collateral flags
/// (`ReserveUsedAsCollateral`) and the e-mode category definitions
/// (`EModeCategoryAdded`), both of which an abandoned branch rewrites.
///
/// History only, on the same terms as [`PROJECTION_PERSISTENCE_DDL`].
const PROJECTION_CHECKPOINT_COLLATERAL_EMODE_DDL: &str = "\
CREATE TABLE IF NOT EXISTS aave_v3_checkpoint_user_collaterals (
	checkpoint_id INTEGER NOT NULL,
	user_id INTEGER NOT NULL,
	asset_id INTEGER NOT NULL,
	enabled BOOLEAN NOT NULL,
	PRIMARY KEY (checkpoint_id, user_id, asset_id),
	FOREIGN KEY(checkpoint_id) REFERENCES aave_v3_projection_checkpoints (id)
);
CREATE TABLE IF NOT EXISTS aave_v3_checkpoint_emode_categories (
	checkpoint_id INTEGER NOT NULL,
	category_id INTEGER NOT NULL,
	label TEXT,
	ltv INTEGER NOT NULL,
	liquidation_threshold INTEGER NOT NULL,
	liquidation_bonus INTEGER NOT NULL,
	price_source VARCHAR(42),
	PRIMARY KEY (checkpoint_id, category_id),
	FOREIGN KEY(checkpoint_id) REFERENCES aave_v3_projection_checkpoints (id),
	CHECK (category_id > 0)
);";
/// The v8 → v9 step: one current run record per projection scope — the
/// cross-process updater registry of run identity, fence device+inode,
/// lifecycle and stop reason, mirrored cursor and origin, heartbeat, evidence
/// counters, continuous eligibility, terminal disposition, record origin and
/// predecessor, monotonic `record_version`, clear acknowledgement, and refused
/// request (ADR-112 D6).
///
/// The same DDL is carried by [`SCHEMA_HEAD`], so a fresh standalone file and a
/// migrated v8 file converge on one schema; the mirror is asserted in this
/// module's tests.
pub(crate) const RUN_REGISTRY_DDL: &str = "\
CREATE TABLE IF NOT EXISTS updater_run_registry (
	projection_key TEXT NOT NULL,
	database_identity TEXT NOT NULL,
	run_id INTEGER,
	writer_epoch INTEGER,
	process_id INTEGER,
	mode TEXT,
	fence_device INTEGER,
	fence_inode INTEGER,
	lifecycle TEXT NOT NULL,
	stop_reason TEXT,
	cursor INTEGER,
	cursor_hash TEXT,
	cursor_origin TEXT,
	observed_head INTEGER,
	observed_finalized INTEGER,
	heartbeat_at_ms INTEGER,
	started_at_ms INTEGER,
	stopped_at_ms INTEGER,
	evidence_rows INTEGER,
	evidence_bytes INTEGER,
	checkpoint_identity TEXT,
	continuous_eligibility TEXT,
	continuous_observed_finalized INTEGER,
	continuous_observed_at_ms INTEGER,
	last_error TEXT,
	disposition TEXT NOT NULL,
	record_origin TEXT NOT NULL,
	predecessor_run_id INTEGER,
	superseded_origin TEXT,
	record_version INTEGER NOT NULL,
	clear_ack_at_ms INTEGER,
	clear_ack_reason TEXT,
	clear_ack_record_version INTEGER,
	clear_ack_predecessor_run_id INTEGER,
	clear_ack_record_origin TEXT,
	refused_target_spec TEXT,
	refused_family TEXT,
	PRIMARY KEY (projection_key),
	CHECK (length(projection_key) > 0 AND length(database_identity) > 0),
	CHECK (mode IS NULL OR mode IN ('backfill', 'continuous')),
	CHECK ((run_id IS NULL) = (writer_epoch IS NULL)),
	CHECK (run_id IS NULL OR (process_id IS NOT NULL AND mode IS NOT NULL)),
	CHECK ((fence_device IS NULL) = (fence_inode IS NULL)),
	CHECK (record_origin IN ('run_owned', 'diagnostic')),
	CHECK (record_origin = 'run_owned' OR (run_id IS NULL AND process_id IS NULL AND mode IS NULL)),
	CHECK (lifecycle IN ('starting', 'catching_up', 'following', 'recovering', 'paused', 'stopping', 'stopped', 'failed')),
	CHECK (stop_reason IS NULL OR stop_reason IN ('target_complete', 'already_advanced', 'administrative_stop', 'observation_exhausted', 'finalized_observation_failed', 'anchor_unavailable', 'continuous_reset_required', 'target_above_allowed_ceiling', 'mode_mismatch', 'reset_required', 'cursor_moved', 'finalized_unsupported', 'observation_unavailable', 'fence_compromised', 'internal_failure', 'follow_phase_owed')),
	CHECK (cursor_origin IS NULL OR cursor_origin IN ('cold_boot', 'forward', 'continuous', 'unknown')),
	CHECK (continuous_eligibility IS NULL OR continuous_eligibility IN ('not_evaluated', 'eligible', 'continuous_reset_required')),
	CHECK (disposition IN ('clean', 'retryable', 'operator_action_required', 'intervention_required')),
	CHECK (superseded_origin IS NULL OR superseded_origin IN ('run_owned', 'diagnostic')),
	CHECK (record_version >= 1),
	CHECK ((clear_ack_at_ms IS NULL) = (clear_ack_reason IS NULL)),
	CHECK ((clear_ack_at_ms IS NULL) = (clear_ack_record_version IS NULL)),
	CHECK (clear_ack_record_origin IS NULL OR clear_ack_record_origin IN ('run_owned', 'diagnostic'))
);";

/// The v15 → v16 step: the operator's cancel gets its own stored discriminator,
/// so a run that stopped on a cancel and a run whose chunk cap landed short state
/// different causes instead of sharing `administrative_stop`.
///
/// SQLite cannot widen a `CHECK`, so the registry is rebuilt under the head's own
/// DDL and the rows are copied across verbatim: the terminal fact of every run a
/// v15 file recorded survives the upgrade untouched.
const CANCELLED_STOP_REASON_DDL: &str = "\
ALTER TABLE updater_run_registry RENAME TO updater_run_registry_v15;
CREATE TABLE IF NOT EXISTS updater_run_registry (
	projection_key TEXT NOT NULL,
	database_identity TEXT NOT NULL,
	run_id INTEGER,
	writer_epoch INTEGER,
	process_id INTEGER,
	mode TEXT,
	fence_device INTEGER,
	fence_inode INTEGER,
	lifecycle TEXT NOT NULL,
	stop_reason TEXT,
	cursor INTEGER,
	cursor_hash TEXT,
	cursor_origin TEXT,
	observed_head INTEGER,
	observed_finalized INTEGER,
	heartbeat_at_ms INTEGER,
	started_at_ms INTEGER,
	stopped_at_ms INTEGER,
	evidence_rows INTEGER,
	evidence_bytes INTEGER,
	checkpoint_identity TEXT,
	continuous_eligibility TEXT,
	continuous_observed_finalized INTEGER,
	continuous_observed_at_ms INTEGER,
	last_error TEXT,
	disposition TEXT NOT NULL,
	record_origin TEXT NOT NULL,
	predecessor_run_id INTEGER,
	superseded_origin TEXT,
	record_version INTEGER NOT NULL,
	clear_ack_at_ms INTEGER,
	clear_ack_reason TEXT,
	clear_ack_record_version INTEGER,
	clear_ack_predecessor_run_id INTEGER,
	clear_ack_record_origin TEXT,
	refused_target_spec TEXT,
	refused_family TEXT,
	PRIMARY KEY (projection_key),
	CHECK (length(projection_key) > 0 AND length(database_identity) > 0),
	CHECK (mode IS NULL OR mode IN ('backfill', 'continuous')),
	CHECK ((run_id IS NULL) = (writer_epoch IS NULL)),
	CHECK (run_id IS NULL OR (process_id IS NOT NULL AND mode IS NOT NULL)),
	CHECK ((fence_device IS NULL) = (fence_inode IS NULL)),
	CHECK (record_origin IN ('run_owned', 'diagnostic')),
	CHECK (record_origin = 'run_owned' OR (run_id IS NULL AND process_id IS NULL AND mode IS NULL)),
	CHECK (lifecycle IN ('starting', 'catching_up', 'following', 'recovering', 'paused', 'stopping', 'stopped', 'failed')),
	CHECK (stop_reason IS NULL OR stop_reason IN ('target_complete', 'already_advanced', 'cancelled', 'administrative_stop', 'observation_exhausted', 'finalized_observation_failed', 'anchor_unavailable', 'continuous_reset_required', 'target_above_allowed_ceiling', 'mode_mismatch', 'reset_required', 'cursor_moved', 'finalized_unsupported', 'observation_unavailable', 'fence_compromised', 'internal_failure', 'follow_phase_owed')),
	CHECK (cursor_origin IS NULL OR cursor_origin IN ('cold_boot', 'forward', 'continuous', 'unknown')),
	CHECK (continuous_eligibility IS NULL OR continuous_eligibility IN ('not_evaluated', 'eligible', 'continuous_reset_required')),
	CHECK (disposition IN ('clean', 'retryable', 'operator_action_required', 'intervention_required')),
	CHECK (superseded_origin IS NULL OR superseded_origin IN ('run_owned', 'diagnostic')),
	CHECK (record_version >= 1),
	CHECK ((clear_ack_at_ms IS NULL) = (clear_ack_reason IS NULL)),
	CHECK ((clear_ack_at_ms IS NULL) = (clear_ack_record_version IS NULL)),
	CHECK (clear_ack_record_origin IS NULL OR clear_ack_record_origin IN ('run_owned', 'diagnostic'))
);
INSERT INTO updater_run_registry SELECT * FROM updater_run_registry_v15;
DROP TABLE updater_run_registry_v15;";

/// The v25 → v26 step: ordinary writer contention (`MarketHeld` / `StaleWriter`)
/// gets its own stored discriminator instead of borrowing `anchor_unavailable`.
///
/// SQLite cannot widen a `CHECK`, so the registry is rebuilt under the head's
/// own DDL and the rows are copied across verbatim.
const CONTENTION_STOP_REASON_DDL: &str = "\
PRAGMA legacy_alter_table = ON;
ALTER TABLE updater_run_registry RENAME TO updater_run_registry_v25;
CREATE TABLE IF NOT EXISTS updater_run_registry (
	projection_key TEXT NOT NULL,
	database_identity TEXT NOT NULL,
	run_id INTEGER,
	writer_epoch INTEGER,
	process_id INTEGER,
	mode TEXT,
	fence_device INTEGER,
	fence_inode INTEGER,
	lifecycle TEXT NOT NULL,
	stop_reason TEXT,
	cursor INTEGER,
	cursor_hash TEXT,
	cursor_origin TEXT,
	observed_head INTEGER,
	observed_finalized INTEGER,
	heartbeat_at_ms INTEGER,
	started_at_ms INTEGER,
	stopped_at_ms INTEGER,
	evidence_rows INTEGER,
	evidence_bytes INTEGER,
	checkpoint_identity TEXT,
	continuous_eligibility TEXT,
	continuous_observed_finalized INTEGER,
	continuous_observed_at_ms INTEGER,
	last_error TEXT,
	disposition TEXT NOT NULL,
	record_origin TEXT NOT NULL,
	predecessor_run_id INTEGER,
	superseded_origin TEXT,
	record_version INTEGER NOT NULL,
	clear_ack_at_ms INTEGER,
	clear_ack_reason TEXT,
	clear_ack_record_version INTEGER,
	clear_ack_predecessor_run_id INTEGER,
	clear_ack_record_origin TEXT,
	refused_target_spec TEXT,
	refused_family TEXT,
	PRIMARY KEY (projection_key),
	CHECK (length(projection_key) > 0 AND length(database_identity) > 0),
	CHECK (mode IS NULL OR mode IN ('backfill', 'continuous')),
	CHECK ((run_id IS NULL) = (writer_epoch IS NULL)),
	CHECK (run_id IS NULL OR (process_id IS NOT NULL AND mode IS NOT NULL)),
	CHECK ((fence_device IS NULL) = (fence_inode IS NULL)),
	CHECK (record_origin IN ('run_owned', 'diagnostic')),
	CHECK (record_origin = 'run_owned' OR (run_id IS NULL AND process_id IS NULL AND mode IS NULL)),
	CHECK (lifecycle IN ('starting', 'catching_up', 'following', 'recovering', 'paused', 'stopping', 'stopped', 'failed')),
	CHECK (stop_reason IS NULL OR stop_reason IN ('target_complete', 'already_advanced', 'cancelled', 'administrative_stop', 'observation_exhausted', 'finalized_observation_failed', 'anchor_unavailable', 'contention_lost', 'continuous_reset_required', 'target_above_allowed_ceiling', 'mode_mismatch', 'reset_required', 'cursor_moved', 'finalized_unsupported', 'observation_unavailable', 'fence_compromised', 'internal_failure', 'follow_phase_owed')),
	CHECK (cursor_origin IS NULL OR cursor_origin IN ('cold_boot', 'forward', 'continuous', 'unknown')),
	CHECK (continuous_eligibility IS NULL OR continuous_eligibility IN ('not_evaluated', 'eligible', 'continuous_reset_required')),
	CHECK (disposition IN ('clean', 'retryable', 'operator_action_required', 'intervention_required')),
	CHECK (superseded_origin IS NULL OR superseded_origin IN ('run_owned', 'diagnostic')),
	CHECK (record_version >= 1),
	CHECK ((clear_ack_at_ms IS NULL) = (clear_ack_reason IS NULL)),
	CHECK ((clear_ack_at_ms IS NULL) = (clear_ack_record_version IS NULL)),
	CHECK (clear_ack_record_origin IS NULL OR clear_ack_record_origin IN ('run_owned', 'diagnostic'))
);
INSERT INTO updater_run_registry SELECT * FROM updater_run_registry_v25;
DROP TABLE updater_run_registry_v25;
PRAGMA legacy_alter_table = OFF;";

/// The v3 → v4 step: the per-market Projection cursor, the canonical delta
/// journal, the generation relationships, and the block/transaction identities
/// they reference (ADR-105 D7, D8).
///
/// History only: v11 drops every table this step creates, so a file replaying the
/// registry from scratch converges on the schema head all the same. The DDL is
/// kept verbatim because a v4-stamped database must still reach the head from
/// here.
const PROJECTION_PERSISTENCE_DDL: &str = "\
CREATE TABLE IF NOT EXISTS aave_v3_block_anchors (
\tchain_id INTEGER NOT NULL,
\tblock_number INTEGER NOT NULL,
\tblock_hash VARCHAR(66) NOT NULL,
\tparent_hash VARCHAR(66) NOT NULL,
\tPRIMARY KEY (chain_id, block_hash),
\tUNIQUE (chain_id, block_hash, block_number, parent_hash),
\tCHECK (block_number >= 0),
\tCHECK (substr(block_hash, 1, 2) = '0x' AND length(block_hash) = 66),
\tCHECK (substr(parent_hash, 1, 2) = '0x' AND length(parent_hash) = 66),
\tCHECK (block_hash <> parent_hash)
);
CREATE TABLE IF NOT EXISTS aave_v3_delta_journal (
\tid INTEGER NOT NULL,
\tmarket_id INTEGER NOT NULL,
\tsequence INTEGER NOT NULL,
\tposition_ordinal INTEGER NOT NULL,
\tchain_id INTEGER NOT NULL,
\tblock_number INTEGER NOT NULL,
\tblock_hash VARCHAR(66) NOT NULL,
\tparent_hash VARCHAR(66) NOT NULL,
\ttx_hash VARCHAR(66) NOT NULL,
\ttx_index INTEGER NOT NULL,
\tlog_index INTEGER NOT NULL,
\tgeneration_id INTEGER,
\tencoding_version TEXT NOT NULL,
\tdelta_encoding TEXT NOT NULL,
\tPRIMARY KEY (id),
\tUNIQUE (market_id, sequence),
\tUNIQUE (market_id, chain_id, tx_hash, log_index, position_ordinal),
\tFOREIGN KEY (market_id) REFERENCES aave_v3_markets (id),
\tFOREIGN KEY (chain_id, block_hash, block_number, parent_hash) REFERENCES aave_v3_block_anchors (chain_id, block_hash, block_number, parent_hash),
\tFOREIGN KEY (chain_id, tx_hash, block_hash, tx_index) REFERENCES aave_v3_transaction_anchors (chain_id, tx_hash, block_hash, tx_index),
\tFOREIGN KEY (market_id, generation_id) REFERENCES aave_v3_generations (market_id, id),
\tCHECK (sequence > 0 AND position_ordinal > 0),
\tCHECK (block_number >= 0 AND tx_index >= 0 AND log_index >= 0),
\tCHECK (length(encoding_version) > 0 AND length(delta_encoding) > 0)
);
CREATE TABLE IF NOT EXISTS aave_v3_generations (
\tid INTEGER NOT NULL,
\tmarket_id INTEGER NOT NULL,
\tentity TEXT NOT NULL,
\tactivation_kind TEXT NOT NULL,
\trevision INTEGER,
\tchain_id INTEGER,
\tblock_number INTEGER,
\tblock_hash VARCHAR(66),
\tparent_hash VARCHAR(66),
\ttx_hash VARCHAR(66),
\ttx_index INTEGER,
\tlog_index INTEGER,
\tPRIMARY KEY (id),
\tUNIQUE (market_id, id),
\tUNIQUE (market_id, entity, activation_kind, revision, chain_id, block_hash, tx_hash, log_index),
\tFOREIGN KEY (market_id) REFERENCES aave_v3_markets (id),
\tCHECK (activation_kind IN ('seed', 'event')),
\tCHECK (length(entity) > 0),
\tCHECK (revision IS NULL OR revision >= 0),
\tCHECK ((activation_kind = 'seed' AND chain_id IS NULL AND block_number IS NULL AND block_hash IS NULL AND parent_hash IS NULL AND tx_hash IS NULL AND tx_index IS NULL AND log_index IS NULL) OR (activation_kind = 'event' AND chain_id IS NOT NULL AND block_number IS NOT NULL AND block_hash IS NOT NULL AND parent_hash IS NOT NULL AND tx_hash IS NOT NULL AND tx_index IS NOT NULL AND log_index IS NOT NULL))
);
CREATE TABLE IF NOT EXISTS aave_v3_projection_cursors (
\tmarket_id INTEGER NOT NULL,
\tchain_id INTEGER NOT NULL,
\tblock_number INTEGER NOT NULL,
\tblock_hash VARCHAR(66) NOT NULL,
\tparent_hash VARCHAR(66) NOT NULL,
\ttx_hash VARCHAR(66) NOT NULL,
\ttx_index INTEGER NOT NULL,
\tlog_index INTEGER NOT NULL,
\tjournal_sequence INTEGER NOT NULL,
\trange_end_block INTEGER NOT NULL,
\tPRIMARY KEY (market_id),
\tFOREIGN KEY (market_id) REFERENCES aave_v3_markets (id),
\tFOREIGN KEY (chain_id, block_hash, block_number, parent_hash) REFERENCES aave_v3_block_anchors (chain_id, block_hash, block_number, parent_hash),
\tFOREIGN KEY (chain_id, tx_hash, block_hash, tx_index) REFERENCES aave_v3_transaction_anchors (chain_id, tx_hash, block_hash, tx_index),
\tFOREIGN KEY (market_id, journal_sequence) REFERENCES aave_v3_delta_journal (market_id, sequence),
\tCHECK (journal_sequence > 0),
\tCHECK (block_number >= 0 AND tx_index >= 0 AND log_index >= 0),
\tCHECK (range_end_block >= block_number)
);
CREATE TABLE IF NOT EXISTS aave_v3_transaction_anchors (
\tchain_id INTEGER NOT NULL,
\ttx_hash VARCHAR(66) NOT NULL,
\tblock_hash VARCHAR(66) NOT NULL,
\ttx_index INTEGER NOT NULL,
\tPRIMARY KEY (chain_id, tx_hash),
\tUNIQUE (chain_id, tx_hash, block_hash, tx_index),
\tUNIQUE (chain_id, block_hash, tx_index),
\tFOREIGN KEY (chain_id, block_hash) REFERENCES aave_v3_block_anchors (chain_id, block_hash),
\tCHECK (tx_index >= 0),
\tCHECK (substr(tx_hash, 1, 2) = '0x' AND length(tx_hash) = 66)
);
CREATE INDEX IF NOT EXISTS ix_aave_delta_journal_block ON aave_v3_delta_journal (market_id, block_number);
CREATE UNIQUE INDEX IF NOT EXISTS ix_aave_generations_event ON aave_v3_generations (market_id, entity, chain_id, tx_hash, log_index) WHERE activation_kind = 'event';
CREATE UNIQUE INDEX IF NOT EXISTS ix_aave_generations_seed ON aave_v3_generations (market_id, entity, COALESCE(revision, -1)) WHERE activation_kind = 'seed';
CREATE INDEX IF NOT EXISTS ix_aave_transaction_anchors_block ON aave_v3_transaction_anchors (chain_id, block_hash);
";

/// What the step application did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MigrationOutcome {
    /// The stamp already equaled the target — nothing was applied (idempotent
    /// second open).
    AlreadyCurrent {
        /// The current stamp.
        schema_version: u32,
    },
    /// Pending steps were applied in order, each in its own transaction.
    Applied {
        /// The stamp before the run (`0` for a fresh file).
        from: u32,
        /// The stamp after the run (`== target`).
        to: u32,
    },
}

/// Apply the pending forward-only steps up to `target`, under the ADR-052 D2
/// version-lock (see the module docs for the mechanism verdict).
///
/// Steps are selected by [`MigrationStep::version`] for every version in
/// `(stamp, target]`, applied in ascending order, each inside its own
/// transaction with the stamp advanced before the commit. A step failure rolls
/// back only that step and leaves the stamp at the last-good version.
///
/// # Errors
///
/// - [`DbError::SchemaAhead`] when the stamp is NEWER than `target` (the
///   binary is older than the database) — nothing is written;
/// - [`DbError::MissingMigrationStep`] when the registry has a gap;
/// - [`DbError::MigrationStepFailed`] when a step's SQL fails;
/// - [`DbError::Sqlite`] on a connection/query failure.
pub(crate) fn apply_forward_migrations(
    conn: &Connection,
    steps: &[MigrationStep],
    target: u32,
) -> Result<MigrationOutcome, DbError> {
    let current = read_schema_version(conn)?;

    if current > target {
        // Refuse-newer is a hard halt (ADR-052 D2) — never a warning, and
        // critically never a write-ahead. `read_schema_version` wrote nothing.
        return Err(DbError::SchemaAhead {
            db: current,
            binary: target,
        });
    }
    if current == target {
        return Ok(MigrationOutcome::AlreadyCurrent {
            schema_version: current,
        });
    }

    // A schema step is the documented `SQLite` exception to foreign-key
    // enforcement: `PRAGMA foreign_keys` is a no-op inside a transaction, so the
    // guard is set here — outside every per-step transaction — and restored to the
    // caller's own setting before this function returns on EITHER path. A step that
    // rebuilds a referenced table (a CHECK `SQLite` cannot alter in place) would
    // otherwise fail its own `DROP` against the children that still name the parent;
    // leaving the guard off after a failed step would mask every later foreign-key
    // violation on a connection the caller still owns.
    let enforced = conn.query_row("PRAGMA foreign_keys", [], |row| row.get::<_, i64>(0))? != 0;
    if enforced {
        conn.execute_batch("PRAGMA foreign_keys = OFF;")?;
    }
    let applied = apply_steps(conn, steps, current, target);
    if enforced {
        conn.execute_batch("PRAGMA foreign_keys = ON;")?;
    }
    applied
}

/// The step loop [`apply_forward_migrations`] runs under its foreign-key guard.
fn apply_steps(
    conn: &Connection,
    steps: &[MigrationStep],
    current: u32,
    target: u32,
) -> Result<MigrationOutcome, DbError> {
    for version in (current + 1)..=target {
        let step = steps
            .iter()
            .find(|s| s.version == version)
            .ok_or(DbError::MissingMigrationStep { version })?;
        // `unchecked_transaction` borrows `&Connection`; the tx is rolled back
        // if it is dropped without committing (error path below).
        let tx = conn.unchecked_transaction()?;
        step.body
            .apply(&tx)
            .map_err(|cause| DbError::MigrationStepFailed {
                version,
                name: step.name,
                at: version - 1,
                cause,
            })?;
        write_schema_version(&tx, version)?;
        tx.commit()?;
    }

    Ok(MigrationOutcome::Applied {
        from: current,
        to: target,
    })
}

/// Apply the production [`RUST_MIGRATIONS`] registry up to
/// [`RUST_SCHEMA_VERSION`]. The entry point the explicit upgrade
/// ([`crate::ops::upgrade_database`]) calls — its only caller — under the
/// maintenance fence; an ordinary open never applies steps (ADR-112 D11).
///
/// # Errors
///
/// As [`apply_forward_migrations`].
pub(crate) fn apply_rust_migrations(conn: &Connection) -> Result<MigrationOutcome, DbError> {
    apply_forward_migrations(conn, RUST_MIGRATIONS, RUST_SCHEMA_VERSION)
}

/// Read the [`SCHEMA_VERSION_TABLE`] stamp, `0` when the table (or its row) is
/// absent — i.e. a fresh Rust-owned file that has not been stamped yet.
fn read_schema_version(conn: &Connection) -> Result<u32, DbError> {
    if !table_exists(conn, SCHEMA_VERSION_TABLE)? {
        return Ok(0);
    }
    let raw: Option<i64> = conn
        .query_row(
            &format!("SELECT schema_version FROM {SCHEMA_VERSION_TABLE} LIMIT 1"),
            [],
            |row| row.get(0),
        )
        .optional()?;
    match raw {
        None => Ok(0),
        Some(v) => u32::try_from(v)
            .map_err(|_| DbError::Decode(format!("schema version out of range: {v}"))),
    }
}

/// Create the stamp table if absent and set it to `version` (single-row
/// `DELETE` + `INSERT`, mirroring [`crate::migrate`]'s private stamper).
fn write_schema_version(conn: &Connection, version: u32) -> Result<(), DbError> {
    conn.execute_batch(&format!(
        "CREATE TABLE IF NOT EXISTS {SCHEMA_VERSION_TABLE} (schema_version INTEGER NOT NULL);\n\
         DELETE FROM {SCHEMA_VERSION_TABLE};"
    ))?;
    conn.execute(
        &format!("INSERT INTO {SCHEMA_VERSION_TABLE} (schema_version) VALUES (?1)"),
        rusqlite::params![i64::from(version)],
    )?;
    Ok(())
}

/// Returns `true` if a table named `name` exists in `conn`'s `sqlite_master`.
fn table_exists(conn: &Connection, name: &str) -> Result<bool, DbError> {
    let exists: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
        rusqlite::params![name],
        |row| row.get(0),
    )?;
    Ok(exists > 0)
}

/// Materialize the retired projection tables a pre-v11 database carries, exactly
/// as steps 4-8 declared them.
///
/// A schema head past v11 no longer creates them, so a test that needs a
/// v4-to-v10-shaped file states them directly instead of rewinding the head.
#[cfg(test)]
pub(crate) fn install_legacy_projection_schema(conn: &Connection) -> rusqlite::Result<()> {
    for ddl in [
        PROJECTION_PERSISTENCE_DDL,
        PROJECTION_CHECKPOINTS_DDL,
        PROJECTION_CHECKPOINT_RESUME_DDL,
        PROJECTION_CHECKPOINT_FIDELITY_DDL,
        PROJECTION_CHECKPOINT_COLLATERAL_EMODE_DDL,
    ] {
        conn.execute_batch(ddl)?;
    }
    Ok(())
}

#[cfg(test)]
#[expect(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use crate::maintenance::MaintenanceGuard;
    use crate::migrate::{ensure_schema_at_open, SchemaState};
    use crate::ops::{upgrade_database, UpgradeOutcome};
    use crate::schema::{table, SCHEMA_HEAD};
    use crate::sync::cursor_migration::RETIRED_PROJECTION_TABLES;
    use std::path::Path;

    /// Synthetic three-step registry. Step 3 inserts into the table step 2
    /// creates, so a correct run proves ordering (step 3 would fail if applied
    /// before step 2).
    const SYNTH: &[MigrationStep] = &[
        MigrationStep {
            version: 1,
            name: "base",
            body: MigrationBody::Sql("CREATE TABLE base (x INTEGER);"),
        },
        MigrationStep {
            version: 2,
            name: "add_b",
            body: MigrationBody::Sql("CREATE TABLE b (x INTEGER);"),
        },
        MigrationStep {
            version: 3,
            name: "seed_b",
            body: MigrationBody::Sql("INSERT INTO b (x) VALUES (42);"),
        },
    ];

    fn stamp(conn: &Connection) -> u32 {
        read_schema_version(conn).unwrap()
    }

    fn seed_at_one(conn: &Connection) {
        conn.execute_batch("CREATE TABLE base (x INTEGER);")
            .unwrap();
        write_schema_version(conn, 1).unwrap();
    }

    #[test]
    fn fresh_applies_all_steps_and_stamps_target() {
        let conn = Connection::open_in_memory().unwrap();
        let out = apply_forward_migrations(&conn, SYNTH, 3).unwrap();
        assert_eq!(out, MigrationOutcome::Applied { from: 0, to: 3 });
        assert_eq!(stamp(&conn), 3);
        for t in ["base", "b"] {
            assert!(table_exists(&conn, t).unwrap(), "{t} should exist");
        }
        let seeded: i64 = conn
            .query_row("SELECT COUNT(*) FROM b", [], |r| r.get(0))
            .unwrap();
        assert_eq!(seeded, 1, "step 3 ran after step 2 created b");
    }

    #[test]
    fn behind_applies_pending_steps_in_order() {
        let conn = Connection::open_in_memory().unwrap();
        seed_at_one(&conn);
        let out = apply_forward_migrations(&conn, SYNTH, 3).unwrap();
        assert_eq!(out, MigrationOutcome::Applied { from: 1, to: 3 });
        assert_eq!(stamp(&conn), 3);
        // ordering proof: the seed row exists, so step 2 preceded step 3
        let seeded: i64 = conn
            .query_row("SELECT COUNT(*) FROM b", [], |r| r.get(0))
            .unwrap();
        assert_eq!(seeded, 1);
    }

    #[test]
    fn second_open_applies_nothing() {
        let conn = Connection::open_in_memory().unwrap();
        apply_forward_migrations(&conn, SYNTH, 3).unwrap();
        let out = apply_forward_migrations(&conn, SYNTH, 3).unwrap();
        assert_eq!(out, MigrationOutcome::AlreadyCurrent { schema_version: 3 });
        // idempotent: no duplicate seed row
        let seeded: i64 = conn
            .query_row("SELECT COUNT(*) FROM b", [], |r| r.get(0))
            .unwrap();
        assert_eq!(seeded, 1);
    }

    #[test]
    fn ahead_stamp_refuses_with_exact_text_and_writes_nothing() {
        let conn = Connection::open_in_memory().unwrap();
        seed_at_one(&conn);
        write_schema_version(&conn, 5).unwrap();

        let err = apply_forward_migrations(&conn, SYNTH, 3).unwrap_err();
        assert_eq!(
            format!("{err}"),
            "the binary is older than the database (schema 5 > binary 3)"
        );
        // no silent write-ahead: the ahead stamp is untouched
        assert_eq!(stamp(&conn), 5);
    }

    fn enforcement(conn: &Connection) -> i64 {
        conn.query_row("PRAGMA foreign_keys", [], |row| row.get(0))
            .unwrap()
    }

    const FK_POISON: &[MigrationStep] = &[
        MigrationStep {
            version: 1,
            name: "base",
            body: MigrationBody::Sql("CREATE TABLE base (x INTEGER);"),
        },
        MigrationStep {
            version: 2,
            name: "poison",
            body: MigrationBody::Sql("SYNTAX ERROR;"),
        },
    ];

    #[test]
    fn the_foreign_key_guard_restores_the_callers_setting_on_both_paths() {
        let failed = Connection::open_in_memory().unwrap();
        failed.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
        assert_eq!(enforcement(&failed), 1);
        assert!(apply_forward_migrations(&failed, FK_POISON, 2).is_err());
        assert_eq!(
            enforcement(&failed),
            1,
            "a failed step leaves the caller's enforcement exactly as it found it"
        );
        assert_eq!(stamp(&failed), 1, "the last good step's stamp stands");

        let applied = Connection::open_in_memory().unwrap();
        applied.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
        apply_forward_migrations(&applied, SYNTH, 3).unwrap();
        assert_eq!(enforcement(&applied), 1, "a successful run restores it too");

        let unenforced = Connection::open_in_memory().unwrap();
        unenforced
            .execute_batch("PRAGMA foreign_keys = OFF;")
            .unwrap();
        assert_eq!(enforcement(&unenforced), 0);
        apply_forward_migrations(&unenforced, SYNTH, 3).unwrap();
        assert_eq!(
            enforcement(&unenforced),
            0,
            "a caller that never opted in is never switched on"
        );
    }

    #[test]
    fn failed_step_rolls_back_to_last_good_stamp() {
        const POISON: &[MigrationStep] = &[
            MigrationStep {
                version: 1,
                name: "base",
                body: MigrationBody::Sql("CREATE TABLE base (x INTEGER);"),
            },
            MigrationStep {
                version: 2,
                name: "add_b",
                body: MigrationBody::Sql("CREATE TABLE b (x INTEGER);"),
            },
            MigrationStep {
                version: 3,
                name: "poison",
                body: MigrationBody::Sql("SYNTAX ERROR;"),
            },
        ];
        let conn = Connection::open_in_memory().unwrap();
        seed_at_one(&conn);

        let err = apply_forward_migrations(&conn, POISON, 3).unwrap_err();
        match err {
            DbError::MigrationStepFailed {
                version, name, at, ..
            } => {
                assert_eq!(version, 3);
                assert_eq!(name, "poison");
                assert_eq!(at, 2, "error names the last-good stamp");
            }
            other => panic!("expected MigrationStepFailed, got {other:?}"),
        }
        // step 2 committed (its own transaction), step 3 rolled back, stamp at 2
        assert_eq!(stamp(&conn), 2);
        assert!(table_exists(&conn, "b").unwrap());
        let seeded: i64 = conn
            .query_row("SELECT COUNT(*) FROM b", [], |r| r.get(0))
            .unwrap();
        assert_eq!(seeded, 0, "poisoned step left no row");
    }

    #[test]
    fn missing_registry_step_refuses() {
        // registry skips version 2 → the gap must be refused, not skipped
        const GAPPY: &[MigrationStep] = &[
            MigrationStep {
                version: 1,
                name: "base",
                body: MigrationBody::Sql("CREATE TABLE base (x INTEGER);"),
            },
            MigrationStep {
                version: 3,
                name: "c",
                body: MigrationBody::Sql("CREATE TABLE c (x INTEGER);"),
            },
        ];
        let conn = Connection::open_in_memory().unwrap();
        let err = apply_forward_migrations(&conn, GAPPY, 3).unwrap_err();
        assert!(matches!(err, DbError::MissingMigrationStep { version: 2 }));
        // step 1 committed, stamp at 1 — no silent gap-jump
        assert_eq!(stamp(&conn), 1);
    }

    #[test]
    fn production_registry_is_contiguous_and_matches_const() {
        for (i, step) in RUST_MIGRATIONS.iter().enumerate() {
            assert_eq!(
                step.version,
                u32::try_from(i + 1).unwrap(),
                "registry must be contiguous from 1"
            );
        }
        assert_eq!(
            RUST_MIGRATIONS.last().unwrap().version,
            RUST_SCHEMA_VERSION,
            "production registry tip must equal RUST_SCHEMA_VERSION"
        );
    }

    #[test]
    fn apply_rust_migrations_creates_full_schema_at_current() {
        let conn = Connection::open_in_memory().unwrap();
        let out = apply_rust_migrations(&conn).unwrap();
        assert_eq!(
            out,
            MigrationOutcome::Applied {
                from: 0,
                to: RUST_SCHEMA_VERSION
            }
        );
        assert_eq!(stamp(&conn), RUST_SCHEMA_VERSION);
        for t in [
            table::EXCHANGES,
            table::ERC20_TOKENS,
            table::POOLS,
            table::LIQUIDITY_POSITIONS,
        ] {
            assert!(table_exists(&conn, t).unwrap(), "{t} should exist");
        }
        // second open is a no-op
        assert_eq!(
            apply_rust_migrations(&conn).unwrap(),
            MigrationOutcome::AlreadyCurrent {
                schema_version: RUST_SCHEMA_VERSION
            }
        );
    }

    // ── the open gate refuses an unmigrated file (ADR-112 D11) ──────

    /// The connection factory the open paths pass — mirrors
    /// `pragma::apply_open_pragmas`.
    fn primed(path: &Path) -> Result<Connection, DbError> {
        let conn = Connection::open(path)?;
        crate::pragma::apply_open_pragmas(&conn)?;
        Ok(conn)
    }

    /// A Rust-owned file stamped at `stamp`: a fresh-standalone `ensure_schema`
    /// applies the full DDL + the private stamp, then the stamp is overwritten
    /// to simulate a DB produced by an older (or newer) binary.
    fn rust_owned_file_at(path: &Path, stamp: u32) {
        let conn = Connection::open(path).unwrap();
        crate::migrate::ensure_schema(&conn).unwrap();
        conn.execute_batch(&format!(
            "DELETE FROM {SCHEMA_VERSION_TABLE}; \
             INSERT INTO {SCHEMA_VERSION_TABLE} (schema_version) VALUES ({stamp});"
        ))
        .unwrap();
    }

    fn stamp_in(path: &Path) -> u32 {
        let conn = Connection::open(path).unwrap();
        read_schema_version(&conn).unwrap()
    }

    #[test]
    fn open_of_a_stale_rust_owned_db_refuses_migration_required() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stale.db");
        rust_owned_file_at(&path, RUST_SCHEMA_VERSION - 1);

        let err = ensure_schema_at_open(&path, false, primed).unwrap_err();
        assert!(
            matches!(
                err,
                DbError::MigrationRequired { current, required }
                    if current == RUST_SCHEMA_VERSION - 1 && required == RUST_SCHEMA_VERSION
            ),
            "an ordinary open must refuse an unmigrated file, got {err:?}"
        );
        assert_eq!(
            stamp_in(&path),
            RUST_SCHEMA_VERSION - 1,
            "the refusing open wrote nothing"
        );
    }

    #[test]
    fn open_ahead_stamp_refuses_with_exact_text_and_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ahead.db");
        rust_owned_file_at(&path, RUST_SCHEMA_VERSION + 1);

        let err = ensure_schema_at_open(&path, false, primed).unwrap_err();
        assert_eq!(
            format!("{err}"),
            format!(
                "the binary is older than the database (schema {} > binary {RUST_SCHEMA_VERSION})",
                RUST_SCHEMA_VERSION + 1
            )
        );
        assert_eq!(
            stamp_in(&path),
            RUST_SCHEMA_VERSION + 1,
            "no silent write-ahead"
        );
    }

    #[test]
    fn open_at_the_current_stamp_is_the_steady_state() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("current.db");
        rust_owned_file_at(&path, RUST_SCHEMA_VERSION);

        let (_conn, state) = ensure_schema_at_open(&path, false, primed).unwrap();
        assert_eq!(
            state,
            SchemaState::RustOwned {
                schema_version: RUST_SCHEMA_VERSION
            }
        );
    }

    #[test]
    fn explicit_upgrade_migrates_the_stale_file_then_open_succeeds() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("upgrade.db");
        rust_owned_file_at(&path, RUST_SCHEMA_VERSION - 1);

        assert_eq!(
            upgrade_database(&MaintenanceGuard::acquire(&path).unwrap()).unwrap(),
            UpgradeOutcome::Migrated {
                from: RUST_SCHEMA_VERSION - 1,
                to: RUST_SCHEMA_VERSION,
            }
        );
        assert_eq!(stamp_in(&path), RUST_SCHEMA_VERSION);

        let (_conn, state) = ensure_schema_at_open(&path, false, primed).unwrap();
        assert_eq!(
            state,
            SchemaState::RustOwned {
                schema_version: RUST_SCHEMA_VERSION
            }
        );
    }

    #[test]
    fn public_open_paths_refuse_ahead_and_serve_current() {
        let dir = tempfile::tempdir().unwrap();

        let current = dir.path().join("current.db");
        rust_owned_file_at(&current, RUST_SCHEMA_VERSION);
        let (_db, state) = crate::connection::DegenbotDb::open(&current).unwrap();
        assert_eq!(
            state,
            SchemaState::RustOwned {
                schema_version: RUST_SCHEMA_VERSION
            }
        );
        let (_held, state) = crate::held_read::HeldRead::open(&current).unwrap();
        assert_eq!(
            state,
            SchemaState::RustOwned {
                schema_version: RUST_SCHEMA_VERSION
            }
        );

        // ahead → both public open paths refuse with SchemaAhead, never writing.
        let ahead = dir.path().join("ahead.db");
        rust_owned_file_at(&ahead, RUST_SCHEMA_VERSION + 1);
        assert!(matches!(
            crate::connection::DegenbotDb::open(&ahead),
            Err(DbError::SchemaAhead { db, binary })
                if db == RUST_SCHEMA_VERSION + 1 && binary == RUST_SCHEMA_VERSION
        ));
        assert!(matches!(
            crate::held_read::HeldRead::open(&ahead),
            Err(DbError::SchemaAhead { .. })
        ));
        assert_eq!(stamp_in(&ahead), RUST_SCHEMA_VERSION + 1);

        // behind → both public open paths refuse with MigrationRequired.
        let behind = dir.path().join("behind.db");
        rust_owned_file_at(&behind, RUST_SCHEMA_VERSION - 1);
        assert!(matches!(
            crate::connection::DegenbotDb::open(&behind),
            Err(DbError::MigrationRequired { current, required })
                if current == RUST_SCHEMA_VERSION - 1 && required == RUST_SCHEMA_VERSION
        ));
        assert!(matches!(
            crate::held_read::HeldRead::open(&behind),
            Err(DbError::MigrationRequired { .. })
        ));
        assert_eq!(stamp_in(&behind), RUST_SCHEMA_VERSION - 1);
    }

    #[test]
    fn healed_db_open_runs_the_gate_as_already_current() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("heal.db");
        crate::ops::create_new_database(&path).unwrap();

        // Production target: the open entry heals, then the gate runs on the
        // healed DB. The heal stamps RUST_SCHEMA_VERSION, so it is a no-op.
        let (conn, state) = crate::migrate::ensure_schema_at_open(&path, true, primed).unwrap();
        assert_eq!(
            state,
            SchemaState::RustOwned {
                schema_version: RUST_SCHEMA_VERSION
            }
        );
        assert_eq!(read_schema_version(&conn).unwrap(), RUST_SCHEMA_VERSION);
        drop(conn);

        // A fresh probe confirms no pending work on the healed file.
        let probe = Connection::open(&path).unwrap();
        assert_eq!(
            apply_rust_migrations(&probe).unwrap(),
            MigrationOutcome::AlreadyCurrent {
                schema_version: RUST_SCHEMA_VERSION
            }
        );
    }

    /// The retired projection tables a pre-v11 file could still hold: the
    /// classification evidence the cutover has to read before it drops them.
    fn retired_tables() -> Vec<String> {
        RETIRED_PROJECTION_TABLES.map(str::to_string).to_vec()
    }

    /// An old-version fixture built from the frozen released baseline head
    /// (`V1_BASELINE_DDL`), plus whatever retired projection tables that
    /// stamp's steps had created, stamped behind the binary. A pre-v23 stamp
    /// also lacks the v23 scan-frontier relation.
    fn old_version_file(path: &Path, stamp: u32, legacy: &[&str]) {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(V1_BASELINE_DDL).unwrap();
        conn.execute_batch("PRAGMA foreign_keys=OFF").unwrap();
        if stamp < 23 {
            conn.execute_batch("DROP TABLE IF EXISTS exchange_scan_frontiers;")
                .unwrap();
        }
        for ddl in legacy {
            conn.execute_batch(ddl).unwrap();
        }
        conn.execute_batch(&format!(
            "CREATE TABLE IF NOT EXISTS {SCHEMA_VERSION_TABLE} \
             (schema_version INTEGER NOT NULL);\
             DELETE FROM {SCHEMA_VERSION_TABLE}; \
             INSERT INTO {SCHEMA_VERSION_TABLE} (schema_version) VALUES ({stamp});"
        ))
        .unwrap();
    }

    fn table_sql(conn: &Connection, name: &str) -> String {
        conn.query_row(
            "SELECT sql FROM sqlite_master WHERE type='table' AND name=?1",
            rusqlite::params![name],
            |row| row.get(0),
        )
        .unwrap()
    }

    /// Normalize SQLite's stored DDL for fresh-vs-upgraded comparison: renamed
    /// tables carry quoted names and collapsed whitespace, so quotes and
    /// whitespace are formatting here while tokens and constraints must agree.
    fn normalized_sql(sql: &str) -> String {
        sql.replace('"', "")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_ascii_lowercase()
    }

    fn normalized_schema(conn: &Connection) -> Vec<(String, String, String)> {
        let mut statement = conn
            .prepare(
                "SELECT type, name, sql FROM sqlite_master \
                 WHERE sql IS NOT NULL AND name NOT LIKE 'sqlite_%' AND name <> ?1 \
                 ORDER BY type, name",
            )
            .unwrap();
        statement
            .query_map(rusqlite::params![SCHEMA_VERSION_TABLE], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    normalized_sql(&row.get::<_, String>(2)?),
                ))
            })
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    fn assert_converges_on_fresh_head(upgraded: &Connection, fresh: &Connection) {
        assert_eq!(
            normalized_schema(upgraded),
            normalized_schema(fresh),
            "the upgraded schema's tables, views, and indexes equal the fresh head"
        );
    }

    /// The v15 registry as that release shipped it: `RUN_REGISTRY_DDL`'s
    /// `stop_reason` CHECK carries no `cancelled`, so a fixture that installs it
    /// makes the v16 step prove its rebuild instead of finding a head-shaped table.
    const RUN_REGISTRY_V15_DROP: &str = "DROP TABLE IF EXISTS updater_run_registry;";

    /// The continuous-evidence relations a genuine v11 file does not carry: the
    /// v12 step creates them, so the fixture drops the head's copies.
    const CONTINUOUS_EVIDENCE_DROP: &str = "\
DROP TABLE IF EXISTS aave_v3_continuous_deltas;
DROP TABLE IF EXISTS aave_v3_continuous_frames;
DROP TABLE IF EXISTS aave_v3_continuous_cursor;
DROP TABLE IF EXISTS aave_v3_continuous_checkpoints;";

    fn table_names(conn: &Connection) -> Vec<String> {
        let mut statement = conn
            .prepare("SELECT name FROM sqlite_master WHERE type='table' ORDER BY name")
            .unwrap();
        statement
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    /// A v15 file stated an operator's cancel and a chunk cap that landed short
    /// identically. The v16 step widens the registry's vocabulary without touching
    /// a row: every terminal fact a v15 file recorded survives, and only then can
    /// the cancel state its own cause.
    #[test]
    fn a_v15_registry_admits_the_cancelled_stop_reason_after_the_upgrade() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v15.db");
        crate::ops::create_new_database(&path).unwrap();
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(&format!(
                "DROP TABLE updater_run_registry;\n{RUN_REGISTRY_DDL}\n\
                 DELETE FROM {SCHEMA_VERSION_TABLE};\n\
                 INSERT INTO {SCHEMA_VERSION_TABLE} (schema_version) VALUES (15);"
            ))
            .unwrap();
            conn.execute(
                "INSERT INTO updater_run_registry (projection_key, database_identity, \
                 lifecycle, stop_reason, disposition, record_origin, record_version, \
                 stopped_at_ms) VALUES ('aave-market:1', '/db/degenbot.db', 'stopped', \
                 'administrative_stop', 'clean', 'run_owned', 3, 2000)",
                [],
            )
            .unwrap();
            assert!(
                conn.execute(
                    "UPDATE updater_run_registry SET stop_reason = 'cancelled'",
                    [],
                )
                .is_err(),
                "a v15 registry cannot store the cancel's own discriminator"
            );
        }

        let maintenance = MaintenanceGuard::acquire(&path).unwrap();
        assert_eq!(
            upgrade_database(&maintenance).unwrap(),
            UpgradeOutcome::Migrated {
                from: 15,
                to: RUST_SCHEMA_VERSION
            }
        );
        drop(maintenance);

        let conn = Connection::open(&path).unwrap();
        let survived: (String, String, i64, i64) = conn
            .query_row(
                "SELECT stop_reason, lifecycle, record_version, stopped_at_ms \
                 FROM updater_run_registry WHERE projection_key = 'aave-market:1'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(
            (
                survived.0.as_str(),
                survived.1.as_str(),
                survived.2,
                survived.3
            ),
            ("administrative_stop", "stopped", 3, 2_000),
            "the rebuild copies every recorded terminal fact verbatim"
        );

        let fresh_path = dir.path().join("fresh.db");
        crate::ops::create_new_database(&fresh_path).unwrap();
        let fresh = Connection::open(&fresh_path).unwrap();
        assert_eq!(
            table_sql(&conn, table::UPDATER_RUN_REGISTRY),
            table_sql(&fresh, table::UPDATER_RUN_REGISTRY),
            "the rebuilt registry states the head's own DDL"
        );

        conn.execute(
            "UPDATE updater_run_registry SET stop_reason = 'cancelled'",
            [],
        )
        .unwrap();
        let stored: String = conn
            .query_row("SELECT stop_reason FROM updater_run_registry", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(
            stored, "cancelled",
            "the upgraded registry stores the cancel's own cause"
        );
    }

    /// A v25 file cannot store the contention discriminator; the v26 step widens
    /// the registry CHECK without touching a row, and the upgraded schema equals
    /// the fresh head.
    #[test]
    fn a_v25_registry_admits_the_contention_stop_reason_after_the_upgrade() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v25.db");
        crate::ops::create_new_database(&path).unwrap();
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(CANCELLED_STOP_REASON_DDL).unwrap();
            conn.execute_batch(&format!(
                "DELETE FROM {SCHEMA_VERSION_TABLE};\n\
                 INSERT INTO {SCHEMA_VERSION_TABLE} (schema_version) VALUES (25);"
            ))
            .unwrap();
            conn.execute(
                "INSERT INTO updater_run_registry (projection_key, database_identity, \
                 lifecycle, stop_reason, disposition, record_origin, record_version, \
                 stopped_at_ms) VALUES ('aave-market:1', '/db/degenbot.db', 'stopped', \
                 'anchor_unavailable', 'retryable', 'run_owned', 4, 3000)",
                [],
            )
            .unwrap();
            assert!(
                conn.execute(
                    "UPDATE updater_run_registry SET stop_reason = 'contention_lost'",
                    [],
                )
                .is_err(),
                "a v25 registry cannot store the contention discriminator"
            );
        }

        let maintenance = MaintenanceGuard::acquire(&path).unwrap();
        assert_eq!(
            upgrade_database(&maintenance).unwrap(),
            UpgradeOutcome::Migrated {
                from: 25,
                to: RUST_SCHEMA_VERSION
            }
        );
        drop(maintenance);

        let conn = Connection::open(&path).unwrap();
        let survived: (String, String, i64, i64) = conn
            .query_row(
                "SELECT stop_reason, lifecycle, record_version, stopped_at_ms \
                 FROM updater_run_registry WHERE projection_key = 'aave-market:1'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(
            (
                survived.0.as_str(),
                survived.1.as_str(),
                survived.2,
                survived.3
            ),
            ("anchor_unavailable", "stopped", 4, 3_000),
            "the rebuild copies every recorded terminal fact verbatim"
        );

        let fresh_path = dir.path().join("fresh.db");
        crate::ops::create_new_database(&fresh_path).unwrap();
        let fresh = Connection::open(&fresh_path).unwrap();
        assert_eq!(
            table_sql(&conn, table::UPDATER_RUN_REGISTRY),
            table_sql(&fresh, table::UPDATER_RUN_REGISTRY),
            "the rebuilt registry states the head's own DDL"
        );

        conn.execute(
            "UPDATE updater_run_registry SET stop_reason = 'contention_lost'",
            [],
        )
        .unwrap();
        let stored: String = conn
            .query_row("SELECT stop_reason FROM updater_run_registry", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(
            stored, "contention_lost",
            "the upgraded registry stores ordinary writer contention"
        );
    }

    /// A v22 release fixture (claim only, no frontier table) upgrades through
    /// the v23 frontier step and the v24 cutover: its discovery claim moves into
    /// `exchange_discovery_state`, the legacy exchange columns and frontier
    /// table are gone, and the schema converges on the fresh v24 head.
    #[test]
    fn a_v22_file_carries_its_claim_into_v24_discovery_state() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v22.db");
        old_version_file(&path, 22, &[]);
        let conn = Connection::open(&path).unwrap();
        assert_eq!(
            conn.query_row(
                "SELECT COUNT(*) FROM sqlite_master \
                 WHERE type = 'table' AND name = 'exchange_scan_frontiers'",
                [],
                |row| row.get::<_, i64>(0),
            )
            .unwrap(),
            0,
            "the v22 fixture starts without the v23 relation"
        );
        conn.execute(
            "INSERT INTO exchanges (id, chain_id, name, active, last_update_block, \
             last_update_block_hash, cursor_origin, factory, discovered_from_genesis) \
             VALUES (7, 8453, 'uniswap_v4', 1, 100, ?1, 'continuous', '0xf1', 1)",
            rusqlite::params![format!("0x{}", "11".repeat(32))],
        )
        .unwrap();
        drop(conn);

        assert_eq!(
            upgrade_database(&MaintenanceGuard::acquire(&path).unwrap()).unwrap(),
            UpgradeOutcome::Migrated {
                from: 22,
                to: RUST_SCHEMA_VERSION
            }
        );
        assert_eq!(stamp_in(&path), RUST_SCHEMA_VERSION);

        let fresh_path = dir.path().join("fresh.db");
        crate::ops::create_new_database(&fresh_path).unwrap();
        let fresh = Connection::open(&fresh_path).unwrap();
        let upgraded = Connection::open(&path).unwrap();
        assert_converges_on_fresh_head(&upgraded, &fresh);
        let legacy_table: i64 = upgraded
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master \
                 WHERE type = 'table' AND name = 'exchange_scan_frontiers'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(legacy_table, 0, "the legacy frontier table is gone");
        let explanation: (i64, i64, Option<i64>, i64) = upgraded
            .query_row(
                "SELECT discovery_state_present, discovery_from_genesis, \
                 discovery_scanned_block, discovery_scanned \
                 FROM exchange_sync_status WHERE exchange_id = 7",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(
            explanation,
            (1, 1, None, 0),
            "a claim-only v22 row becomes an explicit claim-only discovery state"
        );
    }

    #[test]
    fn every_old_version_fixture_upgrades_to_the_head_schema() {
        let dir = tempfile::tempdir().unwrap();
        let fresh_path = dir.path().join("fresh.db");
        crate::ops::create_new_database(&fresh_path).unwrap();
        let fresh = Connection::open(&fresh_path).unwrap();
        let head_tables = table_names(&fresh);

        let fixtures: [(u32, &[&str]); 14] = [
            (3, &[]),
            (4, &[PROJECTION_PERSISTENCE_DDL]),
            (5, &[PROJECTION_PERSISTENCE_DDL, PROJECTION_CHECKPOINTS_DDL]),
            (
                7,
                &[
                    PROJECTION_PERSISTENCE_DDL,
                    PROJECTION_CHECKPOINTS_DDL,
                    PROJECTION_CHECKPOINT_RESUME_DDL,
                    PROJECTION_CHECKPOINT_FIDELITY_DDL,
                ],
            ),
            (10, &[]),
            (11, &[]),
            (12, &[]),
            (13, &[]),
            (14, &[]),
            (15, &[RUN_REGISTRY_V15_DROP, RUN_REGISTRY_DDL]),
            (17, &[]),
            (21, &[]),
            (22, &[]),
            (23, &[]),
        ];
        for (stamp, legacy) in fixtures {
            let path = dir.path().join(format!("v{stamp}.db"));
            old_version_file(&path, stamp, legacy);
            let conn = Connection::open(&path).unwrap();
            if stamp == 11 {
                conn.execute_batch(CONTINUOUS_EVIDENCE_DROP).unwrap();
            } else if stamp == 15 {
                conn.execute(
                    "INSERT INTO updater_run_registry (projection_key, database_identity, \
                     lifecycle, stop_reason, disposition, record_origin, record_version, \
                     stopped_at_ms) VALUES ('aave-market:1', '/db/degenbot.db', 'stopped', \
                     'administrative_stop', 'clean', 'run_owned', 3, 2000)",
                    [],
                )
                .unwrap();
            } else if legacy.is_empty() && stamp < 12 {
                install_legacy_projection_schema(&conn).unwrap();
            }
            drop(conn);
            assert_eq!(
                upgrade_database(&MaintenanceGuard::acquire(&path).unwrap()).unwrap(),
                UpgradeOutcome::Migrated {
                    from: stamp,
                    to: RUST_SCHEMA_VERSION
                },
                "a v{stamp} file reaches the head"
            );
            assert_eq!(stamp_in(&path), RUST_SCHEMA_VERSION);

            let conn = Connection::open(&path).unwrap();
            assert_eq!(
                table_names(&conn),
                head_tables,
                "a v{stamp} file converges on the head's table set"
            );
            assert_converges_on_fresh_head(&conn, &fresh);
            for name in &head_tables {
                assert!(
                    !name.contains("__v23") && !name.contains("__v24"),
                    "a v{stamp} file leaves no staging table ({name})"
                );
            }
            for retired in retired_tables() {
                assert!(
                    !head_tables.contains(&retired),
                    "{retired} is retired and must not be in the head"
                );
            }
            if stamp == 15 {
                let survived: (String, i64) = conn
                    .query_row(
                        "SELECT stop_reason, record_version FROM updater_run_registry \
                         WHERE projection_key = 'aave-market:1'",
                        [],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .unwrap();
                assert_eq!(
                    (survived.0.as_str(), survived.1),
                    ("administrative_stop", 3),
                    "the v15 row survives the registry rebuild verbatim"
                );
            }
        }
    }

    /// The fresh v24 head is idempotent, uses only target shapes with
    /// `CREATE ... IF NOT EXISTS`, carries no legacy exchange/frontier/cursor
    /// forms, and the migration body is not part of it.
    #[test]
    fn fresh_v24_head_is_idempotent_and_target_only() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(SCHEMA_HEAD).unwrap();
        let once = normalized_schema(&conn);
        conn.execute_batch(SCHEMA_HEAD).unwrap();
        assert_eq!(normalized_schema(&conn), once);

        for source in [
            include_str!("schema_head.sql"),
            include_str!("schema_v25.sql"),
        ] {
            for forbidden in [
                "ALTER TABLE",
                "DROP TABLE",
                "DROP COLUMN",
                "exchange_scan_frontiers",
                "'discovered'",
                "INSERT INTO",
            ] {
                assert!(
                    !source.contains(forbidden),
                    "fresh head DDL must not contain {forbidden}"
                );
            }
        }
        let v25 = include_str!("schema_v25.sql");
        for required in [
            "legacy_adopted_block",
            "legacy_adopted_hash",
            "legacy_adopted_source",
            "legacy_baseline_verification",
            "legacy_baseline_invalidated",
            "resolved_by_resnapshot",
            "legacy_exchange_sync_evidence",
            "legacy_baseline_subjects",
        ] {
            assert!(
                v25.contains(required),
                "fresh v25 head DDL must define {required}"
            );
        }

        assert_eq!(
            table_columns(&conn, "exchanges").unwrap(),
            vec!["id", "chain_id", "name", "active", "factory", "deployer"]
        );
        assert!(!sqlite_table_exists(&conn, "exchange_scan_frontiers").unwrap());
        assert!(sqlite_table_exists(&conn, "exchange_discovery_state").unwrap());
        assert_eq!(
            conn.query_row(
                "SELECT COUNT(*) FROM sqlite_master \
                 WHERE type = 'view' AND name = 'exchange_sync_status'",
                [],
                |row| row.get::<_, i64>(0),
            )
            .unwrap(),
            1
        );
        let pool_sql = table_sql(&conn, "pool_sync_cursors");
        assert!(pool_sql.contains("'pending'"));
        assert!(!pool_sql.contains("'discovered'"));

        assert_eq!(
            RUST_MIGRATIONS[0].body,
            MigrationBody::Sql(V1_BASELINE_DDL),
            "migration step 1 references the frozen released baseline"
        );
        assert_ne!(SCHEMA_HEAD, V1_BASELINE_DDL);
        for marker in [
            "INSERT OR IGNORE INTO exchange_discovery_state",
            "ALTER TABLE pool_sync_cursors RENAME",
            "DROP TABLE IF EXISTS exchange_scan_frontiers",
        ] {
            assert!(
                !SCHEMA_HEAD.contains(marker),
                "fresh SCHEMA_HEAD must not carry the v24 migration body ({marker})"
            );
        }
    }

    #[test]
    fn fresh_standalone_never_runs_the_v1_baseline() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fresh.db");
        crate::ops::create_new_database(&path).unwrap();
        let conn = Connection::open(&path).unwrap();
        assert_eq!(read_schema_version(&conn).unwrap(), RUST_SCHEMA_VERSION);
        assert_eq!(
            table_columns(&conn, "exchanges").unwrap(),
            vec!["id", "chain_id", "name", "active", "factory", "deployer"]
        );
        assert!(!sqlite_table_exists(&conn, "exchange_scan_frontiers").unwrap());
        assert!(sqlite_table_exists(&conn, "exchange_discovery_state").unwrap());
        let fresh = Connection::open_in_memory().unwrap();
        fresh.execute_batch(SCHEMA_HEAD).unwrap();
        assert_converges_on_fresh_head(&conn, &fresh);
    }

    #[test]
    fn version_zero_replay_from_frozen_baseline_reaches_the_fresh_v24_head() {
        let replayed = Connection::open_in_memory().unwrap();
        assert_eq!(
            apply_forward_migrations(&replayed, RUST_MIGRATIONS, RUST_SCHEMA_VERSION).unwrap(),
            MigrationOutcome::Applied {
                from: 0,
                to: RUST_SCHEMA_VERSION
            }
        );
        assert_eq!(stamp(&replayed), RUST_SCHEMA_VERSION);
        let fresh = Connection::open_in_memory().unwrap();
        fresh.execute_batch(SCHEMA_HEAD).unwrap();
        assert_converges_on_fresh_head(&replayed, &fresh);
    }

    fn execute_count(conn: &Connection, sql: &str) -> i64 {
        conn.query_row(sql, [], |row| row.get(0)).unwrap()
    }

    fn seed_legacy_exchange(
        conn: &Connection,
        id: i64,
        name: &str,
        marker: Option<i64>,
        origin: Option<&str>,
        genesis: Option<i64>,
    ) {
        conn.execute(
            "INSERT INTO exchanges (id, chain_id, name, active, last_update_block, factory, \
             deployer, cursor_origin, last_update_block_hash, discovered_from_genesis) \
             VALUES (?1, 1, ?2, 1, ?3, '0xf1', NULL, ?4, ?5, ?6)",
            rusqlite::params![
                id,
                name,
                marker,
                origin,
                marker.map(|_| format!("0x{}", "11".repeat(32))),
                genesis
            ],
        )
        .unwrap();
    }

    fn seed_v23_with_all_fixtures(conn: &Connection) {
        conn.execute_batch("PRAGMA foreign_keys=ON;").unwrap();
        let h1 = format!("0x{}", "a1".repeat(32));
        let h2 = format!("0x{}", "a2".repeat(32));
        let h3 = format!("0x{}", "a3".repeat(32));
        let h4 = format!("0x{}", "a4".repeat(32));
        seed_legacy_exchange(conn, 1, "frontier_only", Some(10), Some("forward"), None);
        seed_legacy_exchange(conn, 2, "claim_only", None, Some("cold_boot"), Some(1));
        seed_legacy_exchange(conn, 3, "both", Some(20), Some("continuous"), Some(1));
        seed_legacy_exchange(conn, 4, "neither", None, None, None);
        seed_legacy_exchange(conn, 5, "empty", None, None, None);

        conn.execute_batch(
            "INSERT INTO erc20_tokens (id, chain, address, name, symbol, decimals) \
             VALUES (1, 1, '0x01', 'T0', 'T0', 18), (2, 1, '0x02', 'T1', 'T1', 18); \
             INSERT INTO pool_managers (id, address, chain, kind, exchange_id) \
             VALUES (5, '0xbb', 1, 'uniswap_v4', 2); \
             INSERT INTO managed_pools (id, kind, manager_id) \
             VALUES (20, 'uniswap_v4', 5); \
             INSERT INTO pools (id, address, chain, kind, token0_id, token1_id, exchange_id) \
             VALUES (10, '0xaa', 1, 'uniswap_v3', 1, 2, 1), \
                    (11, '0xab', 1, 'uniswap_v3', 1, 2, 1), \
                    (30, '0xac', 1, 'uniswap_v3', 1, 2, 3), \
                    (40, '0xad', 1, 'uniswap_v3', 1, 2, 4); \
             INSERT INTO pool_sync_event_receipts \
             (exchange_id, subject_kind, subject_id, block_number, log_index) \
             VALUES (1, 'pool', 10, 99, 0); \
             INSERT INTO pool_sync_migration_checkpoints \
             (exchange_id, completed, target, updated_at_ms) \
             VALUES (1, 1, 10, 5); \
             INSERT INTO updater_run_registry \
             (projection_key, database_identity, lifecycle, stop_reason, disposition, \
              record_origin, record_version) \
             VALUES ('pool-exchange:1:3', 'db', 'stopped', 'target_complete', 'clean', \
                     'run_owned', 1);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO exchange_scan_frontiers \
             (exchange_id, last_scanned_block, last_scanned_hash, origin) \
             VALUES (1, 100, ?1, 'windowed'), (3, 200, ?2, 'genesis')",
            rusqlite::params![h1, h2],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO pool_sync_cursors \
             (subject_kind, subject_id, exchange_id, state, snapshot_block, snapshot_hash, \
              synced_through_block, synced_through_hash) \
             VALUES ('pool', 10, 1, 'ready', 100, ?1, 100, ?1), \
                    ('managed_pool', 20, 2, 'discovered', NULL, NULL, NULL, NULL), \
                    ('pool', 30, 3, 'catching_up', 150, ?2, 180, ?3), \
                    ('pool', 40, 4, 'resnapshot_required', 10, ?2, 20, ?3)",
            rusqlite::params![h1, h3, h4],
        )
        .unwrap();
    }

    #[test]
    #[expect(clippy::too_many_lines, clippy::type_complexity)]
    fn v23_to_v24_migrates_all_discovery_shapes_and_cursor_states() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(V1_BASELINE_DDL).unwrap();
        seed_v23_with_all_fixtures(&conn);
        write_schema_version(&conn, 23).unwrap();
        let before_counts = (
            execute_count(&conn, "SELECT COUNT(*) FROM exchanges"),
            execute_count(&conn, "SELECT COUNT(*) FROM pools"),
            execute_count(&conn, "SELECT COUNT(*) FROM managed_pools"),
            execute_count(&conn, "SELECT COUNT(*) FROM pool_sync_cursors"),
            execute_count(&conn, "SELECT COUNT(*) FROM pool_sync_event_receipts"),
            execute_count(
                &conn,
                "SELECT COUNT(*) FROM pool_sync_migration_checkpoints",
            ),
        );

        assert_eq!(
            apply_forward_migrations(&conn, RUST_MIGRATIONS, RUST_SCHEMA_VERSION).unwrap(),
            MigrationOutcome::Applied {
                from: 23,
                to: RUST_SCHEMA_VERSION
            }
        );
        assert_eq!(stamp(&conn), RUST_SCHEMA_VERSION);
        assert_eq!(
            execute_count(&conn, "SELECT COUNT(*) FROM pragma_foreign_key_check"),
            0,
            "foreign keys remain intact after the v24 rebuilds"
        );
        assert_eq!(
            before_counts,
            (
                execute_count(&conn, "SELECT COUNT(*) FROM exchanges"),
                execute_count(&conn, "SELECT COUNT(*) FROM pools"),
                execute_count(&conn, "SELECT COUNT(*) FROM managed_pools"),
                execute_count(&conn, "SELECT COUNT(*) FROM pool_sync_cursors"),
                execute_count(&conn, "SELECT COUNT(*) FROM pool_sync_event_receipts"),
                execute_count(
                    &conn,
                    "SELECT COUNT(*) FROM pool_sync_migration_checkpoints"
                ),
            ),
            "table row counts survive the migration"
        );
        assert_eq!(
            table_columns(&conn, "exchanges").unwrap(),
            vec!["id", "chain_id", "name", "active", "factory", "deployer"]
        );
        assert!(!sqlite_table_exists(&conn, "exchange_scan_frontiers").unwrap());

        let discovery: Vec<(i64, i64, Option<i64>, Option<String>, Option<String>)> = conn
            .prepare(
                "SELECT exchange_id, covered_from_genesis, scanned_block, scanned_hash, \
                 scanned_origin FROM exchange_discovery_state ORDER BY exchange_id",
            )
            .unwrap()
            .query_map([], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            })
            .unwrap()
            .map(Result::unwrap)
            .collect();
        let h1 = format!("0x{}", "a1".repeat(32));
        let h2 = format!("0x{}", "a2".repeat(32));
        assert_eq!(
            discovery,
            vec![
                (
                    1,
                    0,
                    Some(100),
                    Some(h1.clone()),
                    Some("windowed".to_string())
                ),
                (2, 1, None, None, None),
                (
                    3,
                    1,
                    Some(200),
                    Some(h2.clone()),
                    Some("genesis".to_string())
                ),
            ],
            "frontier-only, claim-only, and both shapes backfill only exchanges with data"
        );

        let states: Vec<(String, i64, String)> = conn
            .prepare(
                "SELECT subject_kind, subject_id, state FROM pool_sync_cursors \
                 ORDER BY subject_kind, subject_id",
            )
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(
            states,
            vec![
                ("managed_pool".to_string(), 20, "pending".to_string()),
                ("pool".to_string(), 10, "ready".to_string()),
                ("pool".to_string(), 30, "catching_up".to_string()),
                ("pool".to_string(), 40, "resnapshot_required".to_string()),
            ],
            "discovered rewrites to pending and every other state survives"
        );
        assert!(
            conn.execute(
                "UPDATE pool_sync_cursors SET state = 'discovered' WHERE subject_id = 10",
                [],
            )
            .is_err(),
            "the rebuilt cursor CHECK refuses the retired spelling"
        );

        conn.execute(
            "INSERT INTO exchanges (id, chain_id, name, active, factory) \
             VALUES (6, 1, 'new_exchange', 1, '0xf2');",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO exchange_discovery_state \
             (exchange_id, scanned_block, scanned_hash, scanned_origin) \
             VALUES (6, 300, ?1, 'windowed')",
            rusqlite::params![format!("0x{}", "b1".repeat(32))],
        )
        .unwrap();
        let default_claim: i64 = conn
            .query_row(
                "SELECT covered_from_genesis FROM exchange_discovery_state WHERE exchange_id = 6",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            default_claim, 0,
            "frontier-first insertion defaults the claim to 0"
        );
        for bad in [
            "UPDATE exchange_discovery_state SET covered_from_genesis = 2 WHERE exchange_id = 1",
            "UPDATE exchange_discovery_state SET scanned_hash = NULL WHERE exchange_id = 1",
            "UPDATE exchange_discovery_state SET scanned_origin = 'bad' WHERE exchange_id = 1",
            "UPDATE exchange_discovery_state SET scanned_hash = '0x1234' WHERE exchange_id = 1",
        ] {
            assert!(
                conn.execute_batch(bad).is_err(),
                "schema check refuses {bad}"
            );
        }

        let discovery_view: Vec<(
            i64,
            i64,
            Option<i64>,
            Option<String>,
            Option<String>,
            i64,
            i64,
        )> = conn
            .prepare(
                "SELECT exchange_id, discovery_state_present, discovery_scanned_block, \
                 discovery_scanned_hash, discovery_origin, discovery_from_genesis, \
                 discovery_scanned FROM exchange_sync_status \
                 WHERE exchange_id <= 5 ORDER BY exchange_id",
            )
            .unwrap()
            .query_map([], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                ))
            })
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(
            discovery_view,
            vec![
                (
                    1,
                    1,
                    Some(100),
                    Some(h1),
                    Some("windowed".to_string()),
                    0,
                    1
                ),
                (2, 1, None, None, None, 1, 0),
                (3, 1, Some(200), Some(h2), Some("genesis".to_string()), 1, 1),
                (4, 0, None, None, None, 0, 0),
                (5, 0, None, None, None, 0, 0),
            ],
            "discovery columns classify every configured exchange exactly once"
        );
        let liquidity_view: Vec<(
            i64,
            i64,
            i64,
            i64,
            i64,
            i64,
            i64,
            i64,
            i64,
            Option<i64>,
            Option<i64>,
        )> = conn
            .prepare(
                "SELECT exchange_id, total_pools, pending_pools, missing_cursor_pools, \
                 snapshotting_pools, catching_up_pools, ready_pools, \
                 resnapshot_required_pools, incomplete_pools, liquidity_coverage_floor, \
                 snapshot_floor FROM exchange_sync_status \
                 WHERE exchange_id <= 5 ORDER BY exchange_id",
            )
            .unwrap()
            .query_map([], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                    row.get(7)?,
                    row.get(8)?,
                    row.get(9)?,
                    row.get(10)?,
                ))
            })
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(
            liquidity_view,
            vec![
                (1, 2, 1, 1, 0, 0, 1, 0, 1, None, None),
                (2, 1, 1, 0, 0, 0, 0, 0, 1, None, None),
                (3, 1, 0, 0, 0, 1, 0, 0, 1, Some(180), Some(150)),
                (4, 1, 0, 0, 0, 0, 0, 1, 1, None, None),
                (5, 0, 0, 0, 0, 0, 0, 0, 0, None, None),
            ],
            "subject-union counts and sticky NULL floors match the seeded states"
        );
        let run_view: Vec<(i64, Option<String>)> = conn
            .prepare(
                "SELECT exchange_id, run_lifecycle FROM exchange_sync_status \
                 WHERE exchange_id <= 5 ORDER BY exchange_id",
            )
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(
            run_view,
            vec![
                (1, None),
                (2, None),
                (3, Some("stopped".to_string())),
                (4, None),
                (5, None),
            ],
            "the run registry joins by projection key and every exchange stays one row"
        );

        let fresh = Connection::open_in_memory().unwrap();
        fresh.execute_batch(SCHEMA_HEAD).unwrap();
        assert_converges_on_fresh_head(&conn, &fresh);
        conn.execute_batch(SCHEMA_HEAD).unwrap();
        assert_converges_on_fresh_head(&conn, &fresh);
        assert_eq!(
            execute_count(&conn, "SELECT COUNT(*) FROM pragma_foreign_key_check"),
            0
        );
    }

    #[test]
    fn populated_v1_replay_exercises_v10_classification_v17_discovered_and_v24() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(V1_BASELINE_DDL).unwrap();
        conn.execute_batch(
            "PRAGMA foreign_keys=ON; \
             INSERT INTO exchanges (id, chain_id, name, active, last_update_block, factory) \
             VALUES (1, 1, 'v1_forward', 1, 777, '0xf1'), \
                    (2, 1, 'v1_claim', 1, NULL, '0xf2'); \
             UPDATE exchanges SET discovered_from_genesis = 1 WHERE id = 2; \
             INSERT INTO erc20_tokens (id, chain, address, name, symbol, decimals) \
             VALUES (1, 1, '0x01', 'T0', 'T0', 18), (2, 1, '0x02', 'T1', 'T1', 18); \
             INSERT INTO pool_managers (id, address, chain, kind, exchange_id) \
             VALUES (5, '0xbb', 1, 'uniswap_v4', 2); \
             INSERT INTO managed_pools (id, kind, manager_id) \
             VALUES (20, 'uniswap_v4', 5); \
             INSERT INTO pools (id, address, chain, kind, token0_id, token1_id, exchange_id) \
             VALUES (10, '0xaa', 1, 'uniswap_v3', 1, 2, 1);",
        )
        .unwrap();
        assert_eq!(
            apply_forward_migrations(&conn, RUST_MIGRATIONS, 10).unwrap(),
            MigrationOutcome::Applied { from: 0, to: 10 }
        );
        let origins: Vec<(i64, Option<String>)> = conn
            .prepare("SELECT id, cursor_origin FROM exchanges ORDER BY id")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(
            origins,
            vec![
                (1, Some("forward".to_string())),
                (2, Some("cold_boot".to_string()))
            ],
            "v10 classifies the populated historical exchange markers"
        );

        assert_eq!(
            apply_forward_migrations(&conn, RUST_MIGRATIONS, 17).unwrap(),
            MigrationOutcome::Applied { from: 10, to: 17 }
        );
        assert!(
            table_sql(&conn, "pool_sync_cursors").contains("'discovered'"),
            "v17 creates the released discovered-state cursor table"
        );
        assert_eq!(
            execute_count(&conn, "SELECT COUNT(*) FROM pool_sync_cursors"),
            2,
            "v17 backfills pool and managed-pool subjects"
        );
        assert!(
            conn.execute(
                "UPDATE pool_sync_cursors SET state = 'pending' WHERE subject_id = 10",
                [],
            )
            .is_err(),
            "the historical v17 CHECK refuses the future pending spelling"
        );

        assert_eq!(
            apply_forward_migrations(&conn, RUST_MIGRATIONS, RUST_SCHEMA_VERSION).unwrap(),
            MigrationOutcome::Applied {
                from: 17,
                to: RUST_SCHEMA_VERSION
            }
        );
        let pending_count = execute_count(
            &conn,
            "SELECT COUNT(*) FROM pool_sync_cursors WHERE state = 'pending'",
        );
        assert_eq!(pending_count, 2);
        let claim: (i64, i64) = conn
            .query_row(
                "SELECT discovery_state_present, discovery_from_genesis \
                 FROM exchange_sync_status WHERE exchange_id = 2",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(claim, (1, 1), "the v21 claim survives into discovery state");
        let fresh = Connection::open_in_memory().unwrap();
        fresh.execute_batch(SCHEMA_HEAD).unwrap();
        assert_converges_on_fresh_head(&conn, &fresh);
    }

    const EXCHANGES_V13_DDL: &str = "\
CREATE TABLE exchanges (
	id INTEGER NOT NULL,
	chain_id INTEGER NOT NULL,
	name TEXT NOT NULL,
	active BOOLEAN NOT NULL,
	last_update_block INTEGER,
	factory VARCHAR(42) NOT NULL,
	deployer VARCHAR(42),
	cursor_origin TEXT CHECK (cursor_origin IS NULL OR cursor_origin IN ('cold_boot', 'forward')),
	PRIMARY KEY (id)
);";

    const EXCHANGES_V20_DDL: &str = "\
CREATE TABLE exchanges (
	id INTEGER NOT NULL,
	chain_id INTEGER NOT NULL,
	name TEXT NOT NULL,
	active BOOLEAN NOT NULL,
	last_update_block INTEGER,
	factory VARCHAR(42) NOT NULL,
	deployer VARCHAR(42),
	cursor_origin TEXT CHECK (cursor_origin IS NULL OR cursor_origin IN ('cold_boot', 'forward', 'continuous')),
	last_update_block_hash VARCHAR(66) CHECK (last_update_block_hash IS NULL OR (substr(last_update_block_hash, 1, 2) = '0x' AND length(last_update_block_hash) = 66)),
	PRIMARY KEY (id)
);";

    fn replace_exchanges_table(conn: &Connection, ddl: &str) {
        conn.execute_batch("PRAGMA foreign_keys=OFF; DROP TABLE exchanges;")
            .unwrap();
        conn.execute_batch(ddl).unwrap();
    }

    #[test]
    fn historical_v14_step_rebuilds_the_released_v13_exchange_shape() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(V1_BASELINE_DDL).unwrap();
        replace_exchanges_table(&conn, EXCHANGES_V13_DDL);
        conn.execute_batch("DROP TABLE IF EXISTS exchange_scan_frontiers;")
            .unwrap();
        conn.execute(
            "INSERT INTO exchanges (id, chain_id, name, active, last_update_block, factory, \
             deployer, cursor_origin) VALUES (1, 1, 'uniswap_v3', 1, 7, '0xf1', NULL, 'forward')",
            [],
        )
        .unwrap();
        write_schema_version(&conn, 13).unwrap();

        assert_eq!(
            apply_forward_migrations(&conn, RUST_MIGRATIONS, 14).unwrap(),
            MigrationOutcome::Applied { from: 13, to: 14 }
        );
        let ddl = table_sql(&conn, "exchanges");
        assert!(
            ddl.contains("last_update_block_hash") && ddl.contains("'continuous'"),
            "v14 widens the historical exchange shape: {ddl}"
        );
        let row: (i64, Option<String>) = conn
            .query_row(
                "SELECT last_update_block, last_update_block_hash FROM exchanges WHERE id = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(row, (7, None), "the v13 marker survives unanchored");

        assert_eq!(
            apply_forward_migrations(&conn, RUST_MIGRATIONS, RUST_SCHEMA_VERSION).unwrap(),
            MigrationOutcome::Applied {
                from: 14,
                to: RUST_SCHEMA_VERSION
            }
        );
        let fresh = Connection::open_in_memory().unwrap();
        fresh.execute_batch(SCHEMA_HEAD).unwrap();
        assert_converges_on_fresh_head(&conn, &fresh);
        assert_eq!(
            table_columns(&conn, "exchanges").unwrap(),
            vec!["id", "chain_id", "name", "active", "factory", "deployer"]
        );
    }

    #[test]
    #[expect(clippy::too_many_lines)]
    fn historical_v21_v22_steps_run_on_the_released_v20_shape() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE _degenbot_db_schema_version (schema_version INTEGER NOT NULL);",
        )
        .unwrap();
        conn.execute_batch(EXCHANGES_V20_DDL).unwrap();
        conn.execute(
            "INSERT INTO exchanges (id, chain_id, name, active, last_update_block, factory, \
             cursor_origin) VALUES (7, 1, 'uniswap_v3', 1, 6100, '0xf1', 'forward')",
            [],
        )
        .unwrap();
        write_schema_version(&conn, 20).unwrap();

        assert_eq!(
            apply_forward_migrations(&conn, RUST_MIGRATIONS, 21).unwrap(),
            MigrationOutcome::Applied { from: 20, to: 21 }
        );
        assert!(table_columns(&conn, "exchanges")
            .unwrap()
            .contains(&"discovered_from_genesis".to_string()));
        conn.execute(
            "UPDATE exchanges SET discovered_from_genesis = 1 WHERE id = 7",
            [],
        )
        .unwrap();
        assert!(conn
            .execute(
                "UPDATE exchanges SET discovered_from_genesis = 0 WHERE id = 7",
                [],
            )
            .is_err());

        assert_eq!(
            apply_forward_migrations(&conn, RUST_MIGRATIONS, 22).unwrap(),
            MigrationOutcome::Applied { from: 21, to: 22 }
        );
        let before = table_sql(&conn, "exchanges");
        conn.execute(
            "UPDATE exchanges SET cursor_origin = 'continuous' WHERE id = 7",
            [],
        )
        .unwrap();
        assert_eq!(
            table_sql(&conn, "exchanges"),
            before,
            "a valid v21 table is left untouched by the v22 repair"
        );

        let repaired = Connection::open_in_memory().unwrap();
        repaired
            .execute_batch(
                "CREATE TABLE _degenbot_db_schema_version (schema_version INTEGER NOT NULL);",
            )
            .unwrap();
        repaired.execute_batch(EXCHANGES_V20_DDL).unwrap();
        repaired
            .execute_batch("ALTER TABLE exchanges ADD COLUMN discovered_from_genesis BOOLEAN;")
            .unwrap();
        repaired
            .execute_batch(
                "INSERT INTO exchanges (id, chain_id, name, active, factory, \
                 discovered_from_genesis) VALUES (7, 1, 'uniswap_v3', 1, '0xf1', 1);",
            )
            .unwrap();
        write_schema_version(&repaired, 21).unwrap();
        assert_eq!(
            apply_forward_migrations(&repaired, RUST_MIGRATIONS, 22).unwrap(),
            MigrationOutcome::Applied { from: 21, to: 22 }
        );
        let repaired_ddl = table_sql(&repaired, "exchanges");
        assert!(repaired_ddl.contains(V21_DISCOVERY_COLUMN_DEF));
        assert!(repaired
            .execute(
                "UPDATE exchanges SET discovered_from_genesis = 0 WHERE id = 7",
                [],
            )
            .is_err());

        let refused = Connection::open_in_memory().unwrap();
        refused
            .execute_batch(
                "CREATE TABLE _degenbot_db_schema_version (schema_version INTEGER NOT NULL);",
            )
            .unwrap();
        refused.execute_batch(EXCHANGES_V20_DDL).unwrap();
        refused
            .execute_batch("ALTER TABLE exchanges ADD COLUMN discovered_from_genesis BOOLEAN;")
            .unwrap();
        refused
            .execute_batch(
                "INSERT INTO exchanges (id, chain_id, name, active, factory, \
                 discovered_from_genesis) VALUES (7, 1, 'uniswap_v3', 1, '0xf1', 0);",
            )
            .unwrap();
        write_schema_version(&refused, 21).unwrap();
        let before_refused = table_sql(&refused, "exchanges");
        let err = apply_forward_migrations(&refused, RUST_MIGRATIONS, 22).unwrap_err();
        assert!(matches!(
            err,
            DbError::MigrationStepFailed {
                version: 22,
                at: 21,
                ..
            }
        ));
        assert_eq!(stamp(&refused), 21);
        assert_eq!(table_sql(&refused, "exchanges"), before_refused);
        assert_eq!(
            refused
                .query_row(
                    "SELECT discovered_from_genesis FROM exchanges WHERE id = 7",
                    [],
                    |row| row.get::<_, Option<i64>>(0),
                )
                .unwrap(),
            Some(0)
        );
        assert!(!sqlite_table_exists(&refused, "exchanges_rebuild").unwrap());
    }
}
