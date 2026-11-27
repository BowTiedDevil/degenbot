//! The exclusive maintenance fence (ADR-112 D5/D9).
//!
//! Every database participant serializes on a sibling
//! `<db>.maintenance.lock` file: the ADR-070 D8 sibling-`flock` idiom, with
//! the kernel releasing the lock when the holder dies. The file has two hold
//! kinds (ADR-112 D9):
//!
//! - [`ParticipantGuard`] is a SHARED hold — read sessions, metadata writers,
//!   and backups hold it for their lifetime, and it excludes maintenance only.
//! - [`MaintenanceGuard`] is the EXCLUSIVE hold — reset, heal, compact,
//!   cutover, upgrade, and updater clearing hold it, and it excludes every
//!   participant.
//!
//! A second holder of the same kind is refused: a maintenance operation racing
//! another one would migrate a file a peer is mid-operation on, and waiting
//! indefinitely hides the contention from an operator who can resolve it. The
//! file itself is never unlinked — unlinking a held `flock` reopens the classic
//! race where a waiter blocked on the unlinked inode and a newcomer re-creating
//! the path hold locks on two different inodes.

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
    _lock: AdvisoryLock,
}

impl MaintenanceGuard {
    /// Take `database`'s maintenance fence, or refuse when another holder has
    /// it.
    ///
    /// # Errors
    ///
    /// [`DbError::MaintenanceHeld`] when another process holds the fence — the
    /// operation must not block or migrate. [`DbError::Io`] when the fence file
    /// cannot be opened or the kernel refuses the lock for any other reason.
    pub fn acquire(database: &Path) -> Result<Self, DbError> {
        let database = canonical_database_path(database)?;
        let lock_path = maintenance_lock_path(&database);
        match AdvisoryLock::try_acquire(&lock_path)? {
            Some(lock) => Ok(Self {
                database,
                _lock: lock,
            }),
            None => Err(DbError::MaintenanceHeld {
                lock_path: lock_path.display().to_string(),
            }),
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
