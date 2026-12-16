//! ADR-011: the **out-of-place dump-and-restore heal operation**.
//!
//! [`heal_database`] reads an old DB **read-only**, rebuilds a fresh DB
//! against the Rust head schema, copies rows preserving primary keys + FK
//! integrity, stamps the new DB [`SchemaState::RustOwned`] directly (running
//! **no** Alembic code), and atomically swaps it into place — preserving the
//! old DB as `*.bak`. This is the rugpull-protection complement to
//! [`crate::migrate::convert_alembic_to_rust_owned`] (the in-place
//! [`crate::ops::convert_alembic_to_rust_owned`]): `cutover` is fast (an
//! in-place ownership flip assuming the head schema); `heal` is general
//! (any old state → `RustOwned`, schema-agnostic via an auto-derived
//! column mapping).
//!
//! # Why out-of-place
//!
//! The Alembic migration chain is structurally incoherent — not forward
//! buildable — so deleting it without a replacement strands every legacy DB
//! (the rugpull ADR-010 explicitly promised to avoid). `heal` makes the
//! chain's forward-buildability — and its existence — irrelevant, which is what
//! makes its deletion **non-breaking**.
//! See `docs/adr/ADR-011-auto-healed-alembic-retirement.md`.
//!
//! # The 7-step operation (ADR-011 §"The heal operation")
//!
//! 1. Inspect old (read-only) and shape-preflight before trusting any stamp:
//!    verified current `RustOwned` target → no-op; well-formed
//!    `RustOwned`-behind → `MigrationRequired` (run upgrade); recognized
//!    legacy/pre-v24 shape mismatch → repair out-of-place; malformed →
//!    `SchemaShapeMismatch`; `Unrecognized` → refuse;
//!    `LegacyAlembic` / `FreshStandalone` → proceed. The old read-only handle
//!    is then dropped — step 3 re-attaches the old DB inside the new
//!    connection.
//! 2. Build a fresh target DB at a sibling temp path (the coherent v24 target
//!    DDL, **without** a schema stamp). Switch the new DB to
//!    `journal_mode=DELETE` so no `-wal`/`-shm` side-files complicate the
//!    atomic rename.
//! 3. ATTACH the old DB read-only into the new connection (`file:…?mode=ro`)
//!    and copy rows table-by-table via a native `INSERT INTO main.t (…) SELECT
//!    … FROM old.t` — `SQLite` runs the row transport page-level inside its
//!    engine (no Rust row buffer). FK enforcement is OFF on `main` during the
//!    copy, so no parent-before-child ordering is needed; tables are iterated
//!    alphabetically (deterministic).
//! 4. Apply the per-table column mapping (auto-derived from
//!    `PRAGMA old.table_info` vs `PRAGMA main.table_info`; see
//!    [`RENAME_OVERRIDES`]). Three classes: present-in-both (copy),
//!    added-after (omit; `SQLite` applies the column default), dropped
//!    (skip the read).
//! 5. Apply the v24 legacy-heal transformation before stamping/verification:
//!    rewrite `pool_sync_cursors.state` `discovered` → `pending` during the
//!    copy, and derive `exchange_discovery_state` from the old exchange claims
//!    and scan frontier (frontier-only, claim-only, both, neither, absent
//!    frontier table treated as no frontier), preserving existing discovery
//!    rows. **No** Alembic code runs on the heal path.
//! 6. Verify transformed per-table row counts, foreign keys
//!    (`PRAGMA foreign_key_check`), and the `exchange_sync_status` view; on
//!    mismatch clean up the temp file and leave the live DB untouched. Only
//!    then write the v24 stamp last into the temp database.
//! 7. Atomic swap + `*.bak`: close both connections, `rename(old → .bak)`
//!    then `rename(tmp → old)` (siblings; atomic on the same filesystem),
//!    relocating any `-wal`/`-shm` side-files of the old DB alongside the
//!    backup so the `.bak` is a complete recoverable snapshot. On any failure
//!    the live DB is untouched and the partial temp file is cleaned up.
//!
//! # Concurrency — the global maintenance fence (ADR-112 D9)
//!
//! The whole dump-and-restore runs under the exclusive global
//! [`MaintenanceGuard`], the same sibling `<db>.maintenance.lock` fence every
//! other maintenance operation takes. Heal holds no lock of its own: this fence
//! is its only exclusion. The hold is the capability, so a
//! second operation of any kind is refused with [`DbError::MaintenanceHeld`]
//! rather than queued behind the healer, and a participant (held read, metadata
//! writer, projection writer, backup) refuses the heal outright — a heal never
//! swaps a file a participant is mid-read on. The kernel releases the fence
//! with the holding process and the fence file is left in place so every opener
//! flocks the same inode.

use hashbrown::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags};

use crate::error::DbError;
use crate::maintenance::MaintenanceGuard;
use crate::migrate::{
    classify_schema, foreign_key_violations, preflight_rust_owned_shape, stamp_rust_schema_version,
    validate_legacy_shape, RustOwnedShape, SchemaState,
};
use crate::ops::{
    file_ro_uri, remove_sidecar_if_present, rename_sidecar_if_present, sibling_with_suffix,
};
use crate::pragma::apply_open_pragmas;
use crate::schema::{RUST_SCHEMA_VERSION, SCHEMA_HEAD};

/// The outcome of [`heal_database`] — what was healed, how many rows copied
/// per table, and where the `.bak` backup landed.
///
/// `rows_copied` is empty for the no-op `already_rust_owned` case; `bak_path`
/// equals `old_path` in that case (no backup taken — the DB was already
/// Rust-owned). `warnings` holds non-fatal notes (e.g. an ambiguous rename
/// treated as drop+add with data loss for that column) so callers can log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HealReport {
    /// The schema state of the OLD DB (`legacy_alembic` /
    /// `fresh_standalone` / `rust_owned`).
    pub old_state: SchemaState,
    /// Per-table row counts copied old → new. Empty iff no copy ran
    /// (the no-op `rust_owned` case).
    pub rows_copied: HashMap<String, u64>,
    /// Path to the old-DB `.bak` backup (preserved on success). Equals
    /// `old_path` for the no-op `rust_owned` case.
    pub bak_path: PathBuf,
    /// The schema state of the live DB after heal — always `RustOwned`
    /// (either it was already, or `heal` made it so).
    pub new_state: SchemaState,
    /// Non-fatal notes (e.g. an ambiguous rename treated as drop + add).
    pub warnings: Vec<String>,
}

/// Disambiguate renamed columns whose old name is absent on the new schema.
/// Consulted only when a column on the NEW schema has no direct match on
/// the OLD and a column on the OLD has no direct match on the NEW (a potential
/// rename). Three rename migrations (verified by reading the migration source):
///
/// - `6a77c4e07151` (`rename_column`): `pools.token0_id_` → `pools.token0_id`,
///   `pools.token1_id_` → `pools.token1_id`.
/// - `5c8805573ab3` (`convert_pool_hash_to_text`): adds
///   `uniswap_v4_pools.pool_hash_hex` (`TEXT`) copying `'0x' || hex(pool_hash)`;
///   `a4f59783919f` (`rename_pool_hash_column`) renames `pool_hash_hex` →
///   `pool_hash` — so the value-preserving mapping for a DB that carries
///   `pool_hash_hex` (`TEXT`) is `uniswap_v4_pools.pool_hash_hex` →
///   `uniswap_v4_pools.pool_hash`.
///
/// For the **common heal case** (old DB at/near Alembic head) old and new
/// schemas are byte-identical, so this table is never exercised. It matters
/// only for genuinely stale old DBs missing the rename.
const RENAME_OVERRIDES: &[(&str, &str, &str)] = &[
    // 6a77c4e07151 rename_column
    ("pools", "token0_id_", "token0_id"),
    ("pools", "token1_id_", "token1_id"),
    // 5c8805573ab3 + a4f59783919f (value-preserving hex→text + rename)
    ("uniswap_v4_pools", "pool_hash_hex", "pool_hash"),
];

/// Out-of-place dump-and-restore heal (ADR-011) of `maintenance`'s database.
/// See the module docs for the 7-step operation and the rugpull-protection
/// guarantee.
///
/// # Errors
///
/// [`DbError::UnrecognizedSchema`] if the held database is a foreign `SQLite`
/// file; [`DbError::MigrationRequired`] for a well-formed Rust-owned database
/// stamped behind the binary; [`DbError::SchemaShapeMismatch`] for a malformed
/// shape; [`DbError::HealVerificationFailed`] / [`DbError::IntegrityCheckFailed`]
/// if transformed counts, FKs, or the status view fail verification (live DB
/// untouched, temp file cleaned up); [`DbError::Sqlite`] on any I/O / SQL
/// failure (mid-heal failure leaves the live DB untouched and cleans up the
/// partial temp file).
pub fn heal_database(maintenance: &MaintenanceGuard) -> Result<HealReport, DbError> {
    let old_path = maintenance.database();

    // ── Step 1: inspect old, read-only. ──────────────────────────────────
    // A read-only open never creates/extends the old DB's `-wal`/`-shm`, so the
    // old file is left byte-identical (THE rugpull-protection guarantee).
    let old_conn = open_readonly(old_path)?;
    let old_state = classify_schema(&old_conn)?;

    match &old_state {
        SchemaState::RustOwned { schema_version } => {
            match preflight_rust_owned_shape(&old_conn, *schema_version)? {
                RustOwnedShape::CurrentTarget => {
                    // Verified current target — true no-op, no copy, no .bak.
                    let schema_version = *schema_version;
                    drop(old_conn);
                    return Ok(HealReport {
                        old_state: SchemaState::RustOwned { schema_version },
                        rows_copied: HashMap::new(),
                        bak_path: old_path.to_path_buf(),
                        new_state: SchemaState::RustOwned { schema_version },
                        warnings: Vec::new(),
                    });
                }
                RustOwnedShape::WellFormedBehind => {
                    let current = *schema_version;
                    drop(old_conn);
                    return Err(DbError::MigrationRequired {
                        current,
                        required: RUST_SCHEMA_VERSION,
                    });
                }
                RustOwnedShape::LegacyRepair => {}
                RustOwnedShape::Malformed(detail) => {
                    drop(old_conn);
                    return Err(DbError::SchemaShapeMismatch { detail });
                }
            }
        }
        SchemaState::LegacyAlembic => {
            if let Err(detail) = validate_legacy_shape(&old_conn) {
                drop(old_conn);
                return Err(DbError::SchemaShapeMismatch { detail });
            }
        }
        // Empty fresh-standalone files heal into a fresh target with 0 rows.
        SchemaState::FreshStandalone { .. } => {}
        SchemaState::Unrecognized => {
            // A genuinely foreign SQLite file — refuse to adopt it.
            drop(old_conn);
            return Err(DbError::UnrecognizedSchema);
        }
    }

    let old_state_for_report = old_state.clone();
    // The old DB is no longer needed as a separate handle: step 3 ATTACHes it
    // read-only into the new connection. Dropping it here avoids two handles
    // on the same file during the copy.
    drop(old_conn);

    // ── Step 2: build a fresh head-schema DB at a sibling temp path. ──────
    // Sibling → same filesystem → the final `rename` is atomic.
    let tmp_path = sibling_with_suffix(old_path, ".heal-tmp");
    // Best-effort: clear any leftover temp file from a prior failed heal.
    let _ = std::fs::remove_file(&tmp_path);
    remove_sidecar_if_present(&tmp_path, "-wal");
    remove_sidecar_if_present(&tmp_path, "-shm");

    // If building the fresh DB fails, clean up the partial temp file and bubble.
    // The v24 stamp is written last, only after copy/transform/verification.
    if let Err(e) = build_target_database(&tmp_path) {
        cleanup_temp(&tmp_path);
        return Err(e);
    }

    // `new_conn` (and its ATTACHed `old` schema) is dropped at the end of this
    // scope — before the atomic rename, which requires no open handle on the
    // temp file.
    let mut warnings: Vec<String> = Vec::new();
    let rows_copied = {
        let mut new_conn = match Connection::open(&tmp_path) {
            Ok(c) => c,
            Err(e) => {
                cleanup_temp(&tmp_path);
                return Err(DbError::Sqlite(e));
            }
        };
        new_conn
            .execute_batch("PRAGMA journal_mode=DELETE; PRAGMA synchronous=NORMAL;")
            .map_err(|e| {
                cleanup_temp(&tmp_path);
                DbError::Sqlite(e)
            })?;
        // OFF so pre-existing rows with mismatched FKs (a stale/divergent old
        // DB) don't abort the copy mid-way; heal preserves row data and lets
        // the post-heal application re-establish its invariants.
        new_conn
            .execute_batch("PRAGMA foreign_keys=OFF;")
            .map_err(|e| {
                cleanup_temp(&tmp_path);
                DbError::Sqlite(e)
            })?;

        // ── Step 3-4: ATTACH the old DB read-only and copy each table via a
        //    native `INSERT INTO main.t SELECT … FROM old.t`. This runs the
        //    row transport inside SQLite's engine (page-level) instead of a
        //    Rust `Vec<Vec<Value>>` buffer. `file:…?mode=ro` makes the attached
        //    schema read-only at the VFS level, so the old DB is byte-identical
        //    after heal — the rugpull-protection guarantee, with no second
        //    read-only handle to juggle and no connection-wide write lock.
        //
        // FK ordering is unnecessary: `foreign_keys=OFF` above lifts the
        //    parent-before-child constraint, so a plain alphabetical
        //    `sqlite_master` scan (deterministic) suffices.
        let old_uri = file_ro_uri(old_path);
        new_conn
            .execute_batch(&format!("ATTACH DATABASE '{old_uri}' AS old;"))
            .map_err(|e| {
                cleanup_temp(&tmp_path);
                DbError::Sqlite(e)
            })?;

        let tables = content_tables(&new_conn).map_err(|e| {
            cleanup_temp(&tmp_path);
            DbError::Sqlite(e)
        })?;

        let mut rows_copied = HashMap::new();
        for table in &tables {
            let n = match copy_table(&mut new_conn, table, &mut warnings) {
                Ok(n) => n,
                Err(e) => {
                    cleanup_temp(&tmp_path);
                    return Err(e);
                }
            };
            rows_copied.insert(table.clone(), n);
        }

        // No `sqlite_sequence` reset: the head schema uses `INTEGER PRIMARY KEY`
        // (rowid aliasing), never `AUTOINCREMENT`, so no sequence table exists
        // for `SQLite` to manage.

        // ── Step 5: legacy heal transformation (before stamping/verification). ──
        // Derive the v24 discovery state from the old claim/frontier shapes,
        // with an absent frontier relation treated as no frontier, and
        // refresh the copied count for the derived table.
        if let Err(e) = derive_discovery_state(&new_conn) {
            cleanup_temp(&tmp_path);
            return Err(e);
        }
        if let Err(e) = derive_legacy_evidence(&new_conn) {
            cleanup_temp(&tmp_path);
            return Err(e);
        }
        let discovery_count: i64 = match new_conn.query_row(
            "SELECT COUNT(*) FROM main.\"exchange_discovery_state\"",
            [],
            |row| row.get(0),
        ) {
            Ok(count) => count,
            Err(e) => {
                cleanup_temp(&tmp_path);
                return Err(DbError::Sqlite(e));
            }
        };
        let discovery_count = match u64::try_from(discovery_count) {
            Ok(count) => count,
            Err(_) => {
                cleanup_temp(&tmp_path);
                return Err(DbError::Decode(format!(
                    "exchange_discovery_state row count out of range: {discovery_count}"
                )));
            }
        };
        rows_copied.insert("exchange_discovery_state".to_string(), discovery_count);
        let evidence_count: i64 = match new_conn.query_row(
            "SELECT COUNT(*) FROM main.\"legacy_exchange_sync_evidence\"",
            [],
            |row| row.get(0),
        ) {
            Ok(count) => count,
            Err(e) => {
                cleanup_temp(&tmp_path);
                return Err(DbError::Sqlite(e));
            }
        };
        let evidence_count = match u64::try_from(evidence_count) {
            Ok(count) => count,
            Err(_) => {
                cleanup_temp(&tmp_path);
                return Err(DbError::Decode(format!(
                    "legacy_exchange_sync_evidence row count out of range: {evidence_count}"
                )));
            }
        };
        rows_copied.insert("legacy_exchange_sync_evidence".to_string(), evidence_count);

        rows_copied
    };

    // ── Step 6: verify transformed counts, FKs, and status view. ────────
    // Re-open both read-only for the count comparison (cheap; isolated).
    if let Err(e) = verify_row_counts(old_path, &tmp_path) {
        cleanup_temp(&tmp_path);
        return Err(e);
    }
    if let Err(e) = verify_foreign_keys(old_path, &tmp_path) {
        cleanup_temp(&tmp_path);
        return Err(e);
    }
    if let Err(e) = verify_status_view(&tmp_path) {
        cleanup_temp(&tmp_path);
        return Err(e);
    }

    // ── Step 6b: write the v24 stamp LAST, after verification. ───────────
    if let Err(e) = stamp_target_database(&tmp_path) {
        cleanup_temp(&tmp_path);
        return Err(e);
    }

    // ── Step 7: atomic swap + `.bak` (close handles first — already done). ──
    let bak_path = sibling_with_suffix(old_path, ".bak");
    perform_swap(old_path, &bak_path, &tmp_path)?;
    // The new DB is journal_mode=DELETE (single file); no -wal/-shm to carry.

    Ok(HealReport {
        old_state: old_state_for_report,
        rows_copied,
        bak_path,
        new_state: SchemaState::RustOwned {
            schema_version: RUST_SCHEMA_VERSION,
        },
        warnings,
    })
}

/// Step 7: atomically swap the freshly-built temp DB into `old_path`, preserving
/// the old DB as `bak_path`. Sibling files → same filesystem → `rename` is
/// atomic. On any failure the live DB is restored and the partial temp file
/// is cleaned up. The old DB's `-wal`/`-shm` sidecars (if present) are relocated
/// alongside the backup so `.bak` is a complete recoverable snapshot.
fn perform_swap(old_path: &Path, bak_path: &Path, tmp_path: &Path) -> Result<(), DbError> {
    // If a prior .bak exists, remove it (we're producing a fresh snapshot).
    let _ = std::fs::remove_file(bak_path);
    remove_sidecar_if_present(bak_path, "-wal");
    remove_sidecar_if_present(bak_path, "-shm");

    // Preserve old → bak (main + wal/shm sidecars if present).
    if let Err(e) = std::fs::rename(old_path, bak_path) {
        // Failed to move old out of the way; old is untouched at old_path,
        // tmp still holds the new DB — clean it up.
        cleanup_temp(tmp_path);
        return Err(DbError::Io(e));
    }
    // Relocate any old sidecars alongside the backup.
    rename_sidecar_if_present(old_path, bak_path, "-wal");
    rename_sidecar_if_present(old_path, bak_path, "-shm");

    // Move new → old_path.
    if let Err(e) = std::fs::rename(tmp_path, old_path) {
        // Restore the old DB from the backup so the live path isn't empty.
        let _ = std::fs::rename(bak_path, old_path);
        rename_sidecar_if_present(bak_path, old_path, "-wal");
        rename_sidecar_if_present(bak_path, old_path, "-shm");
        cleanup_temp(tmp_path);
        return Err(DbError::Io(e));
    }
    Ok(())
}

/// Open `path` read-only. Never creates or extends sidecar `-wal`/`-shm`
/// files — the old DB is left byte-identical (the rugpull-protection guarantee).
///
/// `:memory:` is not supported: [`heal_database`] attaches the old DB by file
/// path into the new connection, and an in-memory DB has no path to attach.
/// No caller heals an in-memory DB (it would vanish on close anyway).
fn open_readonly(path: &Path) -> Result<Connection, DbError> {
    Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(Into::into)
}

/// Build the fresh target-schema temp database without writing its schema
/// stamp; the stamp is written last after copy, transform, and verification.
fn build_target_database(path: &Path) -> Result<(), DbError> {
    let conn = Connection::open(path)?;
    apply_open_pragmas(&conn)?;
    conn.execute_batch("PRAGMA auto_vacuum=FULL;")?;
    conn.execute_batch(SCHEMA_HEAD)?;
    conn.execute_batch("VACUUM;")?;
    Ok(())
}

/// Write the Rust-owned v24 stamp into the fully verified temp database.
fn stamp_target_database(path: &Path) -> Result<(), DbError> {
    let conn = Connection::open(path)?;
    stamp_rust_schema_version(&conn)?;
    Ok(())
}

/// Derive `main.exchange_discovery_state` rows from the attached legacy source:
/// claim-only, frontier-only, both, neither, and an absent frontier relation
/// treated as no frontier. Existing copied discovery rows are preserved
/// (`INSERT OR IGNORE`).
fn derive_discovery_state(conn: &Connection) -> Result<(), DbError> {
    let old_exchange_cols = pragma_table_info_in(conn, "old", "exchanges")?;
    if old_exchange_cols.is_empty() {
        return Ok(());
    }
    let has_claim = old_exchange_cols
        .iter()
        .any(|column| column.name == "discovered_from_genesis");
    let old_frontier_cols = pragma_table_info_in(conn, "old", "exchange_scan_frontiers")?;
    let has_frontier = old_frontier_cols
        .iter()
        .any(|column| column.name == "last_scanned_block");
    if !has_claim && !has_frontier {
        return Ok(());
    }
    let sql = if has_claim && has_frontier {
        "INSERT OR IGNORE INTO main.exchange_discovery_state          (exchange_id, covered_from_genesis, scanned_block, scanned_hash, scanned_origin)          SELECT e.id, CASE WHEN e.discovered_from_genesis = 1 THEN 1 ELSE 0 END,                 f.last_scanned_block, f.last_scanned_hash, f.origin          FROM old.exchanges e          LEFT JOIN old.exchange_scan_frontiers f ON f.exchange_id = e.id          WHERE e.discovered_from_genesis = 1 OR f.exchange_id IS NOT NULL;"
    } else if has_claim {
        "INSERT OR IGNORE INTO main.exchange_discovery_state          (exchange_id, covered_from_genesis)          SELECT id, 1 FROM old.exchanges WHERE discovered_from_genesis = 1;"
    } else {
        "INSERT OR IGNORE INTO main.exchange_discovery_state          (exchange_id, covered_from_genesis, scanned_block, scanned_hash, scanned_origin)          SELECT e.id, 0, f.last_scanned_block, f.last_scanned_hash, f.origin          FROM old.exchanges e          JOIN old.exchange_scan_frontiers f ON f.exchange_id = e.id;"
    };
    conn.execute_batch(sql)?;
    Ok(())
}

/// Verify the freshly transformed temp database introduces no foreign-key
/// violation the source did not already carry. A source with an intact FK
/// graph must come out intact; a legacy fixture carrying pre-existing dangling
/// rows preserves exactly those violations (the transform never invents or
/// silently deletes data).
fn verify_foreign_keys(old_path: &Path, tmp_path: &Path) -> Result<(), DbError> {
    let old = open_readonly(old_path)?;
    let new = open_readonly(tmp_path)?;
    let before = foreign_key_violations(&old)?;
    let after = foreign_key_violations(&new)?;
    let mut remaining = before;
    let mut introduced = Vec::new();
    for violation in after {
        if let Some(index) = remaining.iter().position(|old| old == &violation) {
            remaining.swap_remove(index);
        } else {
            introduced.push(violation);
        }
    }
    if !introduced.is_empty() {
        return Err(DbError::IntegrityCheckFailed(format!(
            "heal foreign key check found new violations: {introduced:?}"
        )));
    }
    Ok(())
}

/// Verify the `exchange_sync_status` view compiles and returns one row per
/// configured exchange.
fn verify_status_view(tmp_path: &Path) -> Result<(), DbError> {
    let conn = open_readonly(tmp_path)?;
    let view_count: i64 =
        conn.query_row("SELECT COUNT(*) FROM exchange_sync_status", [], |row| {
            row.get(0)
        })?;
    let exchange_count: i64 =
        conn.query_row("SELECT COUNT(*) FROM exchanges", [], |row| row.get(0))?;
    if view_count != exchange_count {
        return Err(DbError::HealVerificationFailed {
            table: String::from("exchange_sync_status"),
            old_count: exchange_count,
            new_count: view_count,
        });
    }
    Ok(())
}

/// Remove the temp DB and any sidecar files (failure-cleanup path).
fn cleanup_temp(tmp_path: &Path) {
    let _ = std::fs::remove_file(tmp_path);
    remove_sidecar_if_present(tmp_path, "-wal");
    remove_sidecar_if_present(tmp_path, "-shm");
    remove_sidecar_if_present(tmp_path, "-journal");
}

/// The content tables on the NEW DB's `main` schema, in alphabetical order
/// (deterministic across runs). Excludes `alembic_version` (created by
/// `create_new_database`, dropped by `run_cutover_on_conn` in step 5) and the
/// private Rust stamp table (never carries user rows).
///
/// No FK topological sort is required: [`heal_database`] sets
/// `PRAGMA foreign_keys=OFF` on the new DB before copying, so `SQLite` imposes
/// no parent-before-child ordering — a plain alphabetical scan is sufficient.
/// (The copy preserves PK `id` values as-is, so FK references resolve once the
/// full set is loaded; integrity is re-checked by [`verify_row_counts`] and the
/// post-heal application's own invariants.)
fn content_tables(new_conn: &Connection) -> Result<Vec<String>, rusqlite::Error> {
    let mut all: Vec<String> = new_conn
        .prepare(
            "SELECT name FROM sqlite_master \
             WHERE type='table' AND name NOT LIKE 'sqlite_%' \
             AND name NOT IN ('alembic_version','_degenbot_db_schema_version')",
        )?
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    all.sort();
    Ok(all)
}

/// Copy all rows of `table` from the attached `old` schema into `main`, via a
/// native `INSERT INTO main.t (…) SELECT … FROM old.t` — the row transport runs
/// inside `SQLite`'s engine (page-level), with no Rust-side row buffer. The
/// caller ([`heal_database`]) has already attached the old DB read-only
/// (`file:…?mode=ro`) and disabled FK enforcement on `main`.
///
/// Column mapping per ADR-011 §"Column-mapping auto-derivation":
/// - present in both (after rename-override lookup) → copy the value;
/// - new column with no source → omit from the INSERT (`SQLite` applies the
///   column's declared default, or `NULL`);
/// - old column with no destination → dropped (skip the read), with a warning
///   (non-fatal — surfaces exotic pre-rename states where that column's data
///   is lost).
///
/// Returns the number of rows copied (from [`Connection::changes`]).
fn copy_table(
    new: &mut Connection,
    table: &str,
    warnings: &mut Vec<String>,
) -> Result<u64, DbError> {
    let old_cols = pragma_table_info_in(new, "old", table)?;
    let new_cols = pragma_table_info_in(new, "main", table)?;

    // Set of old column names that ARE a source (direct or via override) — used
    // to detect genuinely-dropped old columns with no destination.
    let mut sourced_old: HashSet<&str> = HashSet::new();

    // For each NEW column, resolve its source OLD column (direct name match,
    // or a RENAME_OVERRIDES entry mapping old→new).
    let mut insert_cols: Vec<String> = Vec::new(); // new column names
    let mut select_cols: Vec<String> = Vec::new(); // old column names (parallel, unquoted raw for SELECT)
    for new_col in &new_cols {
        if old_cols.iter().any(|o| o.name == new_col.name) {
            insert_cols.push(new_col.name.clone());
            if table == "pool_sync_cursors" && new_col.name == "state" {
                select_cols.push(String::from(
                    "CASE WHEN \"state\" = 'discovered' THEN 'pending' ELSE \"state\" END",
                ));
            } else {
                select_cols.push(new_col.name.clone());
            }
            sourced_old.insert(new_col.name.as_str());
            continue;
        }
        if let Some(&(_, old_name, _)) = RENAME_OVERRIDES
            .iter()
            .find(|&&(t, _, y)| t == table && y == new_col.name)
        {
            if old_cols.iter().any(|o| o.name == old_name) {
                insert_cols.push(new_col.name.clone());
                select_cols.push(old_name.to_string());
                sourced_old.insert(old_name);
            }
            continue;
        }
        // Added-after: no source on old → omit (SQLite applies the default).
    }

    // Warn about old columns that go nowhere (dropped), excluding those that
    // ARE a source (direct or override) or still present on the new schema.
    for old_col in &old_cols {
        if sourced_old.contains(old_col.name.as_str())
            || new_cols.iter().any(|n| n.name == old_col.name)
        {
            continue;
        }
        warnings.push(format!(
            "heal: column {table}.{} has no destination on the new schema; dropped",
            old_col.name
        ));
    }

    if insert_cols.is_empty() {
        return Ok(0);
    }

    let quoted_table = quote_ident(table);
    let select_list = select_cols
        .iter()
        .map(|c| {
            if table == "pool_sync_cursors" && c.contains("CASE WHEN") {
                c.clone()
            } else {
                quote_ident(c)
            }
        })
        .collect::<Vec<_>>()
        .join(", ");
    let insert_list = insert_cols
        .iter()
        .map(|c| quote_ident(c))
        .collect::<Vec<_>>()
        .join(", ");

    // One statement, inside SQLite's engine: no Rust row materialization, no
    // borrow untangling. `INSERT … SELECT` across the ATTACHed `old` schema
    // reads from the read-only `old` schema (`file:…?mode=ro`), writes `main`.
    let tx = new.transaction()?;
    tx.execute(
        &format!(
            "INSERT INTO main.{quoted_table} ({insert_list}) \
             SELECT {select_list} FROM old.{quoted_table}"
        ),
        [],
    )?;
    let copied = tx.changes();
    tx.commit()?;
    Ok(copied)
}

/// Per-table row-count verification: old (read-only) `COUNT(*)` must equal new
/// `COUNT(*)` for every content table, else [`DbError::HealVerificationFailed`].
fn verify_row_counts(old_path: &Path, tmp_path: &Path) -> Result<(), DbError> {
    let old = open_readonly(old_path)?;
    let new = open_readonly(tmp_path)?;
    let content_sql = "SELECT name FROM sqlite_master \
             WHERE type='table' AND name NOT LIKE 'sqlite_%' \
             AND name NOT IN ('alembic_version','_degenbot_db_schema_version')";
    let tables: Vec<String> = new
        .prepare(content_sql)?
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    let old_tables: HashSet<String> = old
        .prepare(content_sql)?
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<Result<HashSet<_>, _>>()?;
    for table in &tables {
        // A table added to the head schema since the old DB was written has no
        // source rows: treat the missing old table as zero rather than failing
        // the count comparison (the same case `copy_table` already skips).
        // The v24 discovery state is derived from legacy claims/frontiers, so
        // its expected count is the transformed set rather than the old table's
        // count.
        let old_n: i64 = if table == "exchange_discovery_state" {
            expected_discovery_count(&old)?
        } else if table == "legacy_exchange_sync_evidence" {
            expected_evidence_count(&old)?
        } else if old_tables.contains(table) {
            old.query_row(
                &format!("SELECT COUNT(*) FROM {}", quote_ident(table)),
                [],
                |r| r.get(0),
            )?
        } else {
            0
        };
        let new_n: i64 = new.query_row(
            &format!("SELECT COUNT(*) FROM {}", quote_ident(table)),
            [],
            |r| r.get(0),
        )?;
        if old_n != new_n {
            return Err(DbError::HealVerificationFailed {
                table: table.clone(),
                old_count: old_n,
                new_count: new_n,
            });
        }
    }
    Ok(())
}

/// The expected number of `exchange_discovery_state` rows after heal: any rows
/// already present in an old discovery-state table, plus the legacy claim and
/// frontier mapping (frontier-only, claim-only, both, neither; an absent
/// frontier table is treated as no frontier). Rows already keyed by an existing
/// discovery-state row are not double-counted (`INSERT OR IGNORE`).
fn expected_discovery_count(old: &Connection) -> Result<i64, DbError> {
    let mut existing_ids: HashSet<i64> = HashSet::new();
    let mut base = 0_i64;
    let has_discovery = old
        .prepare("SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='exchange_discovery_state'")?
        .query_row([], |r| r.get::<_, i64>(0))?
        > 0;
    if has_discovery {
        let mut statement = old.prepare("SELECT exchange_id FROM exchange_discovery_state")?;
        for id in statement.query_map([], |r| r.get::<_, i64>(0))? {
            existing_ids.insert(id?);
            base += 1;
        }
    }
    let exchange_columns = pragma_table_info_in(old, "main", "exchanges")?;
    if exchange_columns.is_empty() {
        return Ok(base);
    }
    let has_claim = exchange_columns
        .iter()
        .any(|column| column.name == "discovered_from_genesis");
    let has_frontier = !pragma_table_info_in(old, "main", "exchange_scan_frontiers")?.is_empty();
    if !has_claim && !has_frontier {
        return Ok(base);
    }
    let query = if has_claim && has_frontier {
        "SELECT e.id FROM exchanges e          LEFT JOIN exchange_scan_frontiers f ON f.exchange_id = e.id          WHERE e.discovered_from_genesis = 1 OR f.exchange_id IS NOT NULL"
    } else if has_claim {
        "SELECT id FROM exchanges WHERE discovered_from_genesis = 1"
    } else {
        "SELECT e.id FROM exchanges e          JOIN exchange_scan_frontiers f ON f.exchange_id = e.id"
    };
    let mut statement = old.prepare(query)?;
    let mut derived_new = 0_i64;
    for id in statement.query_map([], |r| r.get::<_, i64>(0))? {
        let id = id?;
        if !existing_ids.contains(&id) {
            derived_new += 1;
        }
    }
    Ok(base + derived_new)
}

/// One exchange's legacy evidence staged by heal (marker, discovery
/// claim/frontier, and old cursor provenance). Never a baseline.
struct LegacyEvidenceRow {
    exchange_id: i64,
    marker_block: Option<i64>,
    marker_hash: Option<String>,
    cursor_origin: Option<String>,
    claim: Option<i64>,
    scanned_block: Option<i64>,
    scanned_hash: Option<String>,
    scanned_origin: Option<String>,
    cursor_provenance: Option<String>,
}

fn table_exists_in(conn: &Connection, schema: &str, table: &str) -> Result<bool, rusqlite::Error> {
    let count: i64 = conn.query_row(
        &format!("SELECT COUNT(*) FROM {schema}.sqlite_master WHERE type = 'table' AND name = ?1"),
        rusqlite::params![table],
        |row| row.get(0),
    )?;
    Ok(count > 0)
}

fn columns_in(
    conn: &Connection,
    schema: &str,
    table: &str,
) -> Result<Vec<String>, rusqlite::Error> {
    if !table_exists_in(conn, schema, table)? {
        return Ok(Vec::new());
    }
    Ok(pragma_table_info_in(conn, schema, table)?
        .into_iter()
        .map(|column| column.name)
        .collect())
}

/// Derive the v25 legacy preservation staging rows for every exchange that
/// carries legacy marker, claim, frontier, cursor provenance, migration
/// checkpoint, or surviving family stamp/map evidence. Idempotent
/// (INSERT OR IGNORE) and never writes a baseline or a cursor.
fn derive_legacy_evidence(conn: &Connection) -> Result<(), DbError> {
    let rows = collect_legacy_evidence(conn, "old")?;
    if rows.is_empty() {
        return Ok(());
    }
    let now_ms: i64 = conn.query_row(
        "SELECT CAST(strftime('%s', 'now') AS INTEGER) * 1000",
        [],
        |row| row.get(0),
    )?;
    for row in rows {
        conn.execute(
            "INSERT INTO main.legacy_exchange_sync_evidence \
             (exchange_id, marker_block, marker_hash, cursor_origin, \
              discovered_from_genesis, scanned_block, scanned_hash, scanned_origin, \
              cursor_provenance, captured_at_ms, source, resolution_state) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 'v25_staging', 'unresolved') \
             ON CONFLICT(exchange_id) DO NOTHING",
            rusqlite::params![
                row.exchange_id,
                row.marker_block,
                row.marker_hash,
                row.cursor_origin,
                row.claim,
                row.scanned_block,
                row.scanned_hash,
                row.scanned_origin,
                row.cursor_provenance,
                now_ms
            ],
        )?;
    }
    Ok(())
}

/// The exchanges the old database carries legacy evidence for, in id order.
fn collect_legacy_evidence(
    conn: &Connection,
    schema: &str,
) -> Result<Vec<LegacyEvidenceRow>, rusqlite::Error> {
    let exchange_columns = columns_in(conn, schema, "exchanges")?;
    if exchange_columns.is_empty() {
        return Ok(Vec::new());
    }
    let has = |name: &str| exchange_columns.iter().any(|column| column == name);
    let select = format!(
        "SELECT id, {}, {}, {}, {} FROM {schema}.exchanges ORDER BY id",
        if has("last_update_block") {
            "last_update_block"
        } else {
            "NULL"
        },
        if has("last_update_block_hash") {
            "last_update_block_hash"
        } else {
            "NULL"
        },
        if has("cursor_origin") {
            "cursor_origin"
        } else {
            "NULL"
        },
        if has("discovered_from_genesis") {
            "discovered_from_genesis"
        } else {
            "NULL"
        }
    );
    let base_rows: Vec<(
        i64,
        Option<i64>,
        Option<String>,
        Option<String>,
        Option<i64>,
    )> = conn
        .prepare(&select)?
        .query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;

    let frontier_cols = columns_in(conn, schema, "exchange_scan_frontiers")?;
    let mut frontiers: HashMap<i64, (Option<i64>, Option<String>, Option<String>)> = HashMap::new();
    if frontier_cols
        .iter()
        .any(|name| name == "last_scanned_block")
        && frontier_cols.iter().any(|name| name == "last_scanned_hash")
        && frontier_cols.iter().any(|name| name == "origin")
    {
        let mut statement = conn.prepare(&format!(
            "SELECT exchange_id, last_scanned_block, last_scanned_hash, origin \
             FROM {schema}.exchange_scan_frontiers"
        ))?;
        let rows = statement.query_map([], |row| {
            Ok((row.get::<_, i64>(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })?;
        for row in rows {
            let (id, block, hash, origin) = row?;
            frontiers.insert(id, (block, hash, origin));
        }
    }

    let cursor_cols = columns_in(conn, schema, "pool_sync_cursors")?;
    let mut cursor_states: HashMap<i64, Vec<String>> = HashMap::new();
    if cursor_cols.iter().any(|name| name == "exchange_id")
        && cursor_cols.iter().any(|name| name == "state")
    {
        let mut statement = conn.prepare(&format!(
            "SELECT exchange_id, state FROM {schema}.pool_sync_cursors"
        ))?;
        let rows = statement.query_map([], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (id, state) = row?;
            cursor_states.entry(id).or_default().push(state);
        }
    }

    let has_checkpoints = columns_in(conn, schema, "pool_sync_migration_checkpoints")?
        .iter()
        .any(|name| name == "exchange_id");
    let mut checkpoints: HashSet<i64> = HashSet::new();
    if has_checkpoints {
        let mut statement = conn.prepare(&format!(
            "SELECT exchange_id FROM {schema}.pool_sync_migration_checkpoints"
        ))?;
        for id in statement.query_map([], |row| row.get::<_, i64>(0))? {
            checkpoints.insert(id?);
        }
    }

    let family_ids = legacy_family_evidence_ids(conn, schema)?;

    let mut rows = Vec::new();
    for (id, marker_block, marker_hash, cursor_origin, claim) in base_rows {
        let frontier = frontiers.get(&id).cloned();
        let states = cursor_states.get(&id).cloned().unwrap_or_default();
        let cursor_provenance = if states.is_empty() {
            None
        } else {
            let mut sorted: Vec<String> = states;
            sorted.sort();
            sorted.dedup();
            let count: i64 = conn.query_row(
                &format!("SELECT COUNT(*) FROM {schema}.pool_sync_cursors WHERE exchange_id = ?1"),
                rusqlite::params![id],
                |row| row.get(0),
            )?;
            Some(format!("count={count};states={}", sorted.join(",")))
        };
        let eligible = marker_block.is_some()
            || marker_hash.is_some()
            || cursor_origin.is_some()
            || claim == Some(1)
            || frontier.is_some()
            || checkpoints.contains(&id)
            || family_ids.contains(&id);
        if !eligible {
            continue;
        }
        let (scanned_block, scanned_hash, scanned_origin) = frontier
            .map(|(b, h, o)| (b, h, o))
            .unwrap_or((None, None, None));
        rows.push(LegacyEvidenceRow {
            exchange_id: id,
            marker_block,
            marker_hash,
            cursor_origin,
            claim,
            scanned_block,
            scanned_hash,
            scanned_origin,
            cursor_provenance,
        });
    }
    Ok(rows)
}

fn legacy_family_evidence_ids(
    conn: &Connection,
    schema: &str,
) -> Result<HashSet<i64>, rusqlite::Error> {
    let mut clauses: Vec<String> = Vec::new();
    let pools_have_exchange = columns_in(conn, schema, "pools")?
        .iter()
        .any(|name| name == "exchange_id");
    let managers_have_exchange = columns_in(conn, schema, "pool_managers")?
        .iter()
        .any(|name| name == "exchange_id");
    let mut push_v3 = |table: &str| -> Result<(), rusqlite::Error> {
        let cols = columns_in(conn, schema, table)?;
        if pools_have_exchange
            && cols.iter().any(|name| name == "pool_id")
            && cols.iter().any(|name| name == "liquidity_update_block")
        {
            clauses.push(format!(
                "EXISTS (SELECT 1 FROM {schema}.pools p JOIN {schema}.{table} t ON t.pool_id = p.id \
                 WHERE p.exchange_id = e.id AND (t.liquidity_update_block IS NOT NULL \
                 OR ({cond})))",
                cond = if cols.iter().any(|name| name == "liquidity_update_log_index") {
                    "t.liquidity_update_log_index IS NOT NULL"
                } else {
                    "0"
                }
            ));
        }
        Ok(())
    };
    for table in [
        "uniswap_v3_pools",
        "sushiswap_v3_pools",
        "pancakeswap_v3_pools",
        "aerodrome_v3_pools",
    ] {
        push_v3(table)?;
    }
    let v4_cols = columns_in(conn, schema, "uniswap_v4_pools")?;
    if managers_have_exchange
        && v4_cols.iter().any(|name| name == "managed_pool_id")
        && v4_cols.iter().any(|name| name == "liquidity_update_block")
    {
        let cond = if v4_cols
            .iter()
            .any(|name| name == "liquidity_update_log_index")
        {
            "v.liquidity_update_log_index IS NOT NULL"
        } else {
            "0"
        };
        clauses.push(format!(
            "EXISTS (SELECT 1 FROM {schema}.managed_pools mp \
             JOIN {schema}.pool_managers pm ON pm.id = mp.manager_id \
             JOIN {schema}.uniswap_v4_pools v ON v.managed_pool_id = mp.id \
             WHERE pm.exchange_id = e.id AND (v.liquidity_update_block IS NOT NULL OR {cond}))"
        ));
    }
    if pools_have_exchange && !columns_in(conn, schema, "liquidity_positions")?.is_empty() {
        clauses.push(format!(
            "EXISTS (SELECT 1 FROM {schema}.liquidity_positions lp \
             JOIN {schema}.pools p ON p.id = lp.pool_id WHERE p.exchange_id = e.id)"
        ));
    }
    if managers_have_exchange
        && !columns_in(conn, schema, "managed_pool_liquidity_positions")?.is_empty()
    {
        clauses.push(format!(
            "EXISTS (SELECT 1 FROM {schema}.managed_pool_liquidity_positions ml \
             JOIN {schema}.managed_pools mp ON mp.id = ml.managed_pool_id \
             JOIN {schema}.pool_managers pm ON pm.id = mp.manager_id WHERE pm.exchange_id = e.id)"
        ));
    }
    if columns_in(conn, schema, "pool_sync_migration_checkpoints")?
        .iter()
        .any(|name| name == "exchange_id")
    {
        clauses.push(format!(
            "EXISTS (SELECT 1 FROM {schema}.pool_sync_migration_checkpoints ck \
             WHERE ck.exchange_id = e.id)"
        ));
    }
    if clauses.is_empty() {
        return Ok(HashSet::new());
    }
    let sql = format!(
        "SELECT e.id FROM {schema}.exchanges e WHERE {}",
        clauses.join(" OR ")
    );
    let mut ids = HashSet::new();
    for id in conn
        .prepare(&sql)?
        .query_map([], |row| row.get::<_, i64>(0))?
    {
        ids.insert(id?);
    }
    Ok(ids)
}

/// The expected number of legacy_exchange_sync_evidence rows after heal:
/// any rows already present in an old staging table plus every exchange with
/// derived legacy evidence not already staged.
fn expected_evidence_count(old: &Connection) -> Result<i64, DbError> {
    let mut existing: HashSet<i64> = HashSet::new();
    if table_exists_in(old, "main", "legacy_exchange_sync_evidence")? {
        let mut statement = old.prepare("SELECT exchange_id FROM legacy_exchange_sync_evidence")?;
        for id in statement.query_map([], |row| row.get::<_, i64>(0))? {
            existing.insert(id?);
        }
    }
    let rows = collect_legacy_evidence(old, "main")?;
    for row in rows {
        existing.insert(row.exchange_id);
    }
    Ok(crate::integer_column::integer_column(existing.len())?)
}

struct ColumnInfo {
    name: String,
    #[expect(dead_code)]
    ty: String,
    #[expect(dead_code)]
    notnull: bool,
    #[expect(dead_code)]
    dflt: Option<String>,
    #[expect(dead_code)]
    pk: i64,
}

fn pragma_table_info_in(
    conn: &Connection,
    schema: &str,
    table: &str,
) -> Result<Vec<ColumnInfo>, rusqlite::Error> {
    let mut stmt = conn.prepare(&format!(
        "PRAGMA {schema}.table_info({})",
        quote_ident(table)
    ))?;
    let rows = stmt.query_map([], |r| {
        Ok(ColumnInfo {
            name: r.get::<_, String>(1)?,
            ty: r.get::<_, String>(2)?,
            notnull: r.get::<_, i64>(3)? != 0,
            dflt: r.get::<_, Option<String>>(4)?,
            pk: r.get::<_, i64>(5)?,
        })
    })?;
    rows.collect()
}

/// Quote a SQL identifier (double-quote, doubling embedded quotes). None of the
/// degenbot schema's table/column names contain `"`; this is belt-and-braces.
fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

#[cfg(test)]
#[expect(clippy::unwrap_used)] // heal integration tests assert with unwrap
mod tests;
