//! End-to-end CLI restore/recovery drills over the public
//! `degenbot-cli-core` command surface and `degenbot_db::restore` core.
//!
//! The drills start only from documented operator artifacts: a verified backup
//! path + digest, a Stage-A row probe, the expected schema version, and the
//! required previous release binary (a script emulating the old binary's
//! read-only `--database <copy> database status` invocation). Crash and fault
//! drills drive `DEGENBOT_RESTORE_FAULT`; all tests serialize that process-global
//! environment variable behind one lock.
#![expect(
    clippy::unwrap_used,
    clippy::panic,
    clippy::too_many_lines,
    reason = "restore drill assertions are intentionally exhaustive"
)]

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, OnceLock};

use degenbot_cli_core::{
    database_backup_path, run, CliContext, CliError, Command, CommandOutcome, CommandReport,
    DatabaseCommand, DatabaseReport, ExitCode, Prompter,
};
use degenbot_config::MapEnv;
use degenbot_db::ops::{self, RecoverOutcome, RestorePhase};
use degenbot_db::schema::RUST_SCHEMA_VERSION;
use degenbot_db::{DbError, MaintenanceGuard, ParticipantGuard};
use tempfile::TempDir;

struct NoPrompt;

impl Prompter for NoPrompt {
    fn confirm(&self, _message: &str, default: bool) -> bool {
        default
    }
}

struct RecordingPrompter {
    answer: bool,
    asked: std::cell::RefCell<Vec<String>>,
}

impl RecordingPrompter {
    fn new(answer: bool) -> Self {
        Self {
            answer,
            asked: std::cell::RefCell::new(Vec::new()),
        }
    }

    fn asked(&self) -> Vec<String> {
        self.asked.borrow().clone()
    }
}

impl Prompter for RecordingPrompter {
    fn confirm(&self, message: &str, _default: bool) -> bool {
        self.asked.borrow_mut().push(message.to_string());
        self.answer
    }
}

fn env() -> MapEnv {
    MapEnv::new(BTreeMap::new())
}

fn env_lock() -> MutexGuard<'static, ()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

struct FaultGuard;

impl FaultGuard {
    fn set(value: &str) -> Self {
        std::env::set_var("DEGENBOT_RESTORE_FAULT", value);
        Self
    }
}

impl Drop for FaultGuard {
    fn drop(&mut self) {
        std::env::remove_var("DEGENBOT_RESTORE_FAULT");
    }
}

fn run_db(command: DatabaseCommand, path: &Path, prompter: &dyn Prompter) -> CommandOutcome {
    let env = env();
    let ctx = CliContext::new(&env).with_database(path.display().to_string());
    run(&Command::Database(command), &ctx, prompter)
}

fn run_restore_command(command: DatabaseCommand, prompter: &dyn Prompter) -> CommandOutcome {
    let env = env();
    let ctx = CliContext::new(&env);
    run(&Command::Database(command), &ctx, prompter)
}

fn make_database(dir: &Path, name: &str) -> PathBuf {
    let path = dir.join(name);
    ops::create_new_database(&path).unwrap();
    path
}

fn sha256_file(path: &Path) -> String {
    let output = std::process::Command::new("sha256sum")
        .arg(path)
        .output()
        .unwrap();
    assert!(output.status.success(), "sha256sum failed");
    String::from_utf8_lossy(&output.stdout)
        .split_whitespace()
        .next()
        .unwrap()
        .to_string()
}

fn make_verified_backup(dir: &Path, name: &str) -> (PathBuf, PathBuf, String) {
    let source = make_database(dir, name);
    let backup = database_backup_path(&source);
    let outcome = run_db(DatabaseCommand::Backup, &source, &NoPrompt);
    assert_eq!(outcome.exit_code, ExitCode::Success);
    assert!(backup.is_file());
    let digest = sha256_file(&backup);
    (source, backup, digest)
}

fn write_script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, body).unwrap();
    let mut permissions = fs::metadata(&path).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&path, permissions).unwrap();
    path
}

#[expect(clippy::needless_raw_string_hashes)]
fn static_previous_binary(dir: &Path) -> PathBuf {
    write_script(
        dir,
        "previous-degenbot",
        r#"#!/bin/sh
cat <<'EOF'
Updater status for x: 0 projection(s), 0 with a run record; snapshot at 1 ms.
No updater run records.
Read-only: projection rows, registry records, and fence probes only; no chain observation, no maintenance hold.
EOF
exit 0
"#,
    )
}

fn row_probe_inline() -> String {
    format!(
        r#"{{"sql":"SELECT schema_version FROM _degenbot_db_schema_version","expected":{RUST_SCHEMA_VERSION}}}"#
    )
}

fn restore_command(
    backup: &Path,
    destination: &Path,
    digest: &str,
    previous: &Path,
    row_probe: &str,
    json: bool,
) -> DatabaseCommand {
    DatabaseCommand::Restore {
        source: Some(backup.to_path_buf()),
        destination: Some(destination.to_path_buf()),
        expect_sha256: Some(digest.to_string()),
        expect_schema_version: Some(RUST_SCHEMA_VERSION),
        row_probes: vec![row_probe.to_string()],
        previous_binary: Some(previous.to_path_buf()),
        force: true,
        json,
    }
}

fn append_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut value = path.as_os_str().to_os_string();
    value.push(suffix);
    PathBuf::from(value)
}

fn seed_sidecars(
    destination: &Path,
    wal: bool,
    shm: bool,
    journal: bool,
) -> Vec<(PathBuf, String)> {
    if wal {
        fs::write(append_suffix(destination, "-wal"), b"wal-sidecar-bytes").unwrap();
    }
    if shm {
        fs::write(append_suffix(destination, "-shm"), b"shm-sidecar-bytes").unwrap();
    }
    if journal {
        fs::write(append_suffix(destination, "-journal"), b"hot-journal-bytes").unwrap();
    }
    let stale_temp = append_suffix(destination, ".tmp-stale");
    fs::write(&stale_temp, b"stale-temp-bytes").unwrap();
    snapshot_original_set(destination)
}

fn snapshot_original_set(destination: &Path) -> Vec<(PathBuf, String)> {
    let mut entries = Vec::new();
    for suffix in ["", "-wal", "-shm", "-journal", ".tmp-stale"] {
        let path = append_suffix(destination, suffix);
        if path.exists() {
            entries.push((path.clone(), sha256_file(&path)));
        }
    }
    entries.sort_by(|left, right| left.0.cmp(&right.0));
    entries
}

fn assert_original_set(destination: &Path, expected: &[(PathBuf, String)]) {
    assert_eq!(snapshot_original_set(destination), expected.to_vec());
}

fn assert_no_restore_artifacts(destination: &Path) {
    let parent = destination.parent().unwrap();
    for entry in fs::read_dir(parent).unwrap() {
        let name = entry.unwrap().file_name().to_string_lossy().into_owned();
        assert!(
            !name.contains(".restore-"),
            "leftover restore artifact {name}"
        );
    }
    assert!(!ops::restore_manifest_path(destination).exists());
}

fn assert_openable(path: &Path) {
    let (_db, state) = degenbot_db::DegenbotDb::open(path).unwrap();
    assert!(matches!(state, degenbot_db::SchemaState::RustOwned { .. }));
}

fn assert_recovery_required(outcome: &CommandOutcome) {
    assert_eq!(outcome.exit_code, ExitCode::Unavailable);
    assert_eq!(outcome.exit_code.code(), 69);
    assert!(
        matches!(outcome.error(), Some(CliError::RecoveryRequired { .. })),
        "expected RecoveryRequired, got {:?}",
        outcome.error()
    );
    assert!(outcome
        .error()
        .unwrap()
        .message()
        .contains("RecoveryRequired"));
}

fn recover_command(destination: &Path, json: bool) -> DatabaseCommand {
    DatabaseCommand::Recover {
        destination: destination.to_path_buf(),
        json,
    }
}

#[test]
fn cli_restore_success_from_documented_artifacts_validates_stages_and_cleans_up() {
    let _lock = env_lock();
    let dir = TempDir::new().unwrap();
    let (_source, backup, digest) = make_verified_backup(dir.path(), "source.db");
    let destination = make_database(dir.path(), "destination.db");
    let originals = seed_sidecars(&destination, true, true, true);
    let audit = dir.path().join("stage-b-audit.txt");
    let previous = write_script(
        dir.path(),
        "previous-degenbot",
        &format!(
            r#"#!/bin/sh
db='{}'
audit='{}'
manifest="${{db}}.restore-manifest.json"
copy="$2"
case "$2" in
  *restore-golden-source.db)
    if [ -e "${{copy}}.restore-manifest.json" ]; then echo "golden source copy carries manifest" >&2; exit 7; fi
    ;;
  *)
    if [ ! -e "$manifest" ]; then echo "live manifest missing during Stage B" >&2; exit 8; fi
    grep -q '"phase"[[:space:]]*:[[:space:]]*"PUBLISHED"' "$manifest" || {{ echo "manifest not PUBLISHED during Stage B" >&2; exit 9; }}
    if [ -e "${{copy}}.restore-manifest.json" ]; then echo "validation copy carries manifest" >&2; exit 10; fi
    if [ ! -e "$db" ]; then echo "live destination missing during Stage B" >&2; exit 11; fi
    if [ ! -d "${{db}}.restore-quarantine" ]; then echo "quarantine missing during Stage B" >&2; exit 12; fi
    if [ ! -e "${{db}}.maintenance.lock" ]; then echo "destination fence lock missing during Stage B" >&2; exit 13; fi
    printf 'stage_b_observed\n' > "$audit"
    ;;
esac
cat <<'EOF'
Updater status for x: 0 projection(s), 0 with a run record; snapshot at 1 ms.
No updater run records.
Read-only: projection rows, registry records, and fence probes only; no chain observation, no maintenance hold.
EOF
exit 0
"#,
            destination.display(),
            audit.display(),
        ),
    );
    let row_probe = row_probe_inline();
    let outcome = run_restore_command(
        restore_command(&backup, &destination, &digest, &previous, &row_probe, false),
        &NoPrompt,
    );
    assert_eq!(outcome.exit_code, ExitCode::Success);
    let CommandReport::Database(DatabaseReport::Restored {
        destination: reported,
        report,
        json,
    }) = outcome.report().unwrap()
    else {
        panic!("expected Restored report");
    };
    assert_eq!(reported, &destination);
    assert!(!*json);
    assert_eq!(report.schema_version, RUST_SCHEMA_VERSION);
    assert_eq!(report.stage_a_probes, 1);
    assert_eq!(report.golden_exit_code, 0);
    assert_eq!(report.stage_b_exit_code, 0);
    assert_eq!(report.backup_sha256, digest);
    assert!(
        audit.is_file(),
        "Stage B observed the held live destination"
    );
    let lines = outcome.report().unwrap().render_lines();
    let text = lines.join("\n");
    assert!(text.contains("Stage A passed"), "{text}");
    assert!(text.contains("Stage B passed"), "{text}");
    assert!(text.contains("VERIFIED/COMMITTED"), "{text}");
    assert!(text.contains("manifest removed last"), "{text}");
    assert!(text.contains("destination fence released"), "{text}");
    assert_ne!(originals.len(), 0);
    assert_eq!(sha256_file(&destination), digest);
    assert_no_restore_artifacts(&destination);
    assert!(
        MaintenanceGuard::acquire(&destination).is_ok(),
        "fence released"
    );
    assert_openable(&destination);
}

#[test]
fn cli_restore_json_output_is_stable_and_documented() {
    let _lock = env_lock();
    let dir = TempDir::new().unwrap();
    let (_source, backup, digest) = make_verified_backup(dir.path(), "source.db");
    let destination = make_database(dir.path(), "destination.db");
    let previous = static_previous_binary(dir.path());
    let probe_file = dir.path().join("probes.json");
    fs::write(&probe_file, row_probe_inline()).unwrap();
    let outcome = run_restore_command(
        restore_command(
            &backup,
            &destination,
            &digest,
            &previous,
            probe_file.to_str().unwrap(),
            true,
        ),
        &NoPrompt,
    );
    assert_eq!(outcome.exit_code, ExitCode::Success);
    let lines = outcome.report().unwrap().render_lines();
    assert_eq!(lines.len(), 1);
    let value: serde_json::Value = serde_json::from_str(&lines[0]).unwrap();
    for key in [
        "command",
        "outcome",
        "source",
        "destination",
        "backup_sha256",
        "schema_version",
        "stage_a",
        "stage_a_probes",
        "stage_b",
        "golden_exit_code",
        "stage_b_exit_code",
        "commit_phase",
        "staging",
        "validation_copy",
        "quarantine",
        "manifest",
        "fence",
    ] {
        assert!(value.get(key).is_some(), "missing JSON key {key}");
    }
    assert_eq!(value["command"], "database restore");
    assert_eq!(value["outcome"], "restored");
    assert_eq!(value["manifest"], "removed");
    assert_eq!(value["fence"], "released");
}

#[test]
fn cli_restore_confirmation_declined_leaves_destination_untouched() {
    let _lock = env_lock();
    let dir = TempDir::new().unwrap();
    let (_source, backup, digest) = make_verified_backup(dir.path(), "source.db");
    let destination = make_database(dir.path(), "destination.db");
    let originals = seed_sidecars(&destination, true, false, false);
    let previous = static_previous_binary(dir.path());
    let row_probe = row_probe_inline();
    let mut command = restore_command(&backup, &destination, &digest, &previous, &row_probe, false);
    if let DatabaseCommand::Restore { force, .. } = &mut command {
        *force = false;
    }
    let declined = RecordingPrompter::new(false);
    let outcome = run_restore_command(command.clone(), &declined);
    assert!(matches!(outcome.error(), Some(CliError::Aborted)));
    assert_eq!(declined.asked().len(), 1);
    assert!(declined.asked()[0].contains(&digest));
    assert_original_set(&destination, &originals);
    assert_no_restore_artifacts(&destination);
    let accepted = RecordingPrompter::new(true);
    let outcome = run_restore_command(command, &accepted);
    assert_eq!(outcome.exit_code, ExitCode::Success);
    assert_eq!(sha256_file(&destination), digest);
    assert_no_restore_artifacts(&destination);
}

#[test]
fn cli_restore_missing_previous_binary_rejects_before_any_mutation() {
    let _lock = env_lock();
    let dir = TempDir::new().unwrap();
    let (_source, backup, digest) = make_verified_backup(dir.path(), "source.db");
    let destination = make_database(dir.path(), "destination.db");
    let originals = seed_sidecars(&destination, true, true, true);
    let row_probe = row_probe_inline();
    let mut command = restore_command(
        &backup,
        &destination,
        &digest,
        &static_previous_binary(dir.path()),
        &row_probe,
        false,
    );
    if let DatabaseCommand::Restore {
        previous_binary, ..
    } = &mut command
    {
        *previous_binary = None;
    }
    let outcome = run_restore_command(command, &NoPrompt);
    assert_eq!(outcome.exit_code, ExitCode::Failure);
    assert!(
        matches!(outcome.error(), Some(CliError::InvalidArgument(message)) if message.contains("--previous-binary")),
        "{:?}",
        outcome.error()
    );
    assert_original_set(&destination, &originals);
    assert_no_restore_artifacts(&destination);
    assert!(!append_suffix(&destination, ".restore-staging.db").exists());
}

#[test]
fn cli_restore_live_destination_writer_excluded_and_destination_unchanged() {
    let _lock = env_lock();
    let dir = TempDir::new().unwrap();
    let (_source, backup, digest) = make_verified_backup(dir.path(), "source.db");
    let destination = make_database(dir.path(), "destination.db");
    let originals = seed_sidecars(&destination, true, true, false);
    let previous = static_previous_binary(dir.path());
    let row_probe = row_probe_inline();
    let participant = ParticipantGuard::acquire(&destination).unwrap();
    let outcome = run_restore_command(
        restore_command(&backup, &destination, &digest, &previous, &row_probe, false),
        &NoPrompt,
    );
    assert_eq!(outcome.exit_code, ExitCode::Failure);
    assert!(
        matches!(
            outcome.error(),
            Some(CliError::Database(DbError::MaintenanceHeld { .. }))
        ),
        "{:?}",
        outcome.error()
    );
    assert_original_set(&destination, &originals);
    assert_no_restore_artifacts(&destination);
    drop(participant);
    let outcome = run_restore_command(
        restore_command(&backup, &destination, &digest, &previous, &row_probe, false),
        &NoPrompt,
    );
    assert_eq!(outcome.exit_code, ExitCode::Success);
    assert_eq!(sha256_file(&destination), digest);
    assert_no_restore_artifacts(&destination);
}

#[test]
#[expect(clippy::used_underscore_binding)]
fn cli_restore_handles_wal_shm_hot_journal_and_combined_sidecars() {
    let _lock = env_lock();
    for (index, (wal, shm, journal)) in [
        (true, true, false),
        (false, false, true),
        (true, false, true),
    ]
    .into_iter()
    .enumerate()
    {
        let dir = TempDir::new().unwrap();
        let (_source, backup, digest) = make_verified_backup(dir.path(), "source.db");
        let destination = make_database(dir.path(), &format!("destination-{index}.db"));
        let _originals = seed_sidecars(&destination, wal, shm, journal);
        let previous = static_previous_binary(dir.path());
        let row_probe = row_probe_inline();
        let outcome = run_restore_command(
            restore_command(&backup, &destination, &digest, &previous, &row_probe, false),
            &NoPrompt,
        );
        assert_eq!(outcome.exit_code, ExitCode::Success);
        assert_eq!(sha256_file(&destination), digest);
        assert_no_restore_artifacts(&destination);
        assert!(!append_suffix(&destination, "-wal").exists());
        assert!(!append_suffix(&destination, "-journal").exists());
        assert_openable(&destination);
        // And a pre-publish fault restores every sidecar byte-for-byte.
        let dir2 = TempDir::new().unwrap();
        let (_s2, backup2, digest2) = make_verified_backup(dir2.path(), "source.db");
        let destination2 = make_database(dir2.path(), "destination.db");
        let originals2 = seed_sidecars(&destination2, wal, shm, journal);
        let previous2 = static_previous_binary(dir2.path());
        let _fault = FaultGuard::set("after-quarantining-manifest");
        let outcome = run_restore_command(
            restore_command(
                &backup2,
                &destination2,
                &digest2,
                &previous2,
                &row_probe,
                false,
            ),
            &NoPrompt,
        );
        assert_eq!(outcome.exit_code, ExitCode::Failure);
        assert_original_set(&destination2, &originals2);
        assert_no_restore_artifacts(&destination2);
        drop(_fault);
        assert_openable(&destination2);
    }
}

#[test]
fn cli_restore_fault_injection_after_every_mutation_restores_originals() {
    let _lock = env_lock();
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
        let dir = TempDir::new().unwrap();
        let (_source, backup, digest) = make_verified_backup(dir.path(), "source.db");
        let destination = make_database(dir.path(), "destination.db");
        let originals = seed_sidecars(&destination, true, true, true);
        let previous = static_previous_binary(dir.path());
        let row_probe = row_probe_inline();
        let fault = FaultGuard::set(point);
        let outcome = run_restore_command(
            restore_command(&backup, &destination, &digest, &previous, &row_probe, false),
            &NoPrompt,
        );
        assert_eq!(outcome.exit_code, ExitCode::Failure, "{point}: {outcome:?}");
        assert!(
            matches!(outcome.error(), Some(CliError::Database(DbError::Io(_)))),
            "{point}: {:?}",
            outcome.error()
        );
        assert_original_set(&destination, &originals);
        assert_no_restore_artifacts(&destination);
        assert_eq!(
            ops::recover_interrupted_restore(&destination).unwrap(),
            RecoverOutcome::NoManifest,
            "{point}"
        );
        drop(fault);
        assert_openable(&destination);
    }
}

#[test]
fn cli_restore_stage_validation_faults_hold_published_until_recover() {
    let _lock = env_lock();
    let points = [
        "after-published-manifest",
        "during-stage-a",
        "after-stage-a",
        "after-stage-b-copy",
        "during-stage-b",
        "after-stage-b",
    ];
    for point in points {
        let dir = TempDir::new().unwrap();
        let (_source, backup, digest) = make_verified_backup(dir.path(), "source.db");
        let destination = make_database(dir.path(), "destination.db");
        let originals = seed_sidecars(&destination, true, true, true);
        let previous = static_previous_binary(dir.path());
        let row_probe = row_probe_inline();
        let fault = FaultGuard::set(point);
        let outcome = run_restore_command(
            restore_command(&backup, &destination, &digest, &previous, &row_probe, false),
            &NoPrompt,
        );
        assert_eq!(outcome.exit_code, ExitCode::Failure, "{point}");
        assert!(
            matches!(outcome.error(), Some(CliError::Database(DbError::Io(_)))),
            "{point}: {:?}",
            outcome.error()
        );
        let manifest = ops::read_restore_manifest(&destination).unwrap().unwrap();
        assert_eq!(manifest.phase, RestorePhase::Published, "{point}");
        assert_eq!(sha256_file(&destination), digest, "{point}");
        assert!(manifest.quarantine_dir.exists(), "{point}");
        let inspect = run_db(DatabaseCommand::Inspect, &destination, &NoPrompt);
        assert_recovery_required(&inspect);
        drop(fault);
        let recovered = run_restore_command(recover_command(&destination, false), &NoPrompt);
        assert_eq!(recovered.exit_code, ExitCode::Success, "{point}");
        let CommandReport::Database(DatabaseReport::Recovered { outcome, .. }) =
            recovered.report().unwrap()
        else {
            panic!("expected Recovered report");
        };
        assert_eq!(*outcome, RecoverOutcome::RolledBack, "{point}");
        assert_original_set(&destination, &originals);
        assert_no_restore_artifacts(&destination);
        assert_openable(&destination);
    }
}

#[test]
fn cli_restore_crash_at_every_manifest_phase_recovers_exact_phase_outcome() {
    let _lock = env_lock();
    let rollback_phases = [
        ("after-staged-manifest", RestorePhase::Staged),
        ("after-quarantining-manifest", RestorePhase::Quarantining),
        ("after-quarantine-dir", RestorePhase::Quarantining),
        ("during-quarantine-moves", RestorePhase::Quarantining),
        ("after-quarantine-moves", RestorePhase::Quarantining),
        ("after-quarantined-manifest", RestorePhase::Quarantined),
        ("after-publishing-manifest", RestorePhase::Publishing),
        ("after-publish-rename", RestorePhase::Publishing),
        ("after-publish-fsync", RestorePhase::Publishing),
        ("after-published-manifest", RestorePhase::Published),
        ("during-stage-a", RestorePhase::Published),
        ("after-stage-a", RestorePhase::Published),
        ("after-stage-b-copy", RestorePhase::Published),
        ("during-stage-b", RestorePhase::Published),
        ("after-stage-b", RestorePhase::Published),
    ];
    for (point, expected_phase) in rollback_phases {
        let dir = TempDir::new().unwrap();
        let (_source, backup, digest) = make_verified_backup(dir.path(), "source.db");
        let destination = make_database(dir.path(), "destination.db");
        let originals = seed_sidecars(&destination, true, true, true);
        let previous = static_previous_binary(dir.path());
        let row_probe = row_probe_inline();
        let fault = FaultGuard::set(&format!("{point}:crash"));
        let crashed = std::panic::catch_unwind(AssertUnwindSafe(|| {
            run_restore_command(
                restore_command(&backup, &destination, &digest, &previous, &row_probe, false),
                &NoPrompt,
            )
        }));
        assert!(crashed.is_err(), "{point} must simulate a crash");
        drop(fault);
        let manifest = ops::read_restore_manifest(&destination).unwrap().unwrap();
        assert_eq!(manifest.phase, expected_phase, "{point}");
        assert!(ops::restore_manifest_path(&destination).exists(), "{point}");
        let inspect = run_db(DatabaseCommand::Inspect, &destination, &NoPrompt);
        assert_recovery_required(&inspect);
        let recovered = run_restore_command(recover_command(&destination, false), &NoPrompt);
        assert_eq!(recovered.exit_code, ExitCode::Success, "{point}");
        let CommandReport::Database(DatabaseReport::Recovered { outcome, .. }) =
            recovered.report().unwrap()
        else {
            panic!("expected Recovered report");
        };
        assert_eq!(*outcome, RecoverOutcome::RolledBack, "{point}");
        assert_original_set(&destination, &originals);
        assert_no_restore_artifacts(&destination);
        assert_eq!(
            ops::recover_interrupted_restore(&destination).unwrap(),
            RecoverOutcome::NoManifest,
            "{point}"
        );
        assert_openable(&destination);
    }

    let commit_phases = [
        ("after-verified-manifest", RestorePhase::Verified),
        ("after-committed-manifest", RestorePhase::Committed),
        ("during-committed-cleanup", RestorePhase::Committed),
        (
            "after-committed-quarantine-removed",
            RestorePhase::Committed,
        ),
        ("after-committed-staging-removed", RestorePhase::Committed),
        ("after-committed-copy-removed", RestorePhase::Committed),
        ("before-manifest-removed", RestorePhase::Committed),
    ];
    for (point, expected_phase) in commit_phases {
        let dir = TempDir::new().unwrap();
        let (_source, backup, digest) = make_verified_backup(dir.path(), "source.db");
        let destination = make_database(dir.path(), "destination.db");
        let _originals = seed_sidecars(&destination, true, true, true);
        let previous = static_previous_binary(dir.path());
        let row_probe = row_probe_inline();
        let fault = FaultGuard::set(&format!("{point}:crash"));
        let crashed = std::panic::catch_unwind(AssertUnwindSafe(|| {
            run_restore_command(
                restore_command(&backup, &destination, &digest, &previous, &row_probe, false),
                &NoPrompt,
            )
        }));
        assert!(crashed.is_err(), "{point} must simulate a crash");
        drop(fault);
        let manifest = ops::read_restore_manifest(&destination).unwrap().unwrap();
        assert_eq!(manifest.phase, expected_phase, "{point}");
        let recovered = run_restore_command(recover_command(&destination, false), &NoPrompt);
        assert_eq!(recovered.exit_code, ExitCode::Success, "{point}");
        let CommandReport::Database(DatabaseReport::Recovered { outcome, .. }) =
            recovered.report().unwrap()
        else {
            panic!("expected Recovered report");
        };
        assert_eq!(*outcome, RecoverOutcome::CompletedCommitted, "{point}");
        assert_eq!(sha256_file(&destination), digest, "{point}");
        assert_no_restore_artifacts(&destination);
        assert_eq!(
            ops::recover_interrupted_restore(&destination).unwrap(),
            RecoverOutcome::NoManifest,
            "{point}"
        );
        assert_openable(&destination);
    }
}

#[test]
#[expect(clippy::needless_borrow)]
fn cli_staged_recovery_cleans_complete_staging_set_and_dirs() {
    let _lock = env_lock();
    let dir = TempDir::new().unwrap();
    let (_source, backup, digest) = make_verified_backup(dir.path(), "source.db");
    let destination = make_database(dir.path(), "destination.db");
    let originals = seed_sidecars(&destination, true, true, true);
    let previous = static_previous_binary(dir.path());
    let row_probe = row_probe_inline();
    let fault = FaultGuard::set("after-staged-manifest:crash");
    let crashed = std::panic::catch_unwind(AssertUnwindSafe(|| {
        run_restore_command(
            restore_command(&backup, &destination, &digest, &previous, &row_probe, false),
            &NoPrompt,
        )
    }));
    assert!(crashed.is_err());
    drop(fault);
    // Destination main and sidecars are untouched at STAGED.
    assert_original_set(&destination, &originals);
    let staging = append_suffix(&destination, ".restore-staging.db");
    for suffix in ["-wal", "-shm", "-journal", ".tmp-validation"] {
        fs::write(append_suffix(&staging, &suffix), b"staging-sidecar").unwrap();
    }
    fs::write(
        append_suffix(&destination, ".restore-staging.building"),
        b"build",
    )
    .unwrap();
    let validation = append_suffix(&destination, ".restore-validation");
    fs::create_dir_all(&validation).unwrap();
    fs::write(validation.join("leftover.db"), b"leftover").unwrap();
    let quarantine = append_suffix(&destination, ".restore-quarantine");
    fs::create_dir_all(&quarantine).unwrap();
    let recovered = run_restore_command(recover_command(&destination, false), &NoPrompt);
    assert_eq!(recovered.exit_code, ExitCode::Success);
    assert_original_set(&destination, &originals);
    assert_no_restore_artifacts(&destination);
    assert!(!staging.exists());
    assert!(!validation.exists());
    assert!(!quarantine.exists());
    assert_openable(&destination);
}

#[test]
fn cli_recovery_cleanup_failure_retains_manifest_and_quarantine() {
    let _lock = env_lock();
    let dir = TempDir::new().unwrap();
    let (_source, backup, digest) = make_verified_backup(dir.path(), "source.db");
    let destination = make_database(dir.path(), "destination.db");
    let originals = seed_sidecars(&destination, true, true, true);
    let previous = static_previous_binary(dir.path());
    let row_probe = row_probe_inline();
    let fault = FaultGuard::set("after-published-manifest:crash");
    let crashed = std::panic::catch_unwind(AssertUnwindSafe(|| {
        run_restore_command(
            restore_command(&backup, &destination, &digest, &previous, &row_probe, false),
            &NoPrompt,
        )
    }));
    assert!(crashed.is_err());
    drop(fault);
    let manifest_path = ops::restore_manifest_path(&destination);
    assert!(manifest_path.exists());
    let quarantine = append_suffix(&destination, ".restore-quarantine");
    assert!(quarantine.exists());
    {
        let _cleanup_fault = FaultGuard::set("recovery-cleanup");
        let failed = run_restore_command(recover_command(&destination, false), &NoPrompt);
        assert_eq!(failed.exit_code, ExitCode::Failure);
        assert!(
            matches!(
                failed.error(),
                Some(CliError::Database(DbError::RestoreRecoveryFailed { .. }))
            ),
            "{:?}",
            failed.error()
        );
    }
    assert!(manifest_path.exists(), "cleanup failure retains manifest");
    assert!(quarantine.exists(), "cleanup failure retains quarantine");
    let recovered = run_restore_command(recover_command(&destination, false), &NoPrompt);
    assert_eq!(recovered.exit_code, ExitCode::Success);
    assert_original_set(&destination, &originals);
    assert_no_restore_artifacts(&destination);
    assert_openable(&destination);
}

#[test]
fn cli_committed_cleanup_failure_retains_manifest_and_retry_completes() {
    let _lock = env_lock();
    let dir = TempDir::new().unwrap();
    let (_source, backup, digest) = make_verified_backup(dir.path(), "source.db");
    let destination = make_database(dir.path(), "destination.db");
    let _originals = seed_sidecars(&destination, true, true, true);
    let previous = static_previous_binary(dir.path());
    let row_probe = row_probe_inline();
    let fault = FaultGuard::set("after-committed-manifest:crash");
    let crashed = std::panic::catch_unwind(AssertUnwindSafe(|| {
        run_restore_command(
            restore_command(&backup, &destination, &digest, &previous, &row_probe, false),
            &NoPrompt,
        )
    }));
    assert!(crashed.is_err());
    drop(fault);
    let manifest_path = ops::restore_manifest_path(&destination);
    assert!(manifest_path.exists());
    let quarantine = append_suffix(&destination, ".restore-quarantine");
    assert!(quarantine.exists());
    {
        let _cleanup_fault = FaultGuard::set("recovery-cleanup");
        let failed = run_restore_command(recover_command(&destination, false), &NoPrompt);
        assert_eq!(failed.exit_code, ExitCode::Failure);
        assert!(
            matches!(
                failed.error(),
                Some(CliError::Database(DbError::RestoreRecoveryFailed { .. }))
            ),
            "{:?}",
            failed.error()
        );
    }
    assert!(manifest_path.exists(), "cleanup failure retains manifest");
    assert!(quarantine.exists(), "cleanup failure retains quarantine");
    let recovered = run_restore_command(recover_command(&destination, false), &NoPrompt);
    assert_eq!(recovered.exit_code, ExitCode::Success);
    let CommandReport::Database(DatabaseReport::Recovered { outcome, .. }) =
        recovered.report().unwrap()
    else {
        panic!("expected Recovered report");
    };
    assert_eq!(*outcome, RecoverOutcome::CompletedCommitted);
    assert_eq!(sha256_file(&destination), digest);
    assert_no_restore_artifacts(&destination);
    assert_openable(&destination);
}

#[test]
fn cli_golden_derived_automatically_with_repeated_active_record_normalization() {
    let _lock = env_lock();
    let dir = TempDir::new().unwrap();
    let (_source, backup, digest) = make_verified_backup(dir.path(), "source.db");
    let counter = dir.path().join("status-counter");
    let previous = write_script(
        dir.path(),
        "previous-degenbot",
        &format!(
            r#"#!/bin/sh
counter='{}'
count=$(cat "$counter" 2>/dev/null || echo 0)
count=$((count + 1))
printf '%s' "$count" > "$counter"
case $(( (count - 1) % 6 + 1 )) in
  1) snapshot=1000; continuous=111; ack=222; device=111; inode=222; health="live (fence held, heartbeat 5 ms old; cursor lag not evaluated, this read takes no chain observation)"; fence="fence: held device $device inode $inode" ;;
  2) snapshot=9999; continuous=999; ack=888; device=333; inode=444; health="stale (no heartbeat on the record)"; fence="fence: held device $device inode $inode" ;;
  3) snapshot=2222; continuous=333; ack=444; device=555; inode=666; health="live (fence held, heartbeat 1 ms old; cursor lag not evaluated, this read takes no chain observation)"; fence="fence: replaced device $device inode $inode" ;;
  4) snapshot=3333; continuous=444; ack=555; device=777; inode=888; health="stale (heartbeat 600000 ms old)"; fence="fence: held device $device inode $inode" ;;
  5) snapshot=4444; continuous=555; ack=666; device=999; inode=1010; health="compromised (fence missing)"; fence="fence: missing" ;;
  6) snapshot=5555; continuous=666; ack=777; device=1212; inode=1313; health="not applicable (stopped run)"; fence="fence: free device $device inode $inode" ;;
esac
cat <<EOF
Updater status for $2: 1 projection(s), 1 with a run record; snapshot at $snapshot ms.
pool-exchange:8453:1 (uniswap_v3, chain 8453, active)
  cursor: origin forward, block 100, hash 0xabc
  continuous eligibility: eligible (observed finalized 100 at $continuous ms)
  record: lifecycle following, disposition clean, stop reason none, version 3, origin run_owned, mode continuous
  clear ack: version 3 at $ack ms, reason operator (satisfied; device $device inode $inode acknowledged)
  last error: fence device $device inode $inode held
  $fence
  health: $health
Most severe outstanding disposition: clean (1 record(s)).
Read-only: projection rows, registry records, and fence probes only; no chain observation, no maintenance hold.
EOF
exit 0
"#,
            counter.display(),
        ),
    );
    let row_probe = row_probe_inline();
    for index in 0..3 {
        let destination = make_database(dir.path(), &format!("destination-{index}.db"));
        let outcome = run_restore_command(
            restore_command(&backup, &destination, &digest, &previous, &row_probe, false),
            &NoPrompt,
        );
        assert_eq!(outcome.exit_code, ExitCode::Success, "run {index}");
        let CommandReport::Database(DatabaseReport::Restored { report, .. }) =
            outcome.report().unwrap()
        else {
            panic!("expected Restored report");
        };
        assert_eq!(report.stage_b_exit_code, 0, "run {index}");
        assert!(report.normalized_golden.contains("health: <HEALTH>"));
        assert!(report.normalized_golden.contains("<DEVICE>"));
        assert!(report.normalized_golden.contains("<INODE>"));
        assert!(report.normalized_golden.contains("<TIME>"));
        assert!(report.normalized_golden.contains("fence: <FENCE>"));
        assert!(report
            .normalized_golden
            .contains("cursor: origin forward, block 100, hash 0xabc"));
        assert_no_restore_artifacts(&destination);
    }
    assert_eq!(fs::read_to_string(&counter).unwrap(), "6");
}

#[test]
fn cli_restore_unsupported_active_shape_rejects_before_mutation() {
    let _lock = env_lock();
    let dir = TempDir::new().unwrap();
    let source = make_database(dir.path(), "source.db");
    {
        let conn = rusqlite::Connection::open(&source).unwrap();
        conn.execute_batch(
            "PRAGMA ignore_check_constraints=ON; INSERT INTO updater_run_registry (projection_key, database_identity, lifecycle, disposition, record_origin, record_version) VALUES ('pool-exchange:1:1','x','future_lifecycle','clean','run_owned',1);",
        )
        .unwrap();
    }
    let backup = database_backup_path(&source);
    assert_eq!(
        run_db(DatabaseCommand::Backup, &source, &NoPrompt).exit_code,
        ExitCode::Success
    );
    let digest = sha256_file(&backup);
    let destination = make_database(dir.path(), "destination.db");
    let originals = seed_sidecars(&destination, true, false, false);
    let previous = static_previous_binary(dir.path());
    let row_probe = row_probe_inline();
    let _fault = FaultGuard::set("after-golden-source-copy");
    let outcome = run_restore_command(
        restore_command(&backup, &destination, &digest, &previous, &row_probe, false),
        &NoPrompt,
    );
    assert_eq!(outcome.exit_code, ExitCode::Failure);
    assert!(
        matches!(
            outcome.error(),
            Some(CliError::Database(
                DbError::RestoreUnsupportedValidation { .. }
            ))
        ),
        "{:?}",
        outcome.error()
    );
    assert_original_set(&destination, &originals);
    assert_no_restore_artifacts(&destination);
    assert!(!append_suffix(&destination, ".restore-staging.db").exists());
}

#[test]
fn cli_restore_wrong_stage_b_field_holds_published_then_recover_restores_originals() {
    let _lock = env_lock();
    let dir = TempDir::new().unwrap();
    let (_source, backup, digest) = make_verified_backup(dir.path(), "source.db");
    let destination = make_database(dir.path(), "destination.db");
    let originals = seed_sidecars(&destination, true, true, true);
    let previous = write_script(
        dir.path(),
        "previous-degenbot",
        r#"#!/bin/sh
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
"#,
    );
    let row_probe = row_probe_inline();
    let outcome = run_restore_command(
        restore_command(&backup, &destination, &digest, &previous, &row_probe, false),
        &NoPrompt,
    );
    assert_eq!(outcome.exit_code, ExitCode::Failure);
    assert!(
        matches!(outcome.error(), Some(CliError::Database(DbError::RestoreValidationFailed { stage, .. })) if stage == "stage_b"),
        "{:?}",
        outcome.error()
    );
    let manifest = ops::read_restore_manifest(&destination).unwrap().unwrap();
    assert_eq!(manifest.phase, RestorePhase::Published);
    assert_eq!(sha256_file(&destination), digest);
    assert!(manifest.quarantine_dir.exists());
    let status = run_db(
        DatabaseCommand::Status { json: false },
        &destination,
        &NoPrompt,
    );
    assert_recovery_required(&status);
    let inspect = run_db(DatabaseCommand::Inspect, &destination, &NoPrompt);
    assert_recovery_required(&inspect);
    let recovered = run_restore_command(recover_command(&destination, false), &NoPrompt);
    assert_eq!(recovered.exit_code, ExitCode::Success);
    assert_original_set(&destination, &originals);
    assert_no_restore_artifacts(&destination);
    assert_openable(&destination);
}

#[test]
fn cli_recover_without_manifest_is_no_manifest_success_and_json() {
    let _lock = env_lock();
    let dir = TempDir::new().unwrap();
    let destination = make_database(dir.path(), "destination.db");
    let outcome = run_restore_command(recover_command(&destination, false), &NoPrompt);
    assert_eq!(outcome.exit_code, ExitCode::Success);
    let report = outcome.report().unwrap();
    let CommandReport::Database(DatabaseReport::Recovered {
        outcome: recovered_outcome,
        ..
    }) = report
    else {
        panic!("expected Recovered report");
    };
    assert_eq!(*recovered_outcome, RecoverOutcome::NoManifest);
    let lines = report.render_lines().join("\n");
    assert!(lines.contains("nothing to recover"), "{lines}");
    let manifest_arg = ops::restore_manifest_path(&destination);
    let via_manifest = run_restore_command(recover_command(&manifest_arg, false), &NoPrompt);
    assert_eq!(via_manifest.exit_code, ExitCode::Success);
    let via_report = via_manifest.report().unwrap();
    let CommandReport::Database(DatabaseReport::Recovered {
        destination: reported_destination,
        outcome: via_outcome,
        ..
    }) = via_report
    else {
        panic!("expected Recovered report");
    };
    assert_eq!(reported_destination, &destination);
    assert_eq!(*via_outcome, RecoverOutcome::NoManifest);
    let json = run_restore_command(recover_command(&destination, true), &NoPrompt);
    let lines = json.report().unwrap().render_lines();
    let value: serde_json::Value = serde_json::from_str(&lines[0]).unwrap();
    assert_eq!(value["command"], "database restore --recover");
    assert_eq!(value["outcome"], "no_manifest");
    assert_eq!(value["manifest"], "absent");
}

#[test]
fn cli_normal_commands_and_launcher_refuse_unresolved_manifest_with_recovery_required() {
    let _lock = env_lock();
    let dir = TempDir::new().unwrap();
    let destination = make_database(dir.path(), "destination.db");
    let originals = seed_sidecars(&destination, true, false, true);
    let manifest_path = ops::restore_manifest_path(&destination);
    fs::write(&manifest_path, b"{}").unwrap();
    let commands = [
        DatabaseCommand::Backup,
        DatabaseCommand::Reset { force: true },
        DatabaseCommand::Upgrade { force: true },
        DatabaseCommand::Compact,
        DatabaseCommand::Cutover {
            dry_run: true,
            force: true,
        },
        DatabaseCommand::Heal {
            dry_run: true,
            force: true,
        },
        DatabaseCommand::Inspect,
        DatabaseCommand::Status { json: false },
        DatabaseCommand::ClearUpdater {
            projection: "aave-market:1".to_string(),
            reason: None,
        },
    ];
    for command in commands {
        let outcome = run_db(command, &destination, &NoPrompt);
        assert_recovery_required(&outcome);
        assert_original_set(&destination, &originals);
        assert!(manifest_path.exists());
    }
    // Recovery-only with a corrupt manifest fails nonzero and retains it.
    let corrupt = run_restore_command(recover_command(&destination, false), &NoPrompt);
    assert_eq!(corrupt.exit_code, ExitCode::Failure);
    assert!(manifest_path.exists());
    // The launcher guard refuses both drivers before spawning or truncating logs.
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../..")
        .canonicalize()
        .unwrap();
    let script = fs::read_to_string(root.join("run_bot.sh")).unwrap();
    let temp_root = dir.path().join("launcher-root");
    fs::create_dir_all(&temp_root).unwrap();
    let script = script
        .replace(
            "cd /workspaces/degenbot",
            &format!("cd '{}'", temp_root.display()),
        )
        .replace(
            "LOGDIR=/workspaces/degenbot/logs",
            &format!("LOGDIR='{}'", temp_root.join("logs").display()),
        )
        .replace(
            "PY_BOT_CMD=(uv run python examples/eth_settlement_arbitrage_v2_v3_v4_rust.py)",
            "PY_BOT_CMD=(true)",
        );
    let launcher = write_script(dir.path(), "run_bot_copy.sh", &script);
    for args in [
        vec![
            "foreground",
            "--",
            "--database",
            destination.to_str().unwrap(),
        ],
        vec!["start", "--", "--database", destination.to_str().unwrap()],
    ] {
        let output = std::process::Command::new("bash")
            .arg(&launcher)
            .args(&args)
            .env("DEGENBOT_DB_PATH", &destination)
            .output()
            .unwrap();
        assert!(!output.status.success(), "launcher must refuse: {args:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("RecoveryRequired"), "{stderr}");
        assert!(stderr.contains("database restore --recover"), "{stderr}");
        assert!(!temp_root.join("logs/bot_run.pid").exists());
    }
    // A valid crash manifest is recovered by --recover, then normal open works.
    let manifest = ops::read_restore_manifest(&destination).unwrap_err();
    assert!(manifest.to_string().contains("corrupt"));
    fs::remove_file(&manifest_path).unwrap();
    assert_openable(&destination);
}
