//! The assembler-facing tick-map seam over a held read.
//!
//! A held read hands out typed values only ([`degenbot_db::held_read::HeldRead`]
//! exposes no connection, transaction, or snapshot handle), while the tick-map
//! assembly's Db arm and the provisioning ingress speak `TickMapDb`.
//! [`HeldTickMaps`] is that seam: it owns one tracked holder of the shared cut
//! and answers every `TickMapDb` call through the holder's `pool_snapshot`
//! door, which is the same body the closure-scoped read session runs.
//!
//! It lives beside the assembly and the ingress that read the seam, so any host
//! holding a held read can hand one over without depending on the bot crate.
//!
//! `TickMapDb` stays as the consumer-facing vocabulary seam — pool assembly reads
//! through it and test fakes implement it — while the raw database
//! implementations were retired at M1.8a. This adapter is the only production
//! implementation, and nothing here widens the held read's own API.

use alloy::primitives::{Address, B256};

use degenbot_db::error::DbError;
use degenbot_db::held_read::HeldReadHolder;
use degenbot_db::read::{ExchangeFamily, FamilyAnchor};
use degenbot_db::read_session::{Observe, PoolRef, PoolSnapshot, ReadError};
use degenbot_db::snapshot::{LiquidityMap, TickMapDb};

/// A tick-map read seam over one tracked holder of a held read's frozen cut.
///
/// Constructed from [`degenbot_db::held_read::HeldRead::acquire`]; the holder
/// lives exactly as long as this adapter, so dropping it is what lets the
/// owning process close the cut.
pub struct HeldTickMaps {
    holder: HeldReadHolder<Observe>,
    /// The last pool snapshot read on this seam: a builder that reads the map
    /// and then its liquidity clock for the same pool reuses the one frozen-cut
    /// snapshot instead of reopening the read.
    last_snapshot: parking_lot::Mutex<Option<(PoolRef, Option<PoolSnapshot>)>>,
}

impl HeldTickMaps {
    /// Wrap one held-read holder as the tick-map seam.
    #[must_use]
    pub fn new(holder: HeldReadHolder<Observe>) -> Self {
        Self {
            holder,
            last_snapshot: parking_lot::Mutex::new(None),
        }
    }

    fn snapshot(&self, pool: &PoolRef) -> Result<Option<PoolSnapshot>, DbError> {
        let cached = {
            let guard = self.last_snapshot.lock();
            guard
                .as_ref()
                .and_then(|(cached_pool, snapshot)| (cached_pool == pool).then(|| snapshot.clone()))
        };
        if let Some(snapshot) = cached {
            return self.holder.with_open(|| snapshot).map_err(db_cause);
        }
        let snapshot = self.holder.pool_snapshot(pool).map_err(db_cause)?;
        *self.last_snapshot.lock() = Some((pool.clone(), snapshot.clone()));
        Ok(snapshot)
    }
}

/// The typed doors fail on the database, or refuse once the cut is closing.
/// A closed cut keeps its own [`DbError::HeldReadClosed`] arm, and any other
/// read-session refusal keeps its message in [`DbError::ReadSession`] instead
/// of being relabeled as a row-decode failure.
fn db_cause(error: ReadError) -> DbError {
    match error {
        ReadError::Db(error) => error,
        ReadError::HeldReadClosed => DbError::HeldReadClosed,
        other => DbError::ReadSession(other.to_string()),
    }
}

impl TickMapDb for HeldTickMaps {
    fn fetch_liquidity_map(&self, pool_address: Address) -> Result<Option<LiquidityMap>, DbError> {
        Ok(self
            .snapshot(&PoolRef::v3(pool_address))?
            .map(|snapshot| snapshot.liquidity().clone()))
    }

    fn fetch_liquidity_map_v4(
        &self,
        pool_manager: Address,
        pool_id_hash: B256,
    ) -> Result<Option<LiquidityMap>, DbError> {
        Ok(self
            .snapshot(&PoolRef::v4(pool_manager, pool_id_hash))?
            .map(|snapshot| snapshot.liquidity().clone()))
    }

    fn fetch_newest_update_block(
        &self,
        chain: i64,
        family: ExchangeFamily,
    ) -> Result<Option<i64>, DbError> {
        Ok(self
            .holder
            .exchange_clocks(chain)
            .map_err(db_cause)?
            .newest(family))
    }

    fn fetch_family_anchor(
        &self,
        chain: i64,
        family: ExchangeFamily,
    ) -> Result<FamilyAnchor, DbError> {
        Ok(self
            .holder
            .exchange_clocks(chain)
            .map_err(db_cause)?
            .anchor(family))
    }

    fn fetch_liquidity_update_block(&self, pool_address: Address) -> Result<Option<i64>, DbError> {
        Ok(self
            .snapshot(&PoolRef::v3(pool_address))?
            .and_then(|snapshot| snapshot.update_block()))
    }

    fn fetch_liquidity_update_block_v4(
        &self,
        pool_manager: Address,
        pool_id_hash: B256,
    ) -> Result<Option<i64>, DbError> {
        Ok(self
            .snapshot(&PoolRef::v4(pool_manager, pool_id_hash))?
            .and_then(|snapshot| snapshot.update_block()))
    }
}

#[cfg(test)]
#[expect(clippy::expect_used)]
mod tests {
    use alloy::primitives::{Address, B256};

    use degenbot_db::connection::DegenbotDb;
    use degenbot_db::error::DbError;
    use degenbot_db::held_read::HeldRead;
    use degenbot_db::read::{ExchangeFamily, FamilyAnchor};
    use degenbot_db::read_session::ReadError;
    use degenbot_db::snapshot::TickMapDb;

    use super::HeldTickMaps;

    const CHAIN: i64 = 8453;
    const V3_POOL: &str = "0x7b8c1d2E3f4a5b6c7d8E9f0A1b2C3D4E5f6a7b8c";
    const V4_MANAGER: &str = "0x498581fF718922c3f8e6A244956aF099B2652b2b";
    const V4_POOL_HASH: &str = "0x96d4b53a38337a5733179751781178a2613306063c511b78cd02684739288c0a";

    /// A writable copy of the parity fixture: a held read takes the database's
    /// shared maintenance participation, which creates a lock file beside the
    /// file, so the frozen fixture itself is never opened. The copy's Drop
    /// removes it even when a test panics.
    struct FixtureCopy(std::path::PathBuf);

    impl AsRef<std::path::Path> for FixtureCopy {
        fn as_ref(&self) -> &std::path::Path {
            &self.0
        }
    }

    impl std::ops::Deref for FixtureCopy {
        type Target = std::path::Path;

        fn deref(&self) -> &Self::Target {
            &self.0
        }
    }

    impl Drop for FixtureCopy {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
            let _ = std::fs::remove_file(format!("{}-wal", self.0.display()));
            let _ = std::fs::remove_file(format!("{}-shm", self.0.display()));
        }
    }

    fn fixture_copy(tag: &str) -> FixtureCopy {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let source = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../foundation/degenbot-db/tests/fixtures/parity.db");
        assert!(
            source.exists(),
            "parity fixture missing at {} — the held tick-map seam test cannot run without it",
            source.display()
        );
        let sequence = NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let copy = std::env::temp_dir().join(format!(
            "degenbot-held-tick-maps-{}-{tag}-{sequence}.db",
            std::process::id()
        ));
        std::fs::copy(&source, &copy).expect("copy the parity fixture");
        FixtureCopy(copy)
    }

    /// The seam answers exactly the raw tick-map door's values: the typed holder
    /// path and the per-call handle cannot drift.
    #[test]
    fn the_held_seam_answers_the_raw_tick_map_door() {
        let database = fixture_copy("ready");
        {
            let conn =
                rusqlite::Connection::open(&database).expect("open fixture copy for seeding");
            let hash = format!("0x{}", "11".repeat(32));
            conn.execute(
                "UPDATE pool_sync_cursors SET state = 'ready', snapshot_block = 100, \
                 snapshot_hash = ?1, synced_through_block = 100, synced_through_hash = ?1",
                rusqlite::params![hash],
            )
            .expect("seed ready cursors in the fixture copy");
        }
        let (raw, _state) = DegenbotDb::open(&database).expect("open the fixture copy");
        let (held, _state) = HeldRead::open(&database).expect("open the held read");
        let seam = HeldTickMaps::new(held.acquire().expect("an open cut admits holders"));
        let v3_pool = Address::parse_checksummed(V3_POOL, None).expect("checksummed");
        let v4_manager = Address::parse_checksummed(V4_MANAGER, None).expect("checksummed");
        let v4_hash = B256::from_slice(&alloy::hex::decode(&V4_POOL_HASH[2..]).expect("hex"));

        assert_eq!(
            seam.fetch_liquidity_map(v3_pool).expect("v3 map"),
            raw.fetch_liquidity_map(v3_pool).expect("raw v3 map"),
            "the V3 tick map is one value through either door"
        );
        assert_eq!(
            seam.fetch_liquidity_map_v4(v4_manager, v4_hash)
                .expect("v4 map"),
            raw.fetch_liquidity_map_v4(v4_manager, v4_hash)
                .expect("raw v4 map"),
            "the V4 tick map is one value through either door"
        );
        assert_eq!(
            seam.fetch_liquidity_update_block(v3_pool)
                .expect("v3 clock"),
            raw.fetch_liquidity_update_block(v3_pool)
                .expect("raw v3 clock"),
            "the V3 liquidity clock is the pool's own row"
        );
        assert_eq!(
            seam.fetch_liquidity_update_block_v4(v4_manager, v4_hash)
                .expect("v4 clock"),
            raw.fetch_liquidity_update_block_v4(v4_manager, v4_hash)
                .expect("raw v4 clock"),
            "the V4 liquidity clock is the pool's own row"
        );
        for family in [ExchangeFamily::V3, ExchangeFamily::V4] {
            assert_eq!(
                seam.fetch_newest_update_block(CHAIN, family)
                    .expect("family clock"),
                raw.fetch_newest_update_block(CHAIN, family)
                    .expect("raw family clock"),
                "the per-family newest update block is one value through either door"
            );
        }

        drop(seam);
        held.close().expect("the sole holder releases the cut");
    }

    /// An unproven fixture (the shipped parity fixture's Discovered cursors)
    /// reports distinct `Unproven` anchors and bypasses every held-cut DB map so
    /// the caller falls back to a chain cold start rather than stale liquidity.
    #[test]
    fn unproven_fixture_bypasses_maps_and_reports_anchor_states() {
        let database = fixture_copy("unproven");
        let (held, _state) = HeldRead::open(&database).expect("open the held read");
        let seam = HeldTickMaps::new(held.acquire().expect("an open cut admits holders"));
        let v3_pool = Address::parse_checksummed(V3_POOL, None).expect("checksummed");
        let v4_manager = Address::parse_checksummed(V4_MANAGER, None).expect("checksummed");
        let v4_hash = B256::from_slice(&alloy::hex::decode(&V4_POOL_HASH[2..]).expect("hex"));

        assert_eq!(
            seam.fetch_family_anchor(CHAIN, ExchangeFamily::V3)
                .expect("v3 anchor"),
            FamilyAnchor::Unproven
        );
        assert_eq!(
            seam.fetch_family_anchor(CHAIN, ExchangeFamily::V4)
                .expect("v4 anchor"),
            FamilyAnchor::Unproven
        );
        assert_eq!(
            seam.fetch_newest_update_block(CHAIN, ExchangeFamily::V3)
                .expect("v3 clock"),
            None
        );
        assert_eq!(seam.fetch_liquidity_map(v3_pool).expect("v3 map"), None);
        assert_eq!(
            seam.fetch_liquidity_map_v4(v4_manager, v4_hash)
                .expect("v4 map"),
            None
        );
        assert_eq!(
            seam.fetch_liquidity_update_block(v3_pool)
                .expect("v3 clock"),
            None
        );
        assert_eq!(
            seam.fetch_liquidity_update_block_v4(v4_manager, v4_hash)
                .expect("v4 clock"),
            None
        );

        drop(seam);
        held.close().expect("the sole holder releases the cut");
    }

    /// B18-Q1: a cached same-pool hit (cached Some or cached None) must refuse
    /// once the owning cut starts closing, exactly like a live holder door.
    #[test]
    fn cached_map_and_update_reads_refuse_after_cut_starts_closing() {
        use std::sync::Arc;
        use std::time::Duration;

        let v3_pool = Address::parse_checksummed(V3_POOL, None).expect("checksummed");
        let missing = Address::from([0x99; 20]);
        for (tag, cached_none) in [("cached-some", false), ("cached-none", true)] {
            let database = fixture_copy(tag);
            {
                let conn =
                    rusqlite::Connection::open(&database).expect("open fixture copy for seeding");
                let hash = format!("0x{}", "11".repeat(32));
                conn.execute(
                    "UPDATE pool_sync_cursors SET state = 'ready', snapshot_block = 100,                      snapshot_hash = ?1, synced_through_block = 100, synced_through_hash = ?1",
                    rusqlite::params![hash],
                )
                .expect("seed ready cursors in the fixture copy");
            }
            let (held, _state) = HeldRead::open(&database).expect("open the held read");
            let held = Arc::new(held);
            let holder = held.acquire().expect("an open cut admits a holder");
            let seam = HeldTickMaps::new(holder);
            let target = if cached_none { missing } else { v3_pool };
            if cached_none {
                assert_eq!(
                    seam.fetch_liquidity_map(target).expect("prime None map"),
                    None
                );
                assert_eq!(
                    seam.fetch_liquidity_update_block(target)
                        .expect("prime None update block"),
                    None
                );
            } else {
                assert!(seam
                    .fetch_liquidity_map(target)
                    .expect("prime map")
                    .is_some());
                assert!(seam
                    .fetch_liquidity_update_block(target)
                    .expect("prime update block")
                    .is_some());
            }

            let closer = {
                let held = Arc::clone(&held);
                std::thread::spawn(move || held.close())
            };
            while !held.is_closed() {
                std::thread::sleep(Duration::from_millis(1));
            }
            let map_err = seam
                .fetch_liquidity_map(target)
                .expect_err("cached map must refuse after close starts");
            assert!(
                matches!(map_err, DbError::HeldReadClosed),
                "cached map refusal must carry the closed arm: {map_err:?}"
            );
            let update_err = seam
                .fetch_liquidity_update_block(target)
                .expect_err("cached update block must refuse after close starts");
            assert!(
                matches!(update_err, DbError::HeldReadClosed),
                "cached update refusal must carry the closed arm: {update_err:?}"
            );
            let live_target = if cached_none { v3_pool } else { missing };
            let live_err = seam
                .fetch_liquidity_map(live_target)
                .expect_err("a live holder map read must refuse after close starts");
            assert!(
                matches!(live_err, DbError::HeldReadClosed),
                "live holder refusal must carry the closed arm: {live_err:?}"
            );

            drop(seam);
            closer
                .join()
                .expect("closer thread joins")
                .expect("close completes once the cached holder drops");
        }
    }

    /// The closed-cut refusal maps to its own `DbError` arm instead of being
    /// relabeled as a row-decode failure; the database arm passes through
    /// unchanged.
    #[test]
    fn closed_cut_keeps_its_own_db_error_arm() {
        let closed = super::db_cause(ReadError::HeldReadClosed);
        assert!(
            matches!(closed, DbError::HeldReadClosed),
            "a closed cut must map to HeldReadClosed: {closed:?}"
        );
        assert!(
            !closed.to_string().contains("decode"),
            "a closed cut must not read as a decode failure: {closed}"
        );

        let db = super::db_cause(ReadError::Db(DbError::MissingRow("pool row".into())));
        assert!(
            matches!(db, DbError::MissingRow(_)),
            "a database refusal must pass through unchanged: {db:?}"
        );
    }
}
