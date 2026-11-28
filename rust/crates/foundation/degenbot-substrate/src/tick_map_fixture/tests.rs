//! A seeded on-disk fixture for tests that read rows through a held read.
//!
//! A held read freezes at its first read, so a test that seeds rows must write
//! them before the cut opens: the fixture owns the write handle that seeds the
//! file and the path the held read opens afterwards.

#![expect(clippy::unwrap_used, clippy::expect_used)]

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use degenbot_db::connection::DegenbotDb;
use degenbot_db::held_read::HeldRead;
use degenbot_db::read_session::Observe;

use crate::held_tick_maps::HeldTickMaps;

/// The tick-map seam and the cut it reads, kept alive together: the seam
/// releases its holder first, then the owner commits.
pub(crate) struct TickMaps {
    pub(crate) seam: HeldTickMaps,
    _held: HeldRead<Observe>,
}

/// A seeded on-disk fixture: the write handle that seeds it and the path the
/// held read opens once seeding is done.
pub(crate) struct SeededDb {
    dir: PathBuf,
    path: PathBuf,
    pub(crate) writer: DegenbotDb,
}

impl SeededDb {
    /// A schema-current scratch database, writable through [`Self::writer`].
    pub(crate) fn empty() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "degenbot-tick-map-fixture-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tick-maps.db");
        let (writer, _state) = DegenbotDb::open_for_writes(&path).unwrap();
        Self { dir, path, writer }
    }

    /// The tick-map seam over one tracked holder of this fixture's frozen cut.
    pub(crate) fn tick_maps(&self) -> TickMaps {
        let (held, _state) = HeldRead::open(&self.path).unwrap();
        let seam = HeldTickMaps::new(held.acquire().expect("an open cut admits holders"));
        TickMaps { seam, _held: held }
    }
}

impl Drop for SeededDb {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}
