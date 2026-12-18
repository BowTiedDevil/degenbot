//! Failure-atomic database restore and recovery (v24 rollback path).
//!
//! Restore is a destination-fenced maintenance operation: it holds the source
//! backup's `BackupGuard` (shared participation + backup lock) and the
//! destination's exclusive `MaintenanceGuard` for the whole run. A durable
//! write-ahead manifest in the destination directory records every phase and
//! every original file's digest so a crash at any point can be recovered
//! idempotently by [`recover_interrupted_restore`].

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use rusqlite::types::Value;
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use sha2::{Digest as _, Sha256};

use crate::backup::BackupGuard;
use crate::error::DbError;
use crate::maintenance::MaintenanceGuard;
use crate::ops::{canonical_database_path, file_ro_uri, sibling_with_suffix};
use crate::schema::SCHEMA_VERSION_TABLE;

/// Sibling suffix of the durable restore manifest.
pub const RESTORE_MANIFEST_SUFFIX: &str = ".restore-manifest.json";
const STAGING_SUFFIX: &str = ".restore-staging.db";
const STAGING_BUILD_SUFFIX: &str = ".restore-staging.building";
const VALIDATION_DIR_SUFFIX: &str = ".restore-validation";
const GOLDEN_SOURCE_SUFFIX: &str = ".restore-golden-source.db";
const QUARANTINE_DIR_SUFFIX: &str = ".restore-quarantine";
const MANIFEST_FORMAT_VERSION: u32 = 1;

/// Write-ahead restore phase, sprayed verbatim in the manifest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum RestorePhase {
    /// Staging verified and fsynced; no destination mutation yet.
    Staged,
    /// Manifest recorded before creating quarantine or moving any original.
    Quarantining,
    /// Every original file moved into quarantine and digest-verified.
    Quarantined,
    /// Manifest recorded before the publish rename.
    Publishing,
    /// Published image is in place; validation may not have completed.
    Published,
    /// Both validation stages passed; commit point.
    Verified,
    /// Cleanup may be partial; the published image is authoritative.
    Committed,
}

/// One original destination file captured before quarantine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OriginalFile {
    /// Original destination path (main database or sidecar).
    pub path: PathBuf,
    /// Same-filesystem quarantine path.
    pub quarantine_path: PathBuf,
    /// Lowercase SHA-256 of the original bytes.
    pub sha256: String,
}

/// Durable restore manifest persisted next to the destination.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreManifest {
    /// Manifest schema version.
    pub format_version: u32,
    /// Current write-ahead phase.
    pub phase: RestorePhase,
    /// Canonical destination database path.
    pub destination: PathBuf,
    /// Source backup path.
    pub source_backup: PathBuf,
    /// Digest verified for the source backup and staged image.
    pub backup_sha256: String,
    /// Digest of the staged copy (equals `backup_sha256` after copy verification).
    pub staged_sha256: String,
    /// Staged main database path.
    pub staged_path: PathBuf,
    /// Temporary staging build path cleaned alongside `staged_path`.
    pub staged_build_path: PathBuf,
    /// Same-filesystem quarantine directory.
    pub quarantine_dir: PathBuf,
    /// Disposable validation directory.
    pub validation_dir: PathBuf,
    /// Validation copy path inside `validation_dir`.
    pub validation_db: PathBuf,
    /// Manifest-free golden source copy path.
    pub golden_source_path: PathBuf,
    /// Original destination file set with digests.
    pub originals: Vec<OriginalFile>,
}

/// Outcome of [`recover_interrupted_restore`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoverOutcome {
    /// No restore manifest existed; nothing to recover.
    NoManifest,
    /// Pre-commit recovery restored originals and cleanup completed.
    RolledBack,
    /// Commit-point recovery rolled forward and cleanup completed.
    CompletedCommitted,
}

impl RecoverOutcome {
    /// Console spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NoManifest => "no_manifest",
            Self::RolledBack => "rolled_back",
            Self::CompletedCommitted => "completed_committed",
        }
    }
}

/// One Stage-A row probe: a read-only SQL query and its expected result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RowProbe {
    /// Read-only SQL query (SELECT/WITH/PRAGMA form).
    #[serde(alias = "query", alias = "statement")]
    pub sql: String,
    /// Expected JSON result (scalar for a 1x1 query, or rows/columns arrays).
    #[serde(alias = "expect", alias = "value", alias = "rows")]
    pub expected: JsonValue,
}

impl RowProbe {
    /// Build a row probe.
    #[must_use]
    pub fn new(sql: impl Into<String>, expected: JsonValue) -> Self {
        Self {
            sql: sql.into(),
            expected,
        }
    }
}

/// Inputs for [`restore_database`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreRequest {
    /// Verified pre-upgrade backup path.
    pub source: PathBuf,
    /// Destination database path.
    pub destination: PathBuf,
    /// Expected lowercase/uppercase hex SHA-256 of the backup.
    pub expect_sha256: String,
    /// Expected schema version stamped in the backup.
    pub expect_schema_version: u32,
    /// Stage-A read-only row probes.
    pub row_probes: Vec<RowProbe>,
    /// Required previous release binary used for Stage-B status validation and
    /// automatic golden derivation.
    pub previous_binary: PathBuf,
}

/// Successful [`restore_database`] report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreReport {
    /// Source backup path.
    pub source: PathBuf,
    /// Destination path.
    pub destination: PathBuf,
    /// Verified backup digest.
    pub backup_sha256: String,
    /// Verified schema version.
    pub schema_version: u32,
    /// Number of Stage-A row probes checked.
    pub stage_a_probes: usize,
    /// Exit code of the previous binary's golden derivation.
    pub golden_exit_code: i32,
    /// Exit code of the previous binary's Stage-B validation.
    pub stage_b_exit_code: i32,
    /// Normalized golden status output that Stage B matched.
    pub normalized_golden: String,
}

/// The canonical sibling manifest path for `database`.
#[must_use]
pub fn restore_manifest_path(database: &Path) -> PathBuf {
    let canonical = canonical_database_path(database).unwrap_or_else(|_| database.to_path_buf());
    sibling_with_suffix(&canonical, RESTORE_MANIFEST_SUFFIX)
}

/// Whether `database` has an unresolved sibling restore manifest.
#[must_use]
pub fn has_unresolved_restore_manifest(database: &Path) -> bool {
    database != Path::new(MaintenanceGuard::IN_MEMORY) && restore_manifest_path(database).exists()
}

/// Normal-open guard: refuse loudly while a restore manifest is unresolved.
///
/// # Errors
///
/// [`DbError::RecoveryRequired`] when a sibling restore manifest exists.
pub fn ensure_no_unresolved_restore_manifest(database: &Path) -> Result<(), DbError> {
    if has_unresolved_restore_manifest(database) {
        let manifest_path = restore_manifest_path(database);
        return Err(DbError::RecoveryRequired {
            manifest_path: manifest_path.display().to_string(),
        });
    }
    Ok(())
}

/// Read the current restore manifest, when present.
///
/// # Errors
///
/// [`DbError::RestoreManifestCorrupt`] when the manifest exists but cannot be
/// decoded or names an unsupported format version.
pub fn read_restore_manifest(destination: &Path) -> Result<Option<RestoreManifest>, DbError> {
    let path = restore_manifest_path(destination);
    if !path.exists() {
        return Ok(None);
    }
    let raw = fs::read_to_string(&path)?;
    let manifest: RestoreManifest =
        serde_json::from_str(&raw).map_err(|error| DbError::RestoreManifestCorrupt {
            path: path.display().to_string(),
            detail: error.to_string(),
        })?;
    if manifest.format_version != MANIFEST_FORMAT_VERSION {
        return Err(DbError::RestoreManifestCorrupt {
            path: path.display().to_string(),
            detail: format!(
                "unsupported restore manifest format version {}",
                manifest.format_version
            ),
        });
    }
    Ok(Some(manifest))
}

/// Restore `request.source` onto `request.destination` failure-atomically.
///
/// The destination fence is held for the whole run; staging, golden derivation,
/// quarantine, publish, Stage-A and Stage-B validation all happen while the
/// live destination remains fenced and manifest-tracked. A pre-publish failure
/// auto-rolls back; a post-publish validation failure leaves the fail-closed
/// `PUBLISHED` hold for [`recover_interrupted_restore`].
///
/// # Errors
///
/// Any validation, schema, digest, IO, or recovery failure; see
/// [`DbError`]. [`DbError::RestoreUnsupportedValidation`] is returned before
/// any staging or destination mutation for an unsupported active-record shape.
pub fn restore_database(request: &RestoreRequest) -> Result<RestoreReport, DbError> {
    let mut hook = env_fault_hook();
    restore_database_impl(request, &mut hook)
}

/// Recover an interrupted restore under the destination maintenance fence.
///
/// Performs only manifest phase-table recovery/roll-forward/cleanup; never
/// opens or creates the database through a schema gate. Idempotent:
/// `NoManifest` when no manifest exists, `RolledBack` for a pre-commit
/// rollback, `CompletedCommitted` for a roll-forward/commit cleanup.
///
/// # Errors
///
/// [`DbError::MaintenanceHeld`] when a participant holds the fence,
/// [`DbError::RestoreManifestCorrupt`] for a malformed manifest, and
/// [`DbError::RestoreRecoveryFailed`] when phase recovery or cleanup fails
/// (the manifest and any recovery copy are retained).
pub fn recover_interrupted_restore(destination: &Path) -> Result<RecoverOutcome, DbError> {
    let mut hook = env_fault_hook();
    recover_interrupted_restore_impl(destination, &mut hook)
}

fn recover_interrupted_restore_impl(
    destination: &Path,
    hook: &mut FaultHook<'_>,
) -> Result<RecoverOutcome, DbError> {
    if destination == Path::new(MaintenanceGuard::IN_MEMORY) {
        return Ok(RecoverOutcome::NoManifest);
    }
    let maintenance = MaintenanceGuard::acquire(destination)?;
    let dest = maintenance.database().to_path_buf();
    let manifest_path = restore_manifest_path(&dest);
    if !manifest_path.exists() {
        return Ok(RecoverOutcome::NoManifest);
    }
    recover_manifest_locked(&dest, &manifest_path, hook)
}

type FaultHook<'a> = dyn FnMut(&str) -> FaultDecision + 'a;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FaultDecision {
    Continue,
    Error,
    Crash,
}

struct RestoreCrashPoint;

fn env_fault_hook() -> impl FnMut(&str) -> FaultDecision {
    let spec = std::env::var("DEGENBOT_RESTORE_FAULT").ok();
    move |point| match spec.as_deref() {
        Some(value) if value == point => FaultDecision::Error,
        Some(value) if value == format!("{point}:crash") || value == format!("{point}=crash") => {
            FaultDecision::Crash
        }
        _ => FaultDecision::Continue,
    }
}

#[expect(
    clippy::panic,
    reason = "fault-injection crash point must unwind to simulate a process crash"
)]
fn check_fault(hook: &mut FaultHook<'_>, point: &str) -> Result<(), DbError> {
    match hook(point) {
        FaultDecision::Continue => Ok(()),
        FaultDecision::Error => Err(DbError::Io(io::Error::other(format!(
            "injected restore fault at {point}"
        )))),
        FaultDecision::Crash => std::panic::panic_any(RestoreCrashPoint),
    }
}

enum StageFailure {
    PrePublish(DbError),
    PublishedHold(DbError),
    Recovery(DbError),
}

fn restore_database_impl(
    request: &RestoreRequest,
    hook: &mut FaultHook<'_>,
) -> Result<RestoreReport, DbError> {
    validate_request(request)?;

    let expected_digest = normalize_expected_digest(&request.expect_sha256)?;
    if same_file(&request.source, &request.destination) {
        return Err(DbError::RestoreInvalidRequest {
            detail: "source and destination resolve to the same database".to_string(),
        });
    }
    let _source_guard = BackupGuard::acquire(&request.source)?;
    let maintenance = MaintenanceGuard::acquire(&request.destination)?;
    let dest = maintenance.database().to_path_buf();
    ensure_no_unresolved_restore_manifest(&dest)?;

    let source_actual = sha256_file(&request.source)?;
    if source_actual != expected_digest {
        return Err(DbError::RestoreDigestMismatch {
            expected: expected_digest,
            actual: source_actual,
        });
    }

    // Unsupported active-record shapes must reject before any staging or
    // destination mutation.
    validate_source_active_record_shapes(&request.source)?;

    cleanup_orphan_artifacts(&dest)?;

    let (mut manifest, golden) =
        match prepare_staged_manifest(request, &dest, &expected_digest, hook) {
            Ok(prepared) => prepared,
            Err(error) => {
                let _ = cleanup_orphan_artifacts(&dest);
                return Err(error);
            }
        };

    let manifest_path = restore_manifest_path(&dest);
    if let Err(error) = write_manifest(&dest, &manifest) {
        let _ = cleanup_orphan_artifacts(&dest);
        return Err(error);
    }

    match run_staged_to_committed(request, &dest, &mut manifest, &golden, hook) {
        Ok(report) => Ok(report),
        Err(StageFailure::PrePublish(error)) => {
            match recover_manifest_locked(&dest, &manifest_path, hook) {
                Ok(_) => Err(error),
                Err(recovery_error) => Err(DbError::RestoreRecoveryFailed {
                    manifest_path: manifest_path.display().to_string(),
                    detail: format!(
                        "pre-publish failure ({error}) then rollback failed: {recovery_error}"
                    ),
                }),
            }
        }
        Err(StageFailure::PublishedHold(error)) => {
            let _ = remove_validation_artifacts(&dest);
            let _ = sync_parent_dir(&dest);
            Err(error)
        }
        Err(StageFailure::Recovery(error)) => Err(DbError::RestoreRecoveryFailed {
            manifest_path: manifest_path.display().to_string(),
            detail: error.to_string(),
        }),
    }
}

fn validate_request(request: &RestoreRequest) -> Result<(), DbError> {
    if request.source.as_os_str().is_empty() {
        return Err(DbError::RestoreInvalidRequest {
            detail: "restore source path is required".to_string(),
        });
    }
    if request.destination.as_os_str().is_empty()
        || request.destination == Path::new(MaintenanceGuard::IN_MEMORY)
    {
        return Err(DbError::RestoreInvalidRequest {
            detail: "restore destination must be a filesystem database path".to_string(),
        });
    }
    if request.previous_binary.as_os_str().is_empty() {
        return Err(DbError::RestoreInvalidRequest {
            detail: "a previous release binary is required for Stage-B validation".to_string(),
        });
    }
    if !request.source.is_file() {
        return Err(DbError::RestoreInvalidRequest {
            detail: format!(
                "restore source {} does not exist or is not a file",
                request.source.display()
            ),
        });
    }
    if !request.previous_binary.is_file() {
        return Err(DbError::RestoreInvalidRequest {
            detail: format!(
                "previous binary {} does not exist",
                request.previous_binary.display()
            ),
        });
    }
    if request.row_probes.is_empty() {
        return Err(DbError::RestoreInvalidRequest {
            detail: "at least one Stage-A row probe is required".to_string(),
        });
    }
    normalize_expected_digest(&request.expect_sha256)?;
    Ok(())
}

fn normalize_expected_digest(raw: &str) -> Result<String, DbError> {
    let digest = raw.trim().to_ascii_lowercase();
    if digest.len() != 64 || !digest.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(DbError::RestoreInvalidRequest {
            detail: format!("expected sha256 must be 64 hex characters, got {raw:?}"),
        });
    }
    Ok(digest)
}

fn same_file(left: &Path, right: &Path) -> bool {
    match (
        canonical_database_path(left),
        canonical_database_path(right),
    ) {
        (Ok(left), Ok(right)) => left == right,
        _ => left == right,
    }
}

fn prepare_staged_manifest(
    request: &RestoreRequest,
    dest: &Path,
    expected_digest: &str,
    hook: &mut FaultHook<'_>,
) -> Result<(RestoreManifest, GoldenStatus), DbError> {
    let staging_path = sibling_with_suffix(dest, STAGING_SUFFIX);
    let staging_build_path = sibling_with_suffix(dest, STAGING_BUILD_SUFFIX);
    let validation_dir = sibling_with_suffix(dest, VALIDATION_DIR_SUFFIX);
    let validation_db = validation_dir.join("published.db");
    let golden_source_path = sibling_with_suffix(dest, GOLDEN_SOURCE_SUFFIX);
    let quarantine_dir = sibling_with_suffix(dest, QUARANTINE_DIR_SUFFIX);

    // Derive the canonical normalized Stage-B golden from a manifest-free copy
    // of the digest-verified backup source before any staging or destination
    // mutation.
    let golden = derive_golden(
        &request.source,
        &golden_source_path,
        &request.previous_binary,
        expected_digest,
        hook,
    )?;

    copy_file_durable(&request.source, &staging_build_path)?;
    check_fault(hook, "after-staging-copy")?;
    sync_parent_dir(&staging_build_path)?;
    check_fault(hook, "after-staging-fsync")?;
    rename_durable(&staging_build_path, &staging_path)?;
    check_fault(hook, "after-staging-rename")?;

    let staged_digest = sha256_file(&staging_path)?;
    if staged_digest != expected_digest {
        return Err(DbError::RestoreDigestMismatch {
            expected: expected_digest.to_string(),
            actual: staged_digest,
        });
    }
    verify_image_schema_and_integrity(&staging_path, request.expect_schema_version)?;
    check_fault(hook, "after-stage-verify")?;

    let originals = discover_originals(dest, &quarantine_dir)?;
    Ok((
        RestoreManifest {
            format_version: MANIFEST_FORMAT_VERSION,
            phase: RestorePhase::Staged,
            destination: dest.to_path_buf(),
            source_backup: request.source.clone(),
            backup_sha256: expected_digest.to_string(),
            staged_sha256: staged_digest,
            staged_path: staging_path,
            staged_build_path: staging_build_path,
            quarantine_dir,
            validation_dir,
            validation_db,
            golden_source_path,
            originals,
        },
        golden,
    ))
}

fn run_staged_to_committed(
    request: &RestoreRequest,
    dest: &Path,
    manifest: &mut RestoreManifest,
    golden: &GoldenStatus,
    hook: &mut FaultHook<'_>,
) -> Result<RestoreReport, StageFailure> {
    check_fault(hook, "after-staged-manifest").map_err(StageFailure::PrePublish)?;

    manifest.phase = RestorePhase::Quarantining;
    write_manifest(dest, manifest).map_err(StageFailure::PrePublish)?;
    check_fault(hook, "after-quarantining-manifest").map_err(StageFailure::PrePublish)?;

    create_quarantine_dir(&manifest.quarantine_dir).map_err(StageFailure::PrePublish)?;
    check_fault(hook, "after-quarantine-dir").map_err(StageFailure::PrePublish)?;

    move_originals_to_quarantine(manifest, hook).map_err(StageFailure::PrePublish)?;
    verify_quarantined_originals(manifest).map_err(StageFailure::PrePublish)?;
    check_fault(hook, "after-quarantine-moves").map_err(StageFailure::PrePublish)?;

    manifest.phase = RestorePhase::Quarantined;
    write_manifest(dest, manifest).map_err(StageFailure::PrePublish)?;
    check_fault(hook, "after-quarantined-manifest").map_err(StageFailure::PrePublish)?;

    manifest.phase = RestorePhase::Publishing;
    write_manifest(dest, manifest).map_err(StageFailure::PrePublish)?;
    check_fault(hook, "after-publishing-manifest").map_err(StageFailure::PrePublish)?;

    rename_durable(&manifest.staged_path, dest).map_err(StageFailure::PrePublish)?;
    check_fault(hook, "after-publish-rename").map_err(StageFailure::PrePublish)?;
    sync_file(dest).map_err(StageFailure::PrePublish)?;
    sync_parent_dir(dest).map_err(StageFailure::PrePublish)?;
    check_fault(hook, "after-publish-fsync").map_err(StageFailure::PrePublish)?;

    manifest.phase = RestorePhase::Published;
    write_manifest(dest, manifest).map_err(StageFailure::PrePublish)?;
    check_fault(hook, "after-published-manifest").map_err(StageFailure::PublishedHold)?;

    // Stage A: schema version, integrity, and all arbitrary row probes, while
    // the destination fence, quarantine, and manifest remain held.
    check_fault(hook, "during-stage-a").map_err(StageFailure::PublishedHold)?;
    run_stage_a(dest, request).map_err(StageFailure::PublishedHold)?;
    check_fault(hook, "after-stage-a").map_err(StageFailure::PublishedHold)?;

    // Stage B: previous binary exact status contract on a manifest-free
    // disposable copy of the published image, compared against the golden
    // derived pre-mutation from the digest-verified source copy.
    prepare_validation_copy(manifest).map_err(StageFailure::PublishedHold)?;
    check_fault(hook, "after-stage-b-copy").map_err(StageFailure::PublishedHold)?;
    check_fault(hook, "during-stage-b").map_err(StageFailure::PublishedHold)?;
    let stage_b_exit = run_stage_b(manifest, &request.previous_binary, golden)
        .map_err(StageFailure::PublishedHold)?;
    check_fault(hook, "after-stage-b").map_err(StageFailure::PublishedHold)?;

    // Commit point.
    manifest.phase = RestorePhase::Verified;
    write_manifest(dest, manifest).map_err(StageFailure::Recovery)?;
    check_fault(hook, "after-verified-manifest").map_err(StageFailure::Recovery)?;

    manifest.phase = RestorePhase::Committed;
    write_manifest(dest, manifest).map_err(StageFailure::Recovery)?;
    check_fault(hook, "after-committed-manifest").map_err(StageFailure::Recovery)?;
    check_fault(hook, "during-committed-cleanup").map_err(StageFailure::Recovery)?;

    cleanup_committed(dest, manifest, hook).map_err(StageFailure::Recovery)?;
    check_fault(hook, "before-manifest-removed").map_err(StageFailure::Recovery)?;
    remove_manifest_file(dest).map_err(StageFailure::Recovery)?;

    Ok(RestoreReport {
        source: request.source.clone(),
        destination: dest.to_path_buf(),
        backup_sha256: manifest.backup_sha256.clone(),
        schema_version: request.expect_schema_version,
        stage_a_probes: request.row_probes.len(),
        golden_exit_code: golden.exit_code,
        stage_b_exit_code: stage_b_exit,
        normalized_golden: golden.normalized.clone(),
    })
}

fn discover_originals(dest: &Path, quarantine_dir: &Path) -> Result<Vec<OriginalFile>, DbError> {
    let mut paths = Vec::new();
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let path = append_suffix(dest, suffix);
        if path_exists_file_or_dir(&path)? {
            paths.push(path);
        }
    }
    let dest_name = dest
        .file_name()
        .map_or_else(OsString::new, ToOwned::to_owned);
    let parent = parent_dir(dest);
    if let Ok(entries) = fs::read_dir(parent) {
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name();
            let name_text = name.to_string_lossy();
            let dest_text = dest_name.to_string_lossy();
            if name_text.starts_with(&format!("{dest_text}.tmp-")) {
                paths.push(entry.path());
            }
        }
    }
    paths.sort();
    paths.dedup();
    let mut originals = Vec::with_capacity(paths.len());
    for path in paths {
        if path.is_dir() {
            return Err(DbError::RestoreInvalidRequest {
                detail: format!("destination file path {} is a directory", path.display()),
            });
        }
        let sha256 = sha256_file(&path)?;
        let file_name = path
            .file_name()
            .ok_or_else(|| DbError::RestoreInvalidRequest {
                detail: format!("destination file {} has no file name", path.display()),
            })?
            .to_owned();
        originals.push(OriginalFile {
            path,
            quarantine_path: quarantine_dir.join(file_name),
            sha256,
        });
    }
    Ok(originals)
}

fn path_exists_file_or_dir(path: &Path) -> Result<bool, DbError> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(DbError::Io(error)),
    }
}

fn move_originals_to_quarantine(
    manifest: &RestoreManifest,
    hook: &mut FaultHook<'_>,
) -> Result<(), DbError> {
    for (index, original) in manifest.originals.iter().enumerate() {
        if !original.path.exists() {
            return Err(DbError::RestoreValidationFailed {
                stage: "quarantine".to_string(),
                detail: format!("original file {} disappeared", original.path.display()),
            });
        }
        rename_durable(&original.path, &original.quarantine_path)?;
        if index == 0 {
            check_fault(hook, "during-quarantine-moves")?;
        }
    }
    sync_dir(&manifest.quarantine_dir)?;
    sync_parent_dir(&manifest.destination)?;
    Ok(())
}

fn verify_quarantined_originals(manifest: &RestoreManifest) -> Result<(), DbError> {
    for original in &manifest.originals {
        let actual = sha256_file(&original.quarantine_path)?;
        if actual != original.sha256 {
            return Err(DbError::RestoreValidationFailed {
                stage: "quarantine".to_string(),
                detail: format!(
                    "quarantined {} digest {actual} differs from recorded {}",
                    original.quarantine_path.display(),
                    original.sha256
                ),
            });
        }
    }
    Ok(())
}

fn create_quarantine_dir(dir: &Path) -> Result<(), DbError> {
    fs::create_dir_all(dir)?;
    sync_dir(dir)?;
    sync_parent_dir(dir)?;
    Ok(())
}

fn verify_image_schema_and_integrity(path: &Path, expected_version: u32) -> Result<(), DbError> {
    let conn = open_raw_read_only(path)?;
    verify_integrity(&conn)?;
    let stamped = read_schema_version(&conn)?;
    if stamped != i64::from(expected_version) {
        return Err(DbError::RestoreSchemaVersionMismatch {
            expected: expected_version,
            actual: stamped,
        });
    }
    Ok(())
}

fn open_raw_read_only(path: &Path) -> Result<Connection, DbError> {
    let conn = Connection::open_with_flags(
        file_ro_uri(path),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )?;
    conn.execute_batch("PRAGMA query_only=on;")?;
    Ok(conn)
}

fn verify_integrity(conn: &Connection) -> Result<(), DbError> {
    let result: String = conn.query_row("PRAGMA integrity_check;", [], |row| row.get(0))?;
    if result == "ok" {
        Ok(())
    } else {
        Err(DbError::IntegrityCheckFailed(result))
    }
}

fn read_schema_version(conn: &Connection) -> Result<i64, DbError> {
    let exists: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
        rusqlite::params![SCHEMA_VERSION_TABLE],
        |row| row.get(0),
    )?;
    if exists == 0 {
        return Err(DbError::RestoreValidationFailed {
            stage: "staging".to_string(),
            detail: format!("schema stamp table {SCHEMA_VERSION_TABLE} is absent"),
        });
    }
    let version: i64 = conn.query_row(
        &format!("SELECT schema_version FROM {SCHEMA_VERSION_TABLE} LIMIT 1"),
        [],
        |row| row.get(0),
    )?;
    Ok(version)
}

#[expect(clippy::too_many_lines)]
fn validate_source_active_record_shapes(source: &Path) -> Result<(), DbError> {
    let conn = open_raw_read_only(source)?;
    let table_exists: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='updater_run_registry'",
        [],
        |row| row.get(0),
    )?;
    if table_exists == 0 {
        return Ok(());
    }
    let mut statement = conn
        .prepare(
            "SELECT projection_key, lifecycle, disposition, stop_reason, mode, cursor_origin,              continuous_eligibility, last_error FROM updater_run_registry              WHERE record_origin = 'run_owned' AND lifecycle NOT IN ('stopped', 'failed')",
        )
        .map_err(|error| DbError::RestoreUnsupportedValidation {
            detail: format!("cannot inspect active updater records: {error}"),
        })?;
    let rows = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, Option<String>>(6)?,
                row.get::<_, Option<String>>(7)?,
            ))
        })
        .map_err(|error| DbError::RestoreUnsupportedValidation {
            detail: format!("cannot inspect active updater records: {error}"),
        })?;
    for row in rows {
        let (
            projection_key,
            lifecycle,
            disposition,
            stop_reason,
            mode,
            cursor_origin,
            continuous_eligibility,
            last_error,
        ) = row.map_err(|error| DbError::RestoreUnsupportedValidation {
            detail: format!("cannot read an active updater record: {error}"),
        })?;
        let supported_lifecycle = [
            "starting",
            "catching_up",
            "following",
            "recovering",
            "paused",
            "stopping",
        ]
        .contains(&lifecycle.as_str());
        let supported_disposition = [
            "clean",
            "retryable",
            "operator_action_required",
            "intervention_required",
        ]
        .contains(&disposition.as_str());
        let supported_stop = stop_reason.as_deref().is_none_or(|value| {
            [
                "target_complete",
                "already_advanced",
                "cancelled",
                "administrative_stop",
                "observation_exhausted",
                "finalized_observation_failed",
                "anchor_unavailable",
                "contention_lost",
                "continuous_reset_required",
                "target_above_allowed_ceiling",
                "mode_mismatch",
                "reset_required",
                "cursor_moved",
                "finalized_unsupported",
                "observation_unavailable",
                "fence_compromised",
                "internal_failure",
                "follow_phase_owed",
            ]
            .contains(&value)
        });
        let supported_mode = mode
            .as_deref()
            .is_none_or(|value| ["backfill", "continuous"].contains(&value));
        let supported_origin = cursor_origin
            .as_deref()
            .is_none_or(|value| ["cold_boot", "forward", "continuous", "unknown"].contains(&value));
        let supported_continuous = continuous_eligibility.as_deref().is_none_or(|value| {
            ["not_evaluated", "eligible", "continuous_reset_required"].contains(&value)
        });
        let error_single_line = last_error
            .as_deref()
            .is_none_or(|value| !value.contains('\n') && !value.contains('\r'));
        let key_supported = !projection_key.is_empty()
            && !projection_key
                .chars()
                .any(|character| character.is_control() || character == ',');
        if !(supported_lifecycle
            && supported_disposition
            && supported_stop
            && supported_mode
            && supported_origin
            && supported_continuous
            && error_single_line
            && key_supported)
        {
            return Err(DbError::RestoreUnsupportedValidation {
                detail: format!(
                    "active updater record for projection {projection_key:?} has an                      unsupported shape (lifecycle={lifecycle:?}, disposition={disposition:?},                      stop_reason={stop_reason:?}, mode={mode:?}, cursor_origin={cursor_origin:?},                      continuous_eligibility={continuous_eligibility:?})"
                ),
            });
        }
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct GoldenStatus {
    exit_code: i32,
    normalized: String,
}

impl GoldenStatus {
    fn new(exit_code: i32, normalized: String) -> Self {
        Self {
            exit_code,
            normalized,
        }
    }
}

fn derive_golden(
    source: &Path,
    golden_source_path: &Path,
    previous_binary: &Path,
    expected_digest: &str,
    hook: &mut FaultHook<'_>,
) -> Result<GoldenStatus, DbError> {
    let result = (|| {
        copy_file_durable(source, golden_source_path)?;
        check_fault(hook, "after-golden-source-copy")?;
        let copied_digest = sha256_file(golden_source_path)?;
        if copied_digest != expected_digest {
            return Err(DbError::RestoreDigestMismatch {
                expected: expected_digest.to_string(),
                actual: copied_digest,
            });
        }
        ensure_no_unresolved_restore_manifest(golden_source_path)?;
        run_previous_binary_status(previous_binary, golden_source_path, "golden_derivation")
    })();
    let cleanup_result = remove_sqlite_file_set(golden_source_path)
        .and_then(|()| sync_parent_dir(golden_source_path));
    match (result, cleanup_result) {
        (Err(error), _) => Err(error),
        (Ok(_golden), Err(error)) => Err(error),
        (Ok(golden), Ok(())) => Ok(golden),
    }
}

fn run_previous_binary_status(
    previous_binary: &Path,
    database_copy: &Path,
    stage: &str,
) -> Result<GoldenStatus, DbError> {
    let output = Command::new(previous_binary)
        .arg("--database")
        .arg(database_copy)
        .arg("database")
        .arg("status")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|error| DbError::RestoreValidationFailed {
            stage: stage.to_string(),
            detail: format!(
                "cannot run previous binary {}: {error}",
                previous_binary.display()
            ),
        })?;
    let exit_code = output.status.code().unwrap_or(-1);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let normalized = canonicalize_status_output(&stdout)?;
    Ok(GoldenStatus::new(exit_code, normalized))
}

fn run_stage_a(dest: &Path, request: &RestoreRequest) -> Result<(), DbError> {
    let conn = open_raw_read_only(dest)?;
    verify_integrity(&conn)?;
    let actual = read_schema_version(&conn)?;
    if actual != i64::from(request.expect_schema_version) {
        return Err(DbError::RestoreSchemaVersionMismatch {
            expected: request.expect_schema_version,
            actual,
        });
    }
    for (index, probe) in request.row_probes.iter().enumerate() {
        check_row_probe(&conn, index, probe)?;
    }
    Ok(())
}

fn check_row_probe(conn: &Connection, index: usize, probe: &RowProbe) -> Result<(), DbError> {
    let mut statement =
        conn.prepare(&probe.sql)
            .map_err(|error| DbError::RestoreValidationFailed {
                stage: "stage_a".to_string(),
                detail: format!("row probe {index} SQL refused: {error}"),
            })?;
    let column_count = statement.column_count();
    let rows_result: Result<Vec<Vec<JsonValue>>, rusqlite::Error> = (|| {
        let mut rows = statement.query([])?;
        let mut collected = Vec::new();
        while let Some(row) = rows.next()? {
            let mut values = Vec::with_capacity(column_count);
            for column in 0..column_count {
                let value: Value = row.get(column)?;
                values.push(sqlite_value_to_json(value));
            }
            collected.push(values);
        }
        Ok(collected)
    })();
    let rows = rows_result.map_err(|error| DbError::RestoreValidationFailed {
        stage: "stage_a".to_string(),
        detail: format!("row probe {index} failed: {error}"),
    })?;
    if !probe_matches(&rows, &probe.expected) {
        let actual_rows: Vec<JsonValue> = rows
            .iter()
            .map(|row| JsonValue::Array(row.clone()))
            .collect();
        return Err(DbError::RestoreValidationFailed {
            stage: "stage_a".to_string(),
            detail: format!(
                "row probe {index} expected {}, got {}",
                probe.expected,
                JsonValue::Array(actual_rows)
            ),
        });
    }
    Ok(())
}

fn sqlite_value_to_json(value: Value) -> JsonValue {
    match value {
        Value::Null => JsonValue::Null,
        Value::Integer(number) => JsonValue::Number(number.into()),
        Value::Real(number) => {
            serde_json::Number::from_f64(number).map_or(JsonValue::Null, JsonValue::Number)
        }
        Value::Text(text) => JsonValue::String(text),
        Value::Blob(bytes) => JsonValue::Array(
            bytes
                .into_iter()
                .map(|byte| JsonValue::Number(i64::from(byte).into()))
                .collect(),
        ),
    }
}

fn probe_matches(rows: &[Vec<JsonValue>], expected: &JsonValue) -> bool {
    let nested = JsonValue::Array(
        rows.iter()
            .map(|row| JsonValue::Array(row.clone()))
            .collect(),
    );
    if expected == &nested {
        return true;
    }
    if rows.len() == 1 && rows[0].len() == 1 {
        let scalar = &rows[0][0];
        if expected == scalar {
            return true;
        }
        if expected == &JsonValue::Array(vec![scalar.clone()]) {
            return true;
        }
    }
    if rows.iter().all(|row| row.len() == 1) {
        let flat = JsonValue::Array(rows.iter().map(|row| row[0].clone()).collect());
        if expected == &flat {
            return true;
        }
    }
    rows.len() == 1 && expected == &JsonValue::Array(rows[0].clone())
}

fn prepare_validation_copy(manifest: &RestoreManifest) -> Result<(), DbError> {
    remove_validation_artifacts_for(&manifest.validation_dir)?;
    fs::create_dir_all(&manifest.validation_dir)?;
    copy_file_durable(&manifest.destination, &manifest.validation_db)?;
    for suffix in ["-wal", "-shm", "-journal"] {
        let src = append_suffix(&manifest.destination, suffix);
        if src.exists() {
            let dst = append_suffix(&manifest.validation_db, suffix);
            copy_file_durable(&src, &dst)?;
        }
    }
    sync_dir(&manifest.validation_dir)?;
    sync_parent_dir(&manifest.validation_dir)?;
    let copied_digest = sha256_file(&manifest.validation_db)?;
    if copied_digest != manifest.staged_sha256 {
        return Err(DbError::RestoreValidationFailed {
            stage: "stage_b".to_string(),
            detail: format!(
                "published copy digest {copied_digest} differs from staged {}",
                manifest.staged_sha256
            ),
        });
    }
    ensure_no_unresolved_restore_manifest(&manifest.validation_db)?;
    Ok(())
}

fn run_stage_b(
    manifest: &RestoreManifest,
    previous_binary: &Path,
    golden: &GoldenStatus,
) -> Result<i32, DbError> {
    let actual = run_previous_binary_status(previous_binary, &manifest.validation_db, "stage_b")?;
    if actual.exit_code != golden.exit_code || actual.normalized != golden.normalized {
        let detail = if actual.exit_code == golden.exit_code {
            format!(
                "Stage-B normalized status differs from golden\n--- golden ---\n{}\n--- actual ---\n{}",
                golden.normalized, actual.normalized
            )
        } else {
            format!(
                "Stage-B previous binary exit code {} differs from golden {}",
                actual.exit_code, golden.exit_code
            )
        };
        return Err(DbError::RestoreValidationFailed {
            stage: "stage_b".to_string(),
            detail,
        });
    }
    Ok(actual.exit_code)
}

fn canonicalize_status_output(raw: &str) -> Result<String, DbError> {
    let mut out = String::new();
    let mut active_entry = false;
    for raw_line in raw.replace("\r\n", "\n").replace('\r', "\n").lines() {
        let line = raw_line.trim_end();
        if line.starts_with("Updater status for ") {
            active_entry = false;
            out.push_str(&normalize_header_line(line));
            out.push('\n');
            continue;
        }
        let trimmed = line.trim_start();
        if line.starts_with("  ") && active_entry && !is_known_status_detail(trimmed) {
            return Err(DbError::RestoreUnsupportedValidation {
                detail: format!("unsupported active-record status line: {line:?}"),
            });
        }
        if trimmed.starts_with("record: ") {
            let (canonical, active) = normalize_record_line(line)?;
            active_entry = active;
            out.push_str(&canonical);
            out.push('\n');
            continue;
        }
        if trimmed.starts_with("health: ") {
            active_entry = false;
            out.push_str("  health: <HEALTH>\n");
            continue;
        }
        if trimmed.starts_with("fence: ") || trimmed.starts_with("fence ") {
            out.push_str("  fence: <FENCE>\n");
            continue;
        }
        if trimmed.starts_with("clear ack: ") && line.starts_with("  ") {
            // Clear ack keeps version/reason/state; its timestamp is time-dependent.
            out.push_str(&normalize_generic_line(line));
            out.push('\n');
            continue;
        }
        if line.starts_with("  ") && !active_entry {
            out.push_str(&normalize_generic_line(line));
            out.push('\n');
            continue;
        }
        if !line.starts_with(' ') {
            active_entry = false;
        }
        out.push_str(&normalize_generic_line(line));
        out.push('\n');
    }
    Ok(out)
}

fn is_known_status_detail(trimmed: &str) -> bool {
    [
        "cursor: ",
        "continuous eligibility: ",
        "record: ",
        "refused request: ",
        "pending action: ",
        "predecessor: ",
        "declared clear: ",
        "clear ack: ",
        "evidence: ",
        "last error: ",
        "health: ",
        "fence: ",
        "fence ",
    ]
    .iter()
    .any(|prefix| trimmed.starts_with(prefix))
}

fn normalize_header_line(line: &str) -> String {
    if let Some(rest) = line.strip_prefix("Updater status for ") {
        if let Some(index) = rest.find(": ") {
            let counts = normalize_generic_line(&rest[index + 2..]);
            return format!("Updater status for <PATH>: {counts}");
        }
    }
    normalize_generic_line(line)
}

fn normalize_record_line(line: &str) -> Result<(String, bool), DbError> {
    let trimmed = line.trim_start();
    let Some(rest) = trimmed.strip_prefix("record: ") else {
        return Ok((normalize_generic_line(line), false));
    };
    if rest == "none" {
        return Ok((normalize_generic_line(line), false));
    }
    let lifecycle = rest
        .strip_prefix("lifecycle ")
        .and_then(|value| value.split([',', ' ']).next())
        .unwrap_or("");
    let active_lifecycle = [
        "starting",
        "catching_up",
        "following",
        "recovering",
        "paused",
        "stopping",
    ];
    let terminal_lifecycle = ["stopped", "failed"];
    if active_lifecycle.contains(&lifecycle) {
        let parts: Vec<&str> = rest.split(", ").collect();
        let expected_prefixes = [
            "lifecycle ",
            "disposition ",
            "stop reason ",
            "version ",
            "origin ",
            "mode ",
        ];
        let shape_ok = parts.len() == expected_prefixes.len()
            && parts
                .iter()
                .zip(expected_prefixes.iter())
                .all(|(part, prefix)| part.starts_with(prefix));
        if !shape_ok {
            return Err(DbError::RestoreUnsupportedValidation {
                detail: format!("unsupported active record line shape: {line:?}"),
            });
        }
        Ok((normalize_generic_line(line), true))
    } else if terminal_lifecycle.contains(&lifecycle) {
        Ok((normalize_generic_line(line), false))
    } else {
        Err(DbError::RestoreUnsupportedValidation {
            detail: format!("unsupported run record lifecycle {lifecycle:?} in {line:?}"),
        })
    }
}

fn normalize_generic_line(line: &str) -> String {
    let without_paths = redact_absolute_paths(line);
    let without_times = replace_ms_tokens(&without_paths);
    replace_fence_identities(&without_times)
}

fn redact_absolute_paths(line: &str) -> String {
    let chars: Vec<char> = line.chars().collect();
    let mut out = String::new();
    let mut index = 0;
    while index < chars.len() {
        let ch = chars[index];
        let boundary = index == 0
            || chars[index - 1].is_whitespace()
            || ['(', '[', '\'', '"', '=', ','].contains(&chars[index - 1]);
        if ch == '/' && boundary {
            let mut end = index + 1;
            while end < chars.len()
                && !chars[end].is_whitespace()
                && ![')', ']', '}', '"', '\'', ',', ';'].contains(&chars[end])
            {
                end += 1;
            }
            out.push_str("<PATH>");
            index = end;
        } else {
            out.push(ch);
            index += 1;
        }
    }
    out
}

fn replace_ms_tokens(line: &str) -> String {
    let chars: Vec<char> = line.chars().collect();
    let mut out = String::new();
    let mut index = 0;
    while index < chars.len() {
        if chars[index].is_ascii_digit() {
            let start = index;
            let previous_ok = start == 0
                || !(chars[start - 1].is_ascii_alphanumeric()
                    || chars[start - 1] == '_'
                    || chars[start - 1] == '.');
            while index < chars.len() && chars[index].is_ascii_digit() {
                index += 1;
            }
            let digits_end = index;
            let suffix_is_ms = chars.get(index) == Some(&' ')
                && chars.get(index + 1) == Some(&'m')
                && chars.get(index + 2) == Some(&'s');
            if previous_ok && suffix_is_ms {
                out.push_str("<TIME>");
            } else {
                for character in &chars[start..digits_end] {
                    out.push(*character);
                }
            }
        } else {
            out.push(chars[index]);
            index += 1;
        }
    }
    out
}

fn replace_fence_identities(line: &str) -> String {
    let mut result = line.to_string();
    result = replace_keyword_number(&result, "device", "<DEVICE>");
    result = replace_keyword_number(&result, "inode", "<INODE>");
    result
}

fn replace_keyword_number(line: &str, keyword: &str, placeholder: &str) -> String {
    let mut out = String::new();
    let mut remaining = line;
    while let Some(position) = remaining.find(keyword) {
        let after_keyword = &remaining[position + keyword.len()..];
        out.push_str(&remaining[..position]);
        out.push_str(keyword);
        if let Some(rest) = after_keyword.strip_prefix(' ') {
            let digits_len = rest.bytes().take_while(u8::is_ascii_digit).count();
            if digits_len > 0 {
                out.push(' ');
                out.push_str(placeholder);
                remaining = &rest[digits_len..];
                continue;
            }
        }
        if let Some(rest) = after_keyword.strip_prefix('=') {
            let digits_len = rest.bytes().take_while(u8::is_ascii_digit).count();
            if digits_len > 0 {
                out.push('=');
                out.push_str(placeholder);
                remaining = &rest[digits_len..];
                continue;
            }
        }
        remaining = after_keyword;
    }
    out.push_str(remaining);
    out
}

fn recover_manifest_locked(
    dest: &Path,
    manifest_path: &Path,
    hook: &mut FaultHook<'_>,
) -> Result<RecoverOutcome, DbError> {
    let manifest = read_manifest_path(manifest_path)?;
    let result: Result<RecoverOutcome, DbError> = (|| match manifest.phase {
        RestorePhase::Staged => {
            check_fault(hook, "recovery-cleanup")?;
            cleanup_staged_artifacts(dest, &manifest)?;
            remove_quarantine_dir_if_empty(&manifest.quarantine_dir)?;
            sync_parent_dir(dest)?;
            remove_manifest_file(dest)?;
            Ok(RecoverOutcome::RolledBack)
        }
        RestorePhase::Quarantining => {
            restore_originals(&manifest, false)?;
            verify_restored_originals(&manifest)?;
            check_fault(hook, "recovery-cleanup")?;
            cleanup_rollback_artifacts(dest, &manifest)?;
            verify_restored_originals(&manifest)?;
            remove_manifest_file(dest)?;
            Ok(RecoverOutcome::RolledBack)
        }
        RestorePhase::Quarantined => {
            prepare_destination_for_rollback(&manifest, RestorePhase::Quarantined)?;
            restore_originals(&manifest, false)?;
            verify_restored_originals(&manifest)?;
            check_fault(hook, "recovery-cleanup")?;
            cleanup_rollback_artifacts(dest, &manifest)?;
            verify_restored_originals(&manifest)?;
            remove_manifest_file(dest)?;
            Ok(RecoverOutcome::RolledBack)
        }
        RestorePhase::Publishing => {
            prepare_destination_for_rollback(&manifest, RestorePhase::Publishing)?;
            restore_originals(&manifest, false)?;
            verify_restored_originals(&manifest)?;
            check_fault(hook, "recovery-cleanup")?;
            cleanup_rollback_artifacts(dest, &manifest)?;
            verify_restored_originals(&manifest)?;
            remove_manifest_file(dest)?;
            Ok(RecoverOutcome::RolledBack)
        }
        RestorePhase::Published => {
            prepare_destination_for_rollback(&manifest, RestorePhase::Published)?;
            restore_originals(&manifest, false)?;
            verify_restored_originals(&manifest)?;
            check_fault(hook, "recovery-cleanup")?;
            cleanup_rollback_artifacts(dest, &manifest)?;
            verify_restored_originals(&manifest)?;
            remove_manifest_file(dest)?;
            Ok(RecoverOutcome::RolledBack)
        }
        RestorePhase::Verified => {
            let mut committed = manifest.clone();
            committed.phase = RestorePhase::Committed;
            write_manifest(dest, &committed)?;
            check_fault(hook, "recovery-cleanup")?;
            cleanup_committed(dest, &committed, hook)?;
            remove_manifest_file(dest)?;
            Ok(RecoverOutcome::CompletedCommitted)
        }
        RestorePhase::Committed => {
            check_fault(hook, "recovery-cleanup")?;
            cleanup_committed(dest, &manifest, hook)?;
            remove_manifest_file(dest)?;
            Ok(RecoverOutcome::CompletedCommitted)
        }
    })();
    result.map_err(|error| match error {
        DbError::RestoreRecoveryFailed { .. } => error,
        other => DbError::RestoreRecoveryFailed {
            manifest_path: manifest_path.display().to_string(),
            detail: other.to_string(),
        },
    })
}

fn read_manifest_path(manifest_path: &Path) -> Result<RestoreManifest, DbError> {
    let raw = fs::read_to_string(manifest_path)?;
    let manifest: RestoreManifest =
        serde_json::from_str(&raw).map_err(|error| DbError::RestoreManifestCorrupt {
            path: manifest_path.display().to_string(),
            detail: error.to_string(),
        })?;
    if manifest.format_version != MANIFEST_FORMAT_VERSION {
        return Err(DbError::RestoreManifestCorrupt {
            path: manifest_path.display().to_string(),
            detail: format!(
                "unsupported restore manifest format version {}",
                manifest.format_version
            ),
        });
    }
    Ok(manifest)
}

fn restore_originals(manifest: &RestoreManifest, allow_replace: bool) -> Result<(), DbError> {
    for original in &manifest.originals {
        let original_exists = original.path.is_file();
        let quarantine_exists = original.quarantine_path.is_file();
        if original_exists {
            let digest = sha256_file(&original.path)?;
            if digest != original.sha256 {
                if quarantine_exists && allow_replace {
                    fs::rename(&original.quarantine_path, &original.path)?;
                } else {
                    return Err(DbError::RestoreValidationFailed {
                        stage: "recovery".to_string(),
                        detail: format!(
                            "original {} digest {digest} differs from recorded {}",
                            original.path.display(),
                            original.sha256
                        ),
                    });
                }
            }
        } else if quarantine_exists {
            let digest = sha256_file(&original.quarantine_path)?;
            if digest != original.sha256 {
                return Err(DbError::RestoreValidationFailed {
                    stage: "recovery".to_string(),
                    detail: format!(
                        "quarantined {} digest {digest} differs from recorded {}",
                        original.quarantine_path.display(),
                        original.sha256
                    ),
                });
            }
            rename_durable(&original.quarantine_path, &original.path)?;
        } else {
            return Err(DbError::RestoreValidationFailed {
                stage: "recovery".to_string(),
                detail: format!(
                    "original {} and its quarantine copy {} are both missing",
                    original.path.display(),
                    original.quarantine_path.display()
                ),
            });
        }
    }
    if manifest
        .originals
        .iter()
        .any(|original| original.path == manifest.destination)
    {
        verify_reopenable(&manifest.destination)?;
    }
    Ok(())
}

fn verify_restored_originals(manifest: &RestoreManifest) -> Result<(), DbError> {
    for original in &manifest.originals {
        if !original.path.is_file() {
            return Err(DbError::RestoreValidationFailed {
                stage: "recovery".to_string(),
                detail: format!("restored original {} is missing", original.path.display()),
            });
        }
        let actual = sha256_file(&original.path)?;
        if actual != original.sha256 {
            return Err(DbError::RestoreValidationFailed {
                stage: "recovery".to_string(),
                detail: format!(
                    "restored original {} digest {actual} differs from recorded {}",
                    original.path.display(),
                    original.sha256
                ),
            });
        }
    }
    Ok(())
}

fn verify_reopenable(database: &Path) -> Result<(), DbError> {
    // Verify the restored main image without forcing sidecar recovery writes:
    // hot journals and WAL sidecars must remain byte-identical after rollback.
    let uri = format!("{}&immutable=1", file_ro_uri(database));
    let conn = Connection::open_with_flags(
        uri,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )?;
    conn.execute_batch("PRAGMA query_only=on;")?;
    let _: i64 = conn.query_row("SELECT COUNT(*) FROM sqlite_master", [], |row| row.get(0))?;
    Ok(())
}

fn prepare_destination_for_rollback(
    manifest: &RestoreManifest,
    phase: RestorePhase,
) -> Result<(), DbError> {
    let dest = &manifest.destination;
    let original_files: std::collections::BTreeMap<&Path, &OriginalFile> = manifest
        .originals
        .iter()
        .map(|original| (original.path.as_path(), original))
        .collect();

    if dest.exists() {
        if dest.is_dir() {
            return Err(DbError::RestoreValidationFailed {
                stage: "recovery".to_string(),
                detail: format!("destination {} is a directory", dest.display()),
            });
        }
        match original_files.get(dest.as_path()) {
            Some(original) => {
                let digest = sha256_file(dest)?;
                if digest != original.sha256 {
                    let published_digest =
                        digest == manifest.staged_sha256 || digest == manifest.backup_sha256;
                    let removable = match phase {
                        RestorePhase::Publishing => published_digest,
                        _ => true,
                    };
                    if !removable {
                        return Err(DbError::RestoreValidationFailed {
                            stage: "recovery".to_string(),
                            detail: format!(
                                "destination {} matches neither staged nor backup digest while in PUBLISHING",
                                dest.display()
                            ),
                        });
                    }
                    fs::remove_file(dest)?;
                }
            }
            None => fs::remove_file(dest)?,
        }
    }

    let mut candidates = Vec::new();
    for suffix in ["-wal", "-shm", "-journal"] {
        let candidate = append_suffix(dest, suffix);
        if candidate.exists() {
            candidates.push(candidate);
        }
    }
    let dest_name = dest
        .file_name()
        .map_or_else(OsString::new, ToOwned::to_owned);
    let parent = parent_dir(dest);
    if let Ok(entries) = fs::read_dir(parent) {
        let prefix = format!("{}.tmp-", dest_name.to_string_lossy());
        for entry in entries {
            let entry = entry?;
            if entry.file_name().to_string_lossy().starts_with(&prefix) {
                candidates.push(entry.path());
            }
        }
    }
    candidates.sort();
    candidates.dedup();
    for candidate in candidates {
        if candidate.is_dir() {
            continue;
        }
        match original_files.get(candidate.as_path()) {
            Some(original) => {
                let digest = sha256_file(&candidate)?;
                if digest != original.sha256 {
                    if original.quarantine_path.is_file() {
                        fs::remove_file(&candidate)?;
                    } else {
                        return Err(DbError::RestoreValidationFailed {
                            stage: "recovery".to_string(),
                            detail: format!(
                                "{} differs from its recorded original digest and no quarantine copy remains",
                                candidate.display()
                            ),
                        });
                    }
                }
            }
            None => {
                fs::remove_file(&candidate)?;
            }
        }
    }
    sync_parent_dir(dest)?;
    Ok(())
}

fn remove_destination_sidecars_and_temps(dest: &Path) -> Result<(), DbError> {
    for suffix in ["-wal", "-shm", "-journal"] {
        remove_file_if_exists(&append_suffix(dest, suffix))?;
    }
    let dest_name = dest
        .file_name()
        .map_or_else(OsString::new, ToOwned::to_owned);
    let parent = parent_dir(dest);
    if let Ok(entries) = fs::read_dir(parent) {
        let prefix = format!("{}.tmp-", dest_name.to_string_lossy());
        for entry in entries {
            let entry = entry?;
            if entry.file_name().to_string_lossy().starts_with(&prefix) {
                remove_file_if_exists(&entry.path())?;
            }
        }
    }
    Ok(())
}

fn cleanup_staged_artifacts(dest: &Path, manifest: &RestoreManifest) -> Result<(), DbError> {
    remove_sqlite_file_set(&manifest.staged_path)?;
    remove_sqlite_file_set(&manifest.staged_build_path)?;
    remove_validation_artifacts(dest)?;
    remove_golden_source(dest)?;
    sync_parent_dir(dest)?;
    Ok(())
}

fn cleanup_rollback_artifacts(dest: &Path, manifest: &RestoreManifest) -> Result<(), DbError> {
    remove_sqlite_file_set(&manifest.staged_path)?;
    remove_sqlite_file_set(&manifest.staged_build_path)?;
    remove_validation_artifacts(dest)?;
    remove_golden_source(dest)?;
    remove_quarantine_dir(&manifest.quarantine_dir)?;
    sync_parent_dir(dest)?;
    Ok(())
}

fn cleanup_committed(
    dest: &Path,
    manifest: &RestoreManifest,
    hook: &mut FaultHook<'_>,
) -> Result<(), DbError> {
    // Delete quarantine first (never the only recovery copy: the published
    // image is committed), then the complete staging/copy sets. The manifest is
    // removed by the caller only after this returns Ok.
    remove_quarantine_dir(&manifest.quarantine_dir)?;
    check_fault(hook, "after-committed-quarantine-removed")?;
    remove_sqlite_file_set(&manifest.staged_path)?;
    remove_sqlite_file_set(&manifest.staged_build_path)?;
    check_fault(hook, "after-committed-staging-removed")?;
    remove_validation_artifacts(dest)?;
    remove_golden_source(dest)?;
    remove_destination_sidecars_and_temps(dest)?;
    check_fault(hook, "after-committed-copy-removed")?;
    sync_parent_dir(dest)?;
    Ok(())
}

fn cleanup_orphan_artifacts(dest: &Path) -> Result<(), DbError> {
    remove_manifest_temp_files(dest)?;
    let staging_path = sibling_with_suffix(dest, STAGING_SUFFIX);
    let staging_build_path = sibling_with_suffix(dest, STAGING_BUILD_SUFFIX);
    remove_sqlite_file_set(&staging_path)?;
    remove_sqlite_file_set(&staging_build_path)?;
    remove_validation_artifacts(dest)?;
    remove_golden_source(dest)?;
    let quarantine_dir = sibling_with_suffix(dest, QUARANTINE_DIR_SUFFIX);
    match fs::read_dir(&quarantine_dir) {
        Ok(mut entries) => {
            if entries.next().is_none() {
                fs::remove_dir(&quarantine_dir)?;
            } else {
                return Err(DbError::RestoreInvalidRequest {
                    detail: format!(
                        "orphan non-empty quarantine directory {} exists without a manifest",
                        quarantine_dir.display()
                    ),
                });
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(DbError::Io(error)),
    }
    sync_parent_dir(dest)?;
    Ok(())
}

fn remove_validation_artifacts(dest: &Path) -> Result<(), DbError> {
    let validation_dir = sibling_with_suffix(dest, VALIDATION_DIR_SUFFIX);
    remove_validation_artifacts_for(&validation_dir)
}

fn remove_validation_artifacts_for(validation_dir: &Path) -> Result<(), DbError> {
    remove_dir_all_if_exists(validation_dir)
}

fn remove_golden_source(dest: &Path) -> Result<(), DbError> {
    let golden_source_path = sibling_with_suffix(dest, GOLDEN_SOURCE_SUFFIX);
    remove_sqlite_file_set(&golden_source_path)
}

fn remove_quarantine_dir_if_empty(quarantine_dir: &Path) -> Result<(), DbError> {
    match fs::read_dir(quarantine_dir) {
        Ok(mut entries) => {
            if entries.next().is_none() {
                fs::remove_dir(quarantine_dir)?;
            }
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(DbError::Io(error)),
    }
}

fn remove_quarantine_dir(quarantine_dir: &Path) -> Result<(), DbError> {
    remove_dir_all_if_exists(quarantine_dir)
}

fn remove_dir_all_if_exists(dir: &Path) -> Result<(), DbError> {
    match fs::remove_dir_all(dir) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(DbError::Io(error)),
    }
}

fn remove_sqlite_file_set(base: &Path) -> Result<(), DbError> {
    remove_file_if_exists(base)?;
    for suffix in ["-wal", "-shm", "-journal"] {
        remove_file_if_exists(&append_suffix(base, suffix))?;
    }
    let base_name = base
        .file_name()
        .map_or_else(OsString::new, ToOwned::to_owned);
    let parent = parent_dir(base);
    if let Ok(entries) = fs::read_dir(parent) {
        let base_text = base_name.to_string_lossy();
        let temp_prefix = format!("{base_text}.tmp-");
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name();
            let name_text = name.to_string_lossy();
            if name_text.starts_with(&temp_prefix) {
                remove_file_if_exists(&entry.path())?;
            }
        }
    }
    Ok(())
}

fn remove_file_if_exists(path: &Path) -> Result<(), DbError> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(DbError::Io(error)),
    }
}

fn write_manifest(dest: &Path, manifest: &RestoreManifest) -> Result<(), DbError> {
    let manifest_path = restore_manifest_path(dest);
    let temp_path = sibling_with_suffix(&manifest_path, &format!(".tmp-{}", std::process::id()));
    let bytes =
        serde_json::to_vec_pretty(manifest).map_err(|error| DbError::RestoreManifestCorrupt {
            path: manifest_path.display().to_string(),
            detail: format!("cannot serialize manifest: {error}"),
        })?;
    let write_result = (|| -> Result<(), DbError> {
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&temp_path)?;
        file.write_all(&bytes)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp_path, &manifest_path)?;
        sync_parent_dir(&manifest_path)?;
        Ok(())
    })();
    if write_result.is_err() {
        let _ = fs::remove_file(&temp_path);
    }
    write_result
}

fn remove_manifest_file(dest: &Path) -> Result<(), DbError> {
    let manifest_path = restore_manifest_path(dest);
    remove_manifest_temp_files(dest)?;
    remove_file_if_exists(&manifest_path)?;
    sync_parent_dir(&manifest_path)?;
    Ok(())
}

fn remove_manifest_temp_files(dest: &Path) -> Result<(), DbError> {
    let manifest_path = restore_manifest_path(dest);
    let manifest_name = manifest_path
        .file_name()
        .map_or_else(OsString::new, ToOwned::to_owned);
    let prefix = format!("{}.tmp-", manifest_name.to_string_lossy());
    let parent = parent_dir(&manifest_path);
    if let Ok(entries) = fs::read_dir(parent) {
        for entry in entries {
            let entry = entry?;
            if entry.file_name().to_string_lossy().starts_with(&prefix) {
                remove_file_if_exists(&entry.path())?;
            }
        }
    }
    Ok(())
}

#[expect(clippy::large_stack_arrays)]
fn copy_file_durable(source: &Path, destination: &Path) -> Result<(), DbError> {
    let mut input = File::open(source)?;
    let mut output = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(destination)?;
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = input.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        output.write_all(&buffer[..read])?;
    }
    output.sync_all()?;
    drop(output);
    sync_parent_dir(destination)?;
    Ok(())
}

fn rename_durable(source: &Path, destination: &Path) -> Result<(), DbError> {
    fs::rename(source, destination)?;
    sync_parent_dir(destination)?;
    Ok(())
}

#[expect(clippy::large_stack_arrays)]
fn sha256_file(path: &Path) -> Result<String, DbError> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    let digest = hasher.finalize();
    let mut rendered = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut rendered, "{byte:02x}");
    }
    Ok(rendered)
}

fn sync_file(path: &Path) -> Result<(), DbError> {
    File::open(path)?.sync_all()?;
    Ok(())
}

fn sync_parent_dir(path: &Path) -> Result<(), DbError> {
    sync_dir(parent_dir(path))
}

fn sync_dir(dir: &Path) -> Result<(), DbError> {
    File::open(dir)?.sync_all()?;
    Ok(())
}

fn parent_dir(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn append_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut value = path.as_os_str().to_owned();
    value.push(suffix);
    PathBuf::from(value)
}

#[cfg(test)]
#[expect(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use crate::ops::{create_new_database, BackupProgress};
    use crate::schema::RUST_SCHEMA_VERSION;

    fn write_status_script(dir: &Path, body: &str) -> PathBuf {
        let path = dir.join("previous-binary.sh");
        let script = format!("#!/bin/sh\n{body}\n");
        std::fs::write(&path, script).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mut permissions = std::fs::metadata(&path).unwrap().permissions();
            permissions.set_mode(0o755);
            std::fs::set_permissions(&path, permissions).unwrap();
        }
        path
    }

    fn status_script_for_fixture(dir: &Path, status_body: &str) -> PathBuf {
        write_status_script(dir, &format!("cat <<'EOF'\n{status_body}\nEOF\nexit 0"))
    }

    fn make_database(dir: &Path, name: &str) -> PathBuf {
        let path = dir.join(name);
        create_new_database(&path).unwrap();
        path
    }

    fn backup_of(source: &Path, dst: &Path) -> String {
        let guard = BackupGuard::acquire(source).unwrap();
        crate::ops::backup_database(&guard, dst, &mut |_progress: BackupProgress| true).unwrap();
        sha256_file(dst).unwrap()
    }

    fn request_for(
        source: &Path,
        destination: &Path,
        digest: &str,
        previous: &Path,
        probes: Vec<RowProbe>,
    ) -> RestoreRequest {
        RestoreRequest {
            source: source.to_path_buf(),
            destination: destination.to_path_buf(),
            expect_sha256: digest.to_string(),
            expect_schema_version: RUST_SCHEMA_VERSION,
            row_probes: probes,
            previous_binary: previous.to_path_buf(),
        }
    }

    fn no_fault(_point: &str) -> FaultDecision {
        FaultDecision::Continue
    }

    #[test]
    fn restore_round_trips_with_sidecars_and_cleans_manifest_last() {
        let dir = tempfile::tempdir().unwrap();
        let source = make_database(dir.path(), "source.db");
        let backup = dir.path().join("source.db.bak");
        let digest = backup_of(&source, &backup);
        let destination = make_database(dir.path(), "destination.db");
        // Seed WAL/SHM sidecars on the destination.
        {
            let conn = Connection::open(&destination).unwrap();
            conn.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE IF NOT EXISTS extra (id INTEGER); INSERT INTO extra (id) VALUES (1);").unwrap();
        }
        let previous = write_status_script(
            dir.path(),
            "printf 'Updater status for %s: 0 projection(s), 0 with a run record; snapshot at 1 ms.\\nNo updater run records.\\nRead-only: projection rows, registry records, and fence probes only; no chain observation, no maintenance hold.\\n' \"$2\"",
        );
        let request = request_for(
            &backup,
            &destination,
            &digest,
            &previous,
            vec![RowProbe::new(
                "SELECT schema_version FROM _degenbot_db_schema_version",
                JsonValue::from(RUST_SCHEMA_VERSION),
            )],
        );
        let mut hook = no_fault;
        let report = restore_database_impl(&request, &mut hook).unwrap();
        assert_eq!(report.schema_version, RUST_SCHEMA_VERSION);
        assert_eq!(report.stage_b_exit_code, 0);
        assert!(!restore_manifest_path(&destination).exists());
        assert!(!sibling_with_suffix(&destination, ".restore-staging.db").exists());
        assert!(!sibling_with_suffix(&destination, ".restore-quarantine").exists());
        assert!(!sibling_with_suffix(&destination, ".restore-validation").exists());
        assert!(destination.exists());
        // Reopen through the normal path after manifest removal.
        let (_db, state) = crate::DegenbotDb::open(&destination).unwrap();
        assert!(matches!(state, crate::SchemaState::RustOwned { .. }));
    }

    #[test]
    #[expect(clippy::manual_let_else)]
    fn normal_open_refuses_unresolved_manifest_with_recovery_required() {
        let dir = tempfile::tempdir().unwrap();
        let database = make_database(dir.path(), "database.db");
        let manifest_path = restore_manifest_path(&database);
        std::fs::write(&manifest_path, b"{}").unwrap();
        let error = match crate::DegenbotDb::open(&database) {
            Ok(_) => panic!("normal open must refuse an unresolved restore manifest"),
            Err(error) => error,
        };
        assert!(
            matches!(error, DbError::RecoveryRequired { .. }),
            "{error:?}"
        );
        assert!(manifest_path.exists());
        assert!(recover_interrupted_restore(&database)
            .unwrap_err()
            .to_string()
            .contains("corrupt"));
    }

    #[test]
    fn recover_without_manifest_is_no_manifest() {
        let dir = tempfile::tempdir().unwrap();
        let database = make_database(dir.path(), "database.db");
        let mut hook = no_fault;
        assert_eq!(
            recover_interrupted_restore_impl(&database, &mut hook).unwrap(),
            RecoverOutcome::NoManifest
        );
    }

    #[test]
    fn unsupported_active_record_shape_rejects_before_staging_or_destination_mutation() {
        let dir = tempfile::tempdir().unwrap();
        let source = make_database(dir.path(), "source.db");
        {
            let conn = Connection::open(&source).unwrap();
            conn.execute_batch(
                "PRAGMA ignore_check_constraints=ON;                 INSERT INTO updater_run_registry (projection_key, database_identity, lifecycle, disposition, record_origin, record_version) VALUES ('pool-exchange:1:1','x','future_lifecycle','clean','run_owned',1);",
            )
            .unwrap();
        }
        let backup = dir.path().join("source.db.bak");
        let digest = backup_of(&source, &backup);
        let destination = make_database(dir.path(), "destination.db");
        let original_digest = sha256_file(&destination).unwrap();
        let previous = status_script_for_fixture(dir.path(), "x");
        let request = request_for(
            &backup,
            &destination,
            &digest,
            &previous,
            vec![RowProbe::new("SELECT 1", JsonValue::from(1))],
        );
        let mut hook_called = false;
        let mut hook = |_point: &str| {
            hook_called = true;
            FaultDecision::Continue
        };
        let error = restore_database_impl(&request, &mut hook).unwrap_err();
        assert!(!hook_called, "unsupported shape must reject before staging");
        assert!(
            matches!(error, DbError::RestoreUnsupportedValidation { .. }),
            "{error:?}"
        );
        assert_eq!(sha256_file(&destination).unwrap(), original_digest);
        assert!(!restore_manifest_path(&destination).exists());
        assert!(!sibling_with_suffix(&destination, ".restore-staging.db").exists());
    }

    fn static_status_script(dir: &Path) -> PathBuf {
        status_script_for_fixture(
            dir,
            "Updater status for x: 0 projection(s), 0 with a run record; snapshot at 1 ms.\nNo updater run records.\nRead-only: projection rows, registry records, and fence probes only; no chain observation, no maintenance hold.",
        )
    }

    fn destination_with_sidecars(dir: &Path, name: &str) -> PathBuf {
        let destination = make_database(dir, name);
        let wal = append_suffix(&destination, "-wal");
        let shm = append_suffix(&destination, "-shm");
        let journal = append_suffix(&destination, "-journal");
        std::fs::write(&wal, b"wal-sidecar-bytes").unwrap();
        std::fs::write(&shm, b"shm-sidecar-bytes").unwrap();
        std::fs::write(&journal, b"hot-journal-bytes").unwrap();
        let stale_temp = sibling_with_suffix(&destination, ".tmp-stale");
        std::fs::write(&stale_temp, b"stale-temp-bytes").unwrap();
        destination
    }

    fn snapshot_original_set(destination: &Path) -> Vec<(PathBuf, String)> {
        let mut entries = Vec::new();
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let path = append_suffix(destination, suffix);
            if path.exists() {
                entries.push((path.clone(), sha256_file(&path).unwrap()));
            }
        }
        let stale_temp = sibling_with_suffix(destination, ".tmp-stale");
        if stale_temp.exists() {
            entries.push((stale_temp.clone(), sha256_file(&stale_temp).unwrap()));
        }
        entries.sort_by(|left, right| left.0.cmp(&right.0));
        entries
    }

    fn assert_original_set(destination: &Path, expected: &[(PathBuf, String)]) {
        let actual = snapshot_original_set(destination);
        assert_eq!(actual, expected.to_vec());
        for (path, _) in expected {
            assert!(path.exists(), "original file {} missing", path.display());
        }
    }

    fn assert_no_restore_artifacts(destination: &Path) {
        assert!(!restore_manifest_path(destination).exists());
        let parent = parent_dir(destination);
        let names: Vec<String> = fs::read_dir(parent)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        for name in names {
            assert!(
                !name.contains(".restore-staging")
                    && !name.contains(".restore-validation")
                    && !name.contains(".restore-quarantine")
                    && !name.contains(".restore-golden-source")
                    && !name.contains(".restore-manifest.json.tmp-"),
                "leftover restore artifact {name}"
            );
        }
        assert!(!sibling_with_suffix(destination, ".restore-staging.db").exists());
        assert!(!sibling_with_suffix(destination, ".restore-staging.building").exists());
        assert!(!sibling_with_suffix(destination, ".restore-validation").exists());
        assert!(!sibling_with_suffix(destination, ".restore-quarantine").exists());
        assert!(!sibling_with_suffix(destination, ".restore-golden-source.db").exists());
    }

    fn fixture_with_sidecars(
        dir: &Path,
    ) -> (PathBuf, String, PathBuf, Vec<(PathBuf, String)>, PathBuf) {
        let source = make_database(dir, "source.db");
        let backup = dir.join("source.db.bak");
        let digest = backup_of(&source, &backup);
        let destination = destination_with_sidecars(dir, "destination.db");
        let originals = snapshot_original_set(&destination);
        let previous = static_status_script(dir);
        (backup, digest, destination, originals, previous)
    }

    #[expect(clippy::unnecessary_wraps)]
    fn catch_crash(
        request: &RestoreRequest,
        point: &'static str,
    ) -> Result<RestoreReport, DbError> {
        let mut hook = move |candidate: &str| {
            if candidate == point {
                FaultDecision::Crash
            } else {
                FaultDecision::Continue
            }
        };
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            restore_database_impl(request, &mut hook)
        }))
        .unwrap_err();
        Ok(RestoreReport {
            source: request.source.clone(),
            destination: request.destination.clone(),
            backup_sha256: String::new(),
            schema_version: 0,
            stage_a_probes: 0,
            golden_exit_code: 0,
            stage_b_exit_code: 0,
            normalized_golden: String::new(),
        })
    }

    fn request_with_simple_probe(
        backup: &Path,
        destination: &Path,
        digest: &str,
        previous: &Path,
    ) -> RestoreRequest {
        request_for(
            backup,
            destination,
            digest,
            previous,
            vec![RowProbe::new(
                "SELECT schema_version FROM _degenbot_db_schema_version",
                JsonValue::from(RUST_SCHEMA_VERSION),
            )],
        )
    }

    #[test]
    fn pre_publish_faults_auto_roll_back_originals_and_clean_artifacts() {
        let points = [
            "after-golden-source-copy",
            "after-staging-copy",
            "after-staging-fsync",
            "after-staging-rename",
            "after-stage-verify",
            "after-staged-manifest",
            "after-quarantining-manifest",
            "after-quarantine-dir",
            "during-quarantine-moves",
            "after-quarantine-moves",
            "after-quarantined-manifest",
            "after-publishing-manifest",
            "after-publish-rename",
            "after-publish-fsync",
        ];
        for point in points {
            let dir = tempfile::tempdir().unwrap();
            let (backup, digest, destination, originals, previous) =
                fixture_with_sidecars(dir.path());
            let request = request_with_simple_probe(&backup, &destination, &digest, &previous);
            let mut hook = move |candidate: &str| {
                if candidate == point {
                    FaultDecision::Error
                } else {
                    FaultDecision::Continue
                }
            };
            let error = restore_database_impl(&request, &mut hook).unwrap_err();
            assert!(matches!(error, DbError::Io(_)), "{point}: {error:?}");
            assert_original_set(&destination, &originals);
            assert_no_restore_artifacts(&destination);
            assert_eq!(
                recover_interrupted_restore_impl(&destination, &mut no_fault).unwrap(),
                RecoverOutcome::NoManifest,
                "{point}"
            );
        }
    }

    #[test]
    fn crash_recovery_follows_every_manifest_phase_and_is_idempotent() {
        let rollback_points = [
            "after-staged-manifest",
            "after-quarantining-manifest",
            "after-quarantine-dir",
            "during-quarantine-moves",
            "after-quarantine-moves",
            "after-quarantined-manifest",
            "after-publishing-manifest",
            "after-publish-rename",
            "after-publish-fsync",
            "after-published-manifest",
            "during-stage-a",
            "after-stage-a",
            "after-stage-b-copy",
            "during-stage-b",
            "after-stage-b",
        ];
        for point in rollback_points {
            let dir = tempfile::tempdir().unwrap();
            let (backup, digest, destination, originals, previous) =
                fixture_with_sidecars(dir.path());
            let request = request_with_simple_probe(&backup, &destination, &digest, &previous);
            catch_crash(&request, point).unwrap();
            assert!(restore_manifest_path(&destination).exists(), "{point}");
            assert_eq!(
                recover_interrupted_restore_impl(&destination, &mut no_fault).unwrap(),
                RecoverOutcome::RolledBack,
                "{point}"
            );
            assert_original_set(&destination, &originals);
            assert_no_restore_artifacts(&destination);
            assert_eq!(
                recover_interrupted_restore_impl(&destination, &mut no_fault).unwrap(),
                RecoverOutcome::NoManifest,
                "{point}"
            );
            let (_db, state) = crate::DegenbotDb::open(&destination).unwrap();
            assert!(
                matches!(state, crate::SchemaState::RustOwned { .. }),
                "{point}"
            );
        }

        let commit_points = [
            "after-verified-manifest",
            "after-committed-manifest",
            "during-committed-cleanup",
            "after-committed-quarantine-removed",
            "after-committed-staging-removed",
            "after-committed-copy-removed",
            "before-manifest-removed",
        ];
        for point in commit_points {
            let dir = tempfile::tempdir().unwrap();
            let (backup, digest, destination, _originals, previous) =
                fixture_with_sidecars(dir.path());
            let request = request_with_simple_probe(&backup, &destination, &digest, &previous);
            catch_crash(&request, point).unwrap();
            assert!(restore_manifest_path(&destination).exists(), "{point}");
            assert_eq!(
                recover_interrupted_restore_impl(&destination, &mut no_fault).unwrap(),
                RecoverOutcome::CompletedCommitted,
                "{point}"
            );
            assert_eq!(sha256_file(&destination).unwrap(), digest, "{point}");
            assert_no_restore_artifacts(&destination);
            assert_eq!(
                recover_interrupted_restore_impl(&destination, &mut no_fault).unwrap(),
                RecoverOutcome::NoManifest,
                "{point}"
            );
        }
    }

    #[test]
    #[expect(clippy::manual_let_else)]
    fn post_publish_faults_hold_published_and_recovery_rolls_back() {
        let points = [
            "after-published-manifest",
            "during-stage-a",
            "after-stage-a",
            "after-stage-b-copy",
            "during-stage-b",
            "after-stage-b",
        ];
        for point in points {
            let dir = tempfile::tempdir().unwrap();
            let (backup, digest, destination, originals, previous) =
                fixture_with_sidecars(dir.path());
            let request = request_with_simple_probe(&backup, &destination, &digest, &previous);
            let mut hook = move |candidate: &str| {
                if candidate == point {
                    FaultDecision::Error
                } else {
                    FaultDecision::Continue
                }
            };
            let error = restore_database_impl(&request, &mut hook).unwrap_err();
            assert!(matches!(error, DbError::Io(_)), "{point}: {error:?}");
            let manifest = read_restore_manifest(&destination).unwrap().unwrap();
            assert_eq!(manifest.phase, RestorePhase::Published, "{point}");
            assert_eq!(sha256_file(&destination).unwrap(), digest, "{point}");
            assert!(manifest.quarantine_dir.exists(), "{point}");
            let open_error = match crate::DegenbotDb::open(&destination) {
                Ok(_) => panic!("normal open must refuse PUBLISHED hold"),
                Err(error) => error,
            };
            assert!(
                matches!(open_error, DbError::RecoveryRequired { .. }),
                "{point}"
            );
            assert_eq!(
                recover_interrupted_restore_impl(&destination, &mut no_fault).unwrap(),
                RecoverOutcome::RolledBack,
                "{point}"
            );
            assert_original_set(&destination, &originals);
            assert_no_restore_artifacts(&destination);
        }
    }

    #[test]
    fn stage_a_row_probe_failure_holds_published_until_recover() {
        let dir = tempfile::tempdir().unwrap();
        let (backup, digest, destination, originals, previous) = fixture_with_sidecars(dir.path());
        let request = request_for(
            &backup,
            &destination,
            &digest,
            &previous,
            vec![RowProbe::new(
                "SELECT schema_version FROM _degenbot_db_schema_version",
                JsonValue::from(999),
            )],
        );
        let error = restore_database_impl(&request, &mut no_fault).unwrap_err();
        assert!(
            matches!(error, DbError::RestoreValidationFailed { ref stage, .. } if stage == "stage_a"),
            "{error:?}"
        );
        let manifest = read_restore_manifest(&destination).unwrap().unwrap();
        assert_eq!(manifest.phase, RestorePhase::Published);
        assert_eq!(sha256_file(&destination).unwrap(), digest);
        assert_eq!(
            recover_interrupted_restore_impl(&destination, &mut no_fault).unwrap(),
            RecoverOutcome::RolledBack
        );
        assert_original_set(&destination, &originals);
        assert_no_restore_artifacts(&destination);
    }

    #[test]
    fn stage_b_wrong_deterministic_field_holds_published_until_recover() {
        let dir = tempfile::tempdir().unwrap();
        let source = make_database(dir.path(), "source.db");
        let backup = dir.path().join("source.db.bak");
        let digest = backup_of(&source, &backup);
        let destination = destination_with_sidecars(dir.path(), "destination.db");
        let originals = snapshot_original_set(&destination);
        let script = r#"#!/bin/sh
case "$2" in
  *restore-golden-source.db) block=100 ;;
  *) block=999 ;;
esac
cat <<EOF
Updater status for x: 1 projection(s), 0 with a run record; snapshot at 1 ms.
pool-exchange:8453:1 (uniswap_v3, chain 8453, active)
  cursor: origin forward, block $block, hash 0xabc
  continuous eligibility: not_evaluated (no continuous evaluation recorded)
  record: none
  health: not applicable (no run record)
No updater run records.
Read-only: projection rows, registry records, and fence probes only; no chain observation, no maintenance hold.
EOF
exit 0
"#;
        let previous = write_status_script(dir.path(), script);
        let request = request_with_simple_probe(&backup, &destination, &digest, &previous);
        let error = restore_database_impl(&request, &mut no_fault).unwrap_err();
        assert!(
            matches!(error, DbError::RestoreValidationFailed { ref stage, .. } if stage == "stage_b"),
            "{error:?}"
        );
        let manifest = read_restore_manifest(&destination).unwrap().unwrap();
        assert_eq!(manifest.phase, RestorePhase::Published);
        assert_eq!(sha256_file(&destination).unwrap(), digest);
        assert_eq!(
            recover_interrupted_restore_impl(&destination, &mut no_fault).unwrap(),
            RecoverOutcome::RolledBack
        );
        assert_original_set(&destination, &originals);
        assert_no_restore_artifacts(&destination);
    }

    #[test]
    #[expect(clippy::semicolon_if_nothing_returned)]
    fn active_record_repeated_invocation_normalizes_clock_path_fence_and_heartbeat() {
        let dir = tempfile::tempdir().unwrap();
        let source = make_database(dir.path(), "source.db");
        {
            let conn = Connection::open(&source).unwrap();
            conn.execute_batch(
                "INSERT INTO updater_run_registry (projection_key, database_identity, run_id, writer_epoch, process_id, mode, lifecycle, disposition, record_origin, record_version) VALUES ('pool-exchange:8453:1','x',1,1,1,'continuous','following','clean','run_owned',3);",
            )
            .unwrap();
        }
        let backup = dir.path().join("source.db.bak");
        let digest = backup_of(&source, &backup);
        let destination = make_database(dir.path(), "destination.db");
        let counter = dir.path().join("status-counter");
        let script = format!(
            r#"#!/bin/sh
counter={}
count=$(cat "$counter" 2>/dev/null || echo 0)
count=$((count + 1))
printf '%s' "$count" > "$counter"
if [ "$count" -eq 1 ]; then
  snapshot=1000
  continuous=111
  ack=222
  device=111
  inode=222
  health="live (fence held, heartbeat 5 ms old; cursor lag not evaluated, this read takes no chain observation)"
else
  snapshot=9999
  continuous=999
  ack=888
  device=333
  inode=444
  health="stale (no heartbeat on the record)"
fi
cat <<EOF
Updater status for $2: 1 projection(s), 1 with a run record; snapshot at $snapshot ms.
pool-exchange:8453:1 (uniswap_v3, chain 8453, active)
  cursor: origin forward, block 100, hash 0xabc
  continuous eligibility: eligible (observed finalized 100 at $continuous ms)
  record: lifecycle following, disposition clean, stop reason none, version 3, origin run_owned, mode continuous
  clear ack: version 3 at $ack ms, reason operator (satisfied; device $device inode $inode acknowledged)
  last error: fence device $device inode $inode held
  health: $health
Most severe outstanding disposition: clean (1 record(s)).
Read-only: projection rows, registry records, and fence probes only; no chain observation, no maintenance hold.
EOF
exit 0
"#,
            counter.display()
        );
        let previous = write_status_script(dir.path(), &script);
        let request = request_with_simple_probe(&backup, &destination, &digest, &previous);
        let report = restore_database_impl(&request, &mut no_fault).unwrap();
        assert_eq!(report.stage_b_exit_code, 0);
        assert!(report
            .normalized_golden
            .contains("cursor: origin forward, block 100, hash 0xabc"));
        assert!(report.normalized_golden.contains("health: <HEALTH>"));
        assert!(report.normalized_golden.contains("<DEVICE>"));
        assert!(report.normalized_golden.contains("<INODE>"));
        assert!(report.normalized_golden.contains("<TIME>"))
    }

    #[test]
    fn recover_cleanup_failure_retains_manifest_and_retry_completes() {
        let dir = tempfile::tempdir().unwrap();
        let (backup, digest, destination, originals, previous) = fixture_with_sidecars(dir.path());
        let request = request_with_simple_probe(&backup, &destination, &digest, &previous);
        catch_crash(&request, "after-published-manifest").unwrap();
        let manifest_path = restore_manifest_path(&destination);
        let mut failing_cleanup = |point: &str| {
            if point == "recovery-cleanup" {
                FaultDecision::Error
            } else {
                FaultDecision::Continue
            }
        };
        let error =
            recover_interrupted_restore_impl(&destination, &mut failing_cleanup).unwrap_err();
        match error {
            DbError::RestoreRecoveryFailed {
                manifest_path: reported,
                ..
            } => assert_eq!(reported, manifest_path.display().to_string()),
            other => panic!("expected RestoreRecoveryFailed, got {other:?}"),
        }
        assert!(manifest_path.exists());
        assert!(sibling_with_suffix(&destination, ".restore-quarantine").exists());
        assert_eq!(
            recover_interrupted_restore_impl(&destination, &mut no_fault).unwrap(),
            RecoverOutcome::RolledBack
        );
        assert_original_set(&destination, &originals);
        assert_no_restore_artifacts(&destination);
    }

    #[test]
    fn live_destination_participant_refuses_restore_without_mutation() {
        let dir = tempfile::tempdir().unwrap();
        let (backup, digest, destination, originals, previous) = fixture_with_sidecars(dir.path());
        let request = request_with_simple_probe(&backup, &destination, &digest, &previous);
        let participant = crate::maintenance::ParticipantGuard::acquire(&destination).unwrap();
        let mut hook = no_fault;
        let error = restore_database_impl(&request, &mut hook).unwrap_err();
        assert!(
            matches!(error, DbError::MaintenanceHeld { .. }),
            "{error:?}"
        );
        assert_original_set(&destination, &originals);
        assert_no_restore_artifacts(&destination);
        drop(participant);
        restore_database_impl(&request, &mut hook).unwrap();
        assert_eq!(sha256_file(&destination).unwrap(), digest);
        assert_no_restore_artifacts(&destination);
    }

    #[test]
    fn public_restore_and_recover_api_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let (backup, digest, destination, _originals, previous) = fixture_with_sidecars(dir.path());
        let request = request_with_simple_probe(&backup, &destination, &digest, &previous);
        let report = crate::ops::restore_database(&request).unwrap();
        assert_eq!(report.schema_version, RUST_SCHEMA_VERSION);
        assert_eq!(sha256_file(&destination).unwrap(), digest);
        assert_eq!(
            crate::ops::recover_interrupted_restore(&destination).unwrap(),
            RecoverOutcome::NoManifest
        );
    }

    #[test]
    fn staged_recovery_cleans_complete_staging_set_and_leaves_destination_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let (backup, digest, destination, originals, previous) = fixture_with_sidecars(dir.path());
        let request = request_with_simple_probe(&backup, &destination, &digest, &previous);
        catch_crash(&request, "after-staged-manifest").unwrap();
        let staging = sibling_with_suffix(&destination, ".restore-staging.db");
        for suffix in ["-wal", "-shm", "-journal", ".tmp-validation"] {
            std::fs::write(append_suffix(&staging, suffix), b"staging-sidecar").unwrap();
        }
        let build = sibling_with_suffix(&destination, ".restore-staging.building");
        std::fs::write(&build, b"staging-build").unwrap();
        let validation = sibling_with_suffix(&destination, ".restore-validation");
        std::fs::create_dir_all(&validation).unwrap();
        std::fs::write(validation.join("leftover.db"), b"validation-leftover").unwrap();
        let quarantine = sibling_with_suffix(&destination, ".restore-quarantine");
        std::fs::create_dir_all(&quarantine).unwrap();
        let manifest_before = read_restore_manifest(&destination).unwrap().unwrap();
        assert_eq!(manifest_before.phase, RestorePhase::Staged);
        assert_eq!(
            recover_interrupted_restore_impl(&destination, &mut no_fault).unwrap(),
            RecoverOutcome::RolledBack
        );
        assert_original_set(&destination, &originals);
        assert_no_restore_artifacts(&destination);
    }

    #[test]
    fn canonical_normalizer_is_deterministic_and_rejects_unsupported_active_shapes() {
        let golden = "Updater status for /tmp/a.db: 1 projection(s), 1 with a run record; snapshot at 100 ms.\npool-exchange:1:1 (uniswap_v3, chain 1, active)\n  cursor: origin forward, block 7, hash 0xabc\n  continuous eligibility: eligible (observed finalized 7 at 100 ms)\n  record: lifecycle following, disposition clean, stop reason none, version 1, origin run_owned, mode continuous\n  clear ack: version 1 at 200 ms, reason operator (satisfied; device 11 inode 22 acknowledged)\n  last error: fence device 11 inode 22 held\n  health: live (fence held, heartbeat 5 ms old)\nMost severe outstanding disposition: clean (1 record(s)).\nRead-only: projection rows, registry records, and fence probes only; no chain observation, no maintenance hold.";
        let variant = "Updater status for /tmp/b.db: 1 projection(s), 1 with a run record; snapshot at 999 ms.\npool-exchange:1:1 (uniswap_v3, chain 1, active)\n  cursor: origin forward, block 7, hash 0xabc\n  continuous eligibility: eligible (observed finalized 7 at 999 ms)\n  record: lifecycle following, disposition clean, stop reason none, version 1, origin run_owned, mode continuous\n  clear ack: version 1 at 888 ms, reason operator (satisfied; device 33 inode 44 acknowledged)\n  last error: fence device 33 inode 44 held\n  health: stale (no heartbeat on the record)\nMost severe outstanding disposition: clean (1 record(s)).\nRead-only: projection rows, registry records, and fence probes only; no chain observation, no maintenance hold.";
        let normalized_golden = canonicalize_status_output(golden).unwrap();
        let normalized_variant = canonicalize_status_output(variant).unwrap();
        assert_eq!(normalized_golden, normalized_variant);
        assert!(normalized_golden.contains("cursor: origin forward, block 7, hash 0xabc"));
        assert!(normalized_golden.contains("version 1, origin run_owned, mode continuous"));

        let malformed = "Updater status for /tmp/a.db: 1 projection(s), 1 with a run record; snapshot at 1 ms.\npool-exchange:1:1 (uniswap_v3, chain 1, active)\n  record: lifecycle following, disposition clean\n  health: live\n";
        assert!(matches!(
            canonicalize_status_output(malformed),
            Err(DbError::RestoreUnsupportedValidation { .. })
        ));
        let unknown_detail = "Updater status for /tmp/a.db: 1 projection(s), 1 with a run record; snapshot at 1 ms.\npool-exchange:1:1 (uniswap_v3, chain 1, active)\n  record: lifecycle following, disposition clean, stop reason none, version 1, origin run_owned, mode continuous\n  novel detail: value\n  health: live\n";
        assert!(matches!(
            canonicalize_status_output(unknown_detail),
            Err(DbError::RestoreUnsupportedValidation { .. })
        ));
    }
}
