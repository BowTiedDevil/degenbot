//! A seeded on-disk fixture for tests that read rows through a held read.
//!
//! A held read freezes at its first read, so a test that seeds rows must write
//! them before the cut opens: the fixture owns the write handle that seeds the
//! file and the path the held read opens afterwards.

#![expect(clippy::unwrap_used, clippy::expect_used)]

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use degenbot_db::fixture::FixtureDb;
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
    pub(crate) writer: FixtureDb,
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
        let (writer, _state) = FixtureDb::open_for_writes(&path).unwrap();
        Self { dir, path, writer }
    }

    /// The tick-map seam over one tracked holder of this fixture's frozen cut.
    ///
    /// Pools the test seeded without any cursor row are treated as a ready
    /// snapshot fixture here; a test that wants an unproven subject seeds (or
    /// updates) its own cursor before asking for the seam.
    pub(crate) fn tick_maps(&self) -> TickMaps {
        let hash = format!("0x{}", "11".repeat(32));
        {
            let conn = self.writer.lock();
            conn.execute_batch(&format!(
                "INSERT INTO pool_sync_cursors \
                   (subject_kind, subject_id, exchange_id, state, snapshot_block, snapshot_hash, \
                    synced_through_block, synced_through_hash) \
                 SELECT 'pool', p.id, p.exchange_id, 'ready', 100, '{hash}', 100, '{hash}' \
                 FROM pools p \
                 WHERE p.kind IN ('uniswap_v3', 'sushiswap_v3', 'pancakeswap_v3', 'aerodrome_v3') \
                   AND NOT EXISTS (SELECT 1 FROM pool_sync_cursors c \
                                   WHERE c.subject_kind = 'pool' AND c.subject_id = p.id \
                                     AND c.exchange_id = p.exchange_id); \
                 INSERT INTO pool_sync_cursors \
                   (subject_kind, subject_id, exchange_id, state, snapshot_block, snapshot_hash, \
                    synced_through_block, synced_through_hash) \
                 SELECT 'managed_pool', mp.id, pm.exchange_id, 'ready', 100, '{hash}', 100, '{hash}' \
                 FROM managed_pools mp \
                 JOIN pool_managers pm ON pm.id = mp.manager_id \
                 WHERE mp.kind = 'uniswap_v4' \
                   AND NOT EXISTS (SELECT 1 FROM pool_sync_cursors c \
                                   WHERE c.subject_kind = 'managed_pool' AND c.subject_id = mp.id \
                                     AND c.exchange_id = pm.exchange_id);"
            ))
            .unwrap();
        }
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
