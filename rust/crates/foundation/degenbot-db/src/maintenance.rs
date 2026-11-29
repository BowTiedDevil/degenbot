//! The exclusive maintenance fence (ADR-112 D5/D9).
//!
//! Every database participant serializes on a sibling
//! `<db>.maintenance.lock` file: the ADR-070 D8 sibling-`flock` idiom, with
//! the kernel releasing the lock when the holder dies. The file has two hold
//! kinds (ADR-112 D9):
//!
//! - [`ParticipantGuard`] is a SHARED hold — read sessions, held reads,
//!   metadata writers, projection writers, and backups hold it for their
//!   lifetime, and it excludes maintenance only.
//! - [`MaintenanceGuard`] is the EXCLUSIVE hold — market activation,
//!   deactivation, and reset ([`crate::aave_lifecycle::AaveLifecycleWriter`]),
//!   heal, compact, cutover, upgrade, and updater clearing hold it, and it
//!   excludes every participant. The four file operations take one by type
//!   ([`crate::ops::compact_database`],
//!   [`crate::ops::convert_alembic_to_rust_owned`],
//!   [`crate::heal::heal_database`], [`crate::ops::upgrade_database`]), so the
//!   hold IS the capability and no path-first spelling of them exists:
//!
//! ```compile_fail
//! use degenbot_db::ops::compact_database;
//! use std::path::Path;
//!
//! fn compact_without_the_hold(database: &Path) -> Result<(), degenbot_db::DbError> {
//!     compact_database(database)
//! }
//! ```
//!
//! ```compile_fail
//! use degenbot_db::ops::convert_alembic_to_rust_owned;
//! use std::path::Path;
//!
//! fn cutover_without_the_hold(database: &Path) -> Result<degenbot_db::SchemaState, degenbot_db::DbError> {
//!     convert_alembic_to_rust_owned(database)
//! }
//! ```
//!
//! ```compile_fail
//! use degenbot_db::heal_database;
//! use std::path::Path;
//!
//! fn heal_without_the_hold(database: &Path) -> Result<degenbot_db::HealReport, degenbot_db::DbError> {
//!     heal_database(database)
//! }
//! ```
//!
//! ```compile_fail
//! use degenbot_db::ops::upgrade_database;
//! use std::path::Path;
//!
//! fn upgrade_without_the_hold(database: &Path) -> Result<degenbot_db::UpgradeOutcome, degenbot_db::DbError> {
//!     upgrade_database(database)
//! }
//! ```
//!
//! A second holder of the same kind is refused: a maintenance operation racing
//! another one would migrate a file a peer is mid-operation on, and waiting
//! indefinitely hides the contention from an operator who can resolve it. The
//! file itself is never unlinked — unlinking a held `flock` reopens the classic
//! race where a waiter blocked on the unlinked inode and a newcomer re-creating
//! the path hold locks on two different inodes.
//!
//! Heal is one of those operations, not a separate lock: a healer takes this
//! fence (ADR-112 D9).

use std::path::{Path, PathBuf};

use crate::error::DbError;
use crate::ops::{canonical_database_path, sibling_with_suffix, AdvisoryLock};
use crate::sync::fence::SharedFenceHold;

/// The sibling fence file guarding `database`'s maintenance operations.
#[must_use]
pub fn maintenance_lock_path(database: &Path) -> PathBuf {
    sibling_with_suffix(database, ".maintenance.lock")
}

/// An exclusive maintenance hold on one database, released on drop.
pub struct MaintenanceGuard {
    database: PathBuf,
    _lock: Option<AdvisoryLock>,
}

impl MaintenanceGuard {
    /// The `SQLite` path an in-memory database opens under: the one database
    /// spelling with no file identity to fence.
    pub const IN_MEMORY: &'static str = ":memory:";

    /// Take `database`'s maintenance fence, or refuse when another holder has
    /// it. An in-memory database has no file identity to fence, so it yields
    /// the in-memory hold and touches no file.
    ///
    /// # Errors
    ///
    /// [`DbError::MaintenanceHeld`] when another process holds the fence — the
    /// operation must not block or migrate. [`DbError::Io`] when the fence file
    /// cannot be opened or the kernel refuses the lock for any other reason.
    pub fn acquire(database: &Path) -> Result<Self, DbError> {
        if database == Path::new(Self::IN_MEMORY) {
            return Ok(Self::in_memory());
        }
        let database = canonical_database_path(database)?;
        let lock_path = maintenance_lock_path(&database);
        match AdvisoryLock::try_acquire(&lock_path)? {
            Some(lock) => Ok(Self {
                database,
                _lock: Some(lock),
            }),
            None => Err(DbError::MaintenanceHeld {
                lock_path: lock_path.display().to_string(),
            }),
        }
    }

    /// The in-memory database's exclusive maintenance hold: no file identity
    /// exists to fence, so this takes no lock and leaves no artifact behind.
    #[must_use]
    pub fn in_memory() -> Self {
        Self {
            database: PathBuf::from(Self::IN_MEMORY),
            _lock: None,
        }
    }

    /// The canonical database this hold fences: a hold proves exclusivity over
    /// that file and nothing else.
    #[must_use]
    pub fn database(&self) -> &Path {
        &self.database
    }
}

/// A shared maintenance-participation hold on one database, released on drop.
///
/// Every reader, metadata writer, and backup holds this for its lifetime: it
/// admits other participants and refuses while exclusive maintenance runs, so
/// maintenance can never re-shape a file a participant is mid-read on. It takes
/// no projection fence — a metadata write never moves a projection cursor.
pub struct ParticipantGuard {
    _global: SharedFenceHold,
}

impl ParticipantGuard {
    /// Take `database`'s shared participation, or refuse when maintenance is
    /// exclusive.
    ///
    /// # Errors
    ///
    /// [`DbError::MaintenanceHeld`] when a maintenance operation holds the
    /// fence, and [`DbError::Io`] when the fence file cannot be opened or the
    /// kernel refuses the lock for any other reason.
    pub fn acquire(database: &Path) -> Result<Self, DbError> {
        let lock_path = maintenance_lock_path(&canonical_database_path(database)?);
        match SharedFenceHold::try_acquire(&lock_path)? {
            Some(global) => Ok(Self { _global: global }),
            None => Err(DbError::MaintenanceHeld {
                lock_path: lock_path.display().to_string(),
            }),
        }
    }
}

#[cfg(test)]
#[expect(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn the_fence_is_the_database_s_sibling_lock_file() {
        let path = maintenance_lock_path(Path::new("/state/db/degenbot.db"));
        assert_eq!(path, Path::new("/state/db/degenbot.db.maintenance.lock"));
    }

    /// One hold is the capability for the whole maintenance family: compact,
    /// cutover, heal, and upgrade all run under the SAME guard, including the
    /// upgrade's legacy arm handing its hold to the heal.
    #[test]
    fn one_hold_admits_every_maintenance_operation() {
        let dir = tempfile::tempdir().unwrap();
        let database = dir.path().join("degenbot.db");
        crate::ops::create_new_database(&database).unwrap();
        {
            let conn = rusqlite::Connection::open(&database).unwrap();
            conn.execute_batch(
                "DROP TABLE _degenbot_db_schema_version;\
                 CREATE TABLE alembic_version (version_num VARCHAR(32) NOT NULL);\
                 INSERT INTO alembic_version (version_num) VALUES ('e0aaad8ad486');",
            )
            .unwrap();
        }

        let maintenance = MaintenanceGuard::acquire(&database).unwrap();
        let fence = maintenance_lock_path(maintenance.database());
        crate::ops::compact_database(&maintenance).unwrap();
        assert_eq!(
            crate::ops::upgrade_database(&maintenance).unwrap(),
            crate::ops::UpgradeOutcome::HealedLegacy,
            "the upgrade's heal runs under the upgrade's own hold"
        );
        crate::ops::convert_alembic_to_rust_owned(&maintenance).unwrap();
        assert!(matches!(
            crate::ops::heal_database(&maintenance).unwrap().old_state,
            crate::SchemaState::RustOwned { .. }
        ));
        assert_eq!(
            crate::ops::upgrade_database(&maintenance).unwrap(),
            crate::ops::UpgradeOutcome::AlreadyCurrent
        );
        drop(maintenance);

        assert!(
            fence.exists(),
            "the one global fence file persists after the holds release"
        );
        let probe = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&fence)
            .unwrap();
        probe.try_lock().unwrap();
    }

    /// Exclusive maintenance and shared participation exclude each other in
    /// both acquisition orders.
    #[test]
    fn maintenance_and_participation_exclude_each_other_in_both_orders() {
        let dir = tempfile::tempdir().unwrap();
        let database = dir.path().join("degenbot.db");
        crate::ops::create_new_database(&database).unwrap();

        let maintenance = MaintenanceGuard::acquire(&database).unwrap();
        assert!(
            matches!(
                ParticipantGuard::acquire(&database),
                Err(DbError::MaintenanceHeld { .. })
            ),
            "participation is refused while maintenance is exclusive"
        );
        drop(maintenance);

        let participant = ParticipantGuard::acquire(&database).unwrap();
        assert!(
            matches!(
                MaintenanceGuard::acquire(&database),
                Err(DbError::MaintenanceHeld { .. })
            ),
            "maintenance is refused while a participant holds"
        );
        drop(participant);

        drop(ParticipantGuard::acquire(&database).unwrap());
        drop(MaintenanceGuard::acquire(&database).unwrap());
    }

    /// The exclusive hold excludes every participant capability, and each is
    /// admitted once it is released.
    #[test]
    fn maintenance_excludes_readers_writers_and_backups() {
        let dir = tempfile::tempdir().unwrap();
        let database = dir.path().join("degenbot.db");
        crate::ops::create_new_database(&database).unwrap();

        let maintenance = MaintenanceGuard::acquire(&database).unwrap();
        assert!(
            matches!(
                crate::held_read::HeldRead::open(&database),
                Err(DbError::MaintenanceHeld { .. })
            ),
            "a held read is refused while maintenance is exclusive"
        );
        assert!(
            matches!(
                crate::metadata::MetadataWriter::open(&database),
                Err(DbError::MaintenanceHeld { .. })
            ),
            "a metadata writer is refused while maintenance is exclusive"
        );
        assert!(
            matches!(
                crate::backup::BackupGuard::acquire(&database),
                Err(DbError::MaintenanceHeld { .. })
            ),
            "a backup is refused while maintenance is exclusive"
        );
        drop(maintenance);

        let (held, _state) = crate::held_read::HeldRead::open(&database).unwrap();
        let writer = crate::metadata::MetadataWriter::open(&database).unwrap();
        let backup = crate::backup::BackupGuard::acquire(&database).unwrap();
        assert!(
            matches!(
                MaintenanceGuard::acquire(&database),
                Err(DbError::MaintenanceHeld { .. })
            ),
            "maintenance is refused while readers, writers, and a backup hold"
        );
        drop((backup, writer, held));
        drop(MaintenanceGuard::acquire(&database).unwrap());
    }

    /// A live participant refuses heal and upgrade at their shared fence: the
    /// two operations that swap or reshape a file cannot interleave with a
    /// reader, writer, or backup, and both run under one hold once it clears.
    #[test]
    fn a_live_participant_refuses_heal_and_upgrade_at_their_fence() {
        let dir = tempfile::tempdir().unwrap();
        let database = dir.path().join("degenbot.db");
        crate::ops::create_new_database(&database).unwrap();

        let participant = ParticipantGuard::acquire(&database).unwrap();
        assert!(
            matches!(
                MaintenanceGuard::acquire(&database),
                Err(DbError::MaintenanceHeld { .. })
            ),
            "a participant's hold refuses the heal/upgrade fence"
        );
        drop(participant);

        let maintenance = MaintenanceGuard::acquire(&database).unwrap();
        assert!(matches!(
            crate::ops::heal_database(&maintenance).unwrap().old_state,
            crate::SchemaState::RustOwned { .. }
        ));
        assert_eq!(
            crate::ops::upgrade_database(&maintenance).unwrap(),
            crate::ops::UpgradeOutcome::AlreadyCurrent
        );
    }

    /// The in-memory hold needs no file and leaves no artifact: the one
    /// database spelling with no identity another process could reach.
    #[test]
    fn the_in_memory_hold_takes_no_lock() {
        let explicit = MaintenanceGuard::in_memory();
        assert_eq!(explicit.database(), Path::new(":memory:"));
        assert_eq!(
            MaintenanceGuard::acquire(Path::new(":memory:"))
                .unwrap()
                .database(),
            Path::new(":memory:")
        );
        assert!(
            !std::env::current_dir()
                .unwrap()
                .join(":memory:.maintenance.lock")
                .exists(),
            "an in-memory hold creates no fence file"
        );
    }

    #[test]
    fn a_second_holder_is_refused_rather_than_waited_out() {
        let dir = tempfile::tempdir().unwrap();
        let database = dir.path().join("degenbot.db");
        let held = MaintenanceGuard::acquire(&database).unwrap();

        let err = MaintenanceGuard::acquire(&database).err();
        assert!(
            matches!(
                err,
                Some(DbError::MaintenanceHeld { ref lock_path })
                    if lock_path.ends_with(".maintenance.lock")
            ),
            "a held fence must refuse a second holder, got {err:?}"
        );

        drop(held);
        drop(MaintenanceGuard::acquire(&database).unwrap());
    }

    #[test]
    fn the_fence_file_survives_its_holder() {
        let dir = tempfile::tempdir().unwrap();
        let database = dir.path().join("degenbot.db");
        let lock_path = maintenance_lock_path(&database);

        drop(MaintenanceGuard::acquire(&database).unwrap());

        assert!(lock_path.exists(), "a released fence is never unlinked");
        let probe = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
            .unwrap();
        probe.try_lock().unwrap();
    }
}
