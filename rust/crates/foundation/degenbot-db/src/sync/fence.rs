use std::fs::File;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::error::DbError;
use crate::ops::{open_lock_file, AdvisoryLock};
use crate::sync::error::SyncError;
use crate::sync::identity::ProjectionId;

/// How long a writer retries a `WouldBlock` projection fence before refusing
/// `MarketHeld`: long enough to cover a probe or a preview hold interleaving
/// with the acquisition, short enough that contention stays visible.
pub const FENCE_ACQUIRE_RETRY: Duration = Duration::from_millis(250);

const RETRY_INTERVAL: Duration = Duration::from_millis(10);

/// A lock file's kernel identity: the device+inode pair `stat` reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FenceIdentity {
    /// The filesystem's device number.
    pub device: u64,
    /// The file's inode number.
    pub inode: u64,
}

impl FenceIdentity {
    /// `path`'s identity, or `None` when the file is absent.
    ///
    /// # Errors
    ///
    /// [`DbError::Io`] when the file exists but cannot be stat'd.
    pub fn stat(path: &Path) -> Result<Option<Self>, DbError> {
        match std::fs::metadata(path) {
            Ok(metadata) => Ok(Some(Self::of(&metadata))),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(DbError::Io(error)),
        }
    }

    /// `path`'s identity, creating the file when it is absent. Holders never
    /// unlink or replace a fence file, so creating one is the only repair a
    /// clear performs (ADR-112 D10).
    ///
    /// # Errors
    ///
    /// [`SyncError::FenceCompromised`] when the path no longer names the file
    /// the descriptor holds — a peer replaced it while this call held it.
    pub fn capture(path: &Path) -> Result<Self, SyncError> {
        let file = open_lock_file(path)?;
        let held = Self::of(&file.metadata().map_err(DbError::Io)?);
        match Self::stat(path)? {
            Some(current) if current == held => Ok(held),
            _ => Err(SyncError::FenceCompromised {
                projection: path.display().to_string(),
                fault: "the path no longer names the inode this call opened".to_string(),
            }),
        }
    }

    fn of(metadata: &std::fs::Metadata) -> Self {
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
        }
    }
}

/// What a fence probe observed: the file is absent, present and free, or held
/// by a participant or an exclusive writer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FenceProbe {
    /// No lock file exists at the probed path.
    Missing,
    /// The file exists and its shared hold is free.
    Free(FenceIdentity),
    /// The file exists and someone holds it exclusively.
    Held(FenceIdentity),
}

/// A shared hold on one fence file, released on drop.
///
/// Shared holds never truncate or write the file: two participants can hold
/// the same fence, and the probe takes and releases this hold without leaving
/// a trace. An exclusive writer conflicts with every shared hold of the same
/// inode.
#[derive(Debug)]
pub struct SharedFenceHold {
    _file: File,
}

impl SharedFenceHold {
    /// Take `path`'s shared hold, or report `None` when an exclusive holder has
    /// it.
    ///
    /// # Errors
    ///
    /// [`DbError::Io`] when the file cannot be opened or the kernel refuses the
    /// lock for a reason other than a competing holder.
    pub fn try_acquire(path: &Path) -> Result<Option<Self>, DbError> {
        let file = open_lock_file(path)?;
        match file.try_lock_shared() {
            Ok(()) => Ok(Some(Self { _file: file })),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(error)) => Err(DbError::Io(error)),
        }
    }
}

/// Take and release `path`'s shared hold, reporting what a reader observes.
///
/// # Errors
///
/// [`SyncError::Db`] when the file cannot be stat'd or opened.
pub fn probe(path: &Path) -> Result<FenceProbe, SyncError> {
    let Some(identity) = FenceIdentity::stat(path)? else {
        return Ok(FenceProbe::Missing);
    };
    match SharedFenceHold::try_acquire(path)? {
        Some(_hold) => Ok(FenceProbe::Free(identity)),
        None => Ok(FenceProbe::Held(identity)),
    }
}

/// A shared hold on a fence file, for a caller that must keep it: a metadata
/// participant, a read session, or a test proving the bounded writer retry.
///
/// # Errors
///
/// [`SyncError::Db`] when the file cannot be opened, and
/// [`SyncError::MarketHeld`] when an exclusive holder has it.
pub fn hold_shared(path: &Path) -> Result<Option<SharedFenceHold>, SyncError> {
    Ok(SharedFenceHold::try_acquire(path)?)
}

/// One projection scope a writer guard holds: the scope and the fence identity
/// captured at acquisition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectionScope {
    /// The projection this scope fences.
    pub projection: ProjectionId,
    /// The device+inode of the fence file this acquisition holds.
    pub fence: FenceIdentity,
}

/// The held scopes of one exclusive acquisition: the shared global hold, the
/// sorted projection fences, and the identities captured with them.
#[derive(Debug)]
struct HeldScopes {
    database: PathBuf,
    scopes: Vec<ProjectionScope>,
    _global: SharedFenceHold,
    _locks: Vec<AdvisoryLock>,
}

fn acquire_scopes(
    database: &Path,
    projections: &[ProjectionId],
    retry: Duration,
) -> Result<HeldScopes, SyncError> {
    let database = crate::ops::canonical_database_path(database)?;
    if projections.is_empty() {
        return Err(SyncError::NoScopes);
    }
    let mut scopes = projections.to_vec();
    scopes.sort();
    scopes.dedup();
    for projection in &scopes {
        if projection.database() != database {
            return Err(SyncError::GuardMismatch {
                guard: projection.database().display().to_string(),
                registry: database.display().to_string(),
            });
        }
    }

    let global_path = crate::maintenance::maintenance_lock_path(&database);
    let global =
        SharedFenceHold::try_acquire(&global_path)?.ok_or_else(|| DbError::MaintenanceHeld {
            lock_path: global_path.display().to_string(),
        })?;

    let deadline = Instant::now() + retry;
    let mut locks = Vec::with_capacity(scopes.len());
    let mut acquired = Vec::with_capacity(scopes.len());
    for projection in scopes {
        let path = projection.lock_path();
        let lock = loop {
            if let Some(lock) = AdvisoryLock::try_acquire(&path)? {
                break lock;
            }
            if Instant::now() >= deadline {
                return Err(SyncError::MarketHeld {
                    projection: projection.key(),
                    lock_path: path.display().to_string(),
                });
            }
            std::thread::sleep(
                RETRY_INTERVAL.min(deadline.saturating_duration_since(Instant::now())),
            );
        };
        let fence = FenceIdentity::capture(&path)?;
        locks.push(lock);
        acquired.push(ProjectionScope { projection, fence });
    }

    Ok(HeldScopes {
        database,
        scopes: acquired,
        _global: global,
        _locks: locks,
    })
}

fn scopes_of(held: &HeldScopes) -> &[ProjectionScope] {
    &held.scopes
}

/// The exclusive writer hold for one run's projection scopes, plus the shared
/// global participation every writer takes first (ADR-112 D9).
#[derive(Debug)]
pub struct ProjectionWriterGuard {
    held: HeldScopes,
}

impl ProjectionWriterGuard {
    /// Acquire `projections`' exclusive fences after the shared global hold.
    ///
    /// # Errors
    ///
    /// [`SyncError::NoScopes`] when `projections` is empty,
    /// [`SyncError::GuardMismatch`] when a scope names another database,
    /// [`SyncError::Db`] when a fence cannot be opened, and
    /// [`SyncError::MarketHeld`] when a scope stays held past
    /// [`FENCE_ACQUIRE_RETRY`].
    pub fn acquire(database: &Path, projections: &[ProjectionId]) -> Result<Self, SyncError> {
        Self::acquire_with_retry(database, projections, FENCE_ACQUIRE_RETRY)
    }

    /// Acquire with an explicit retry budget. A zero budget refuses on the
    /// first conflict.
    ///
    /// # Errors
    ///
    /// Same conditions as [`Self::acquire`].
    pub fn acquire_with_retry(
        database: &Path,
        projections: &[ProjectionId],
        retry: Duration,
    ) -> Result<Self, SyncError> {
        Ok(Self {
            held: acquire_scopes(database, projections, retry)?,
        })
    }

    /// The canonical database this guard fences.
    #[must_use]
    pub fn database(&self) -> &Path {
        &self.held.database
    }

    /// The held scopes, in acquisition order (deterministic sorted order).
    #[must_use]
    pub fn scopes(&self) -> &[ProjectionScope] {
        scopes_of(&self.held)
    }

    /// The fence identity recorded for `projection`, when this guard holds it.
    #[must_use]
    pub fn fence(&self, projection: &ProjectionId) -> Option<FenceIdentity> {
        self.scopes()
            .iter()
            .find(|scope| &scope.projection == projection)
            .map(|scope| scope.fence)
    }

    /// Reconcile every held scope's fence against the device+inode captured at
    /// acquisition, so a fence a peer replaced or removed is caught instead of
    /// silently adopted.
    ///
    /// A writer reconciles before and after the relational work of a chunk: the
    /// pre-apply check refuses a chunk whose exclusion is already gone, and the
    /// post-apply check catches one lost while the apply ran.
    ///
    /// # Errors
    ///
    /// [`SyncError::FenceCompromised`] when a held file is missing or no longer
    /// names the captured inode, or [`SyncError::Db`] when a fence cannot be
    /// stat'd.
    pub fn reconcile(&self) -> Result<(), SyncError> {
        for scope in &self.held.scopes {
            let path = scope.projection.lock_path();
            match FenceIdentity::stat(&path)? {
                Some(current) if current == scope.fence => {}
                Some(_) => {
                    return Err(SyncError::FenceCompromised {
                        projection: scope.projection.key(),
                        fault: format!(
                            "{} no longer names the device+inode this writer holds",
                            path.display()
                        ),
                    });
                }
                None => {
                    return Err(SyncError::FenceCompromised {
                        projection: scope.projection.key(),
                        fault: format!("{} is missing", path.display()),
                    });
                }
            }
        }
        Ok(())
    }

    /// The held fence paths, in acquisition order.
    #[must_use]
    pub fn lock_paths(&self) -> Vec<PathBuf> {
        self.scopes()
            .iter()
            .map(|scope| scope.projection.lock_path())
            .collect()
    }
}

/// The short exclusive hold a preview-scope diagnostic write takes: shared
/// global participation plus only the projection scopes it must write, in
/// sorted order with the same bounded retry as a writer (ADR-112 D9).
///
/// It is a distinct type from [`ProjectionWriterGuard`] because it authorizes
/// exactly one thing — a run-less diagnostic record — and never a chunk.
#[derive(Debug)]
pub struct PreviewGuard {
    held: HeldScopes,
}

impl PreviewGuard {
    /// Acquire `projections`' diagnostic scopes after the shared global hold.
    ///
    /// # Errors
    ///
    /// Same conditions as [`ProjectionWriterGuard::acquire`].
    pub fn acquire(database: &Path, projections: &[ProjectionId]) -> Result<Self, SyncError> {
        Self::acquire_with_retry(database, projections, FENCE_ACQUIRE_RETRY)
    }

    /// Acquire with an explicit retry budget.
    ///
    /// # Errors
    ///
    /// Same conditions as [`ProjectionWriterGuard::acquire`].
    pub fn acquire_with_retry(
        database: &Path,
        projections: &[ProjectionId],
        retry: Duration,
    ) -> Result<Self, SyncError> {
        Ok(Self {
            held: acquire_scopes(database, projections, retry)?,
        })
    }

    /// The canonical database this guard fences.
    #[must_use]
    pub fn database(&self) -> &Path {
        &self.held.database
    }

    /// The held scopes, in acquisition order (deterministic sorted order).
    #[must_use]
    pub fn scopes(&self) -> &[ProjectionScope] {
        scopes_of(&self.held)
    }

    /// The fence identity recorded for `projection`, when this guard holds it.
    #[must_use]
    pub fn fence(&self, projection: &ProjectionId) -> Option<FenceIdentity> {
        self.scopes()
            .iter()
            .find(|scope| &scope.projection == projection)
            .map(|scope| scope.fence)
    }
}
