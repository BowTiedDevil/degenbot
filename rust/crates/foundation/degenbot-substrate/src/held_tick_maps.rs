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
use degenbot_db::read::ExchangeFamily;
use degenbot_db::read_session::{Observe, PoolRef, ReadError};
use degenbot_db::snapshot::{LiquidityMap, TickMapDb};

/// A tick-map read seam over one tracked holder of a held read's frozen cut.
///
/// Constructed from [`degenbot_db::held_read::HeldRead::acquire`]; the holder
/// lives exactly as long as this adapter, so dropping it is what lets the
/// owning process close the cut.
pub struct HeldTickMaps {
    holder: HeldReadHolder<Observe>,
}

impl HeldTickMaps {
    /// Wrap one held-read holder as the tick-map seam.
    #[must_use]
    pub fn new(holder: HeldReadHolder<Observe>) -> Self {
        Self { holder }
    }

    fn snapshot(
        &self,
        pool: &PoolRef,
    ) -> Result<Option<degenbot_db::read_session::PoolSnapshot>, DbError> {
        self.holder.pool_snapshot(pool).map_err(db_cause)
    }
}

/// The typed doors fail on the database, or refuse once the cut is closing.
/// Row reads have no coordination or policy arm, so a non-database error is
/// rendered into this seam's own error type rather than dropped: the
/// consumer-facing `TickMapDb` vocabulary has no closed arm.
fn db_cause(error: ReadError) -> DbError {
    match error {
        ReadError::Db(error) => error,
        other => DbError::Decode(other.to_string()),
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
#[expect(clippy::expect_used, clippy::print_stderr)]
mod tests {
    use alloy::primitives::{Address, B256};

    use degenbot_db::connection::DegenbotDb;
    use degenbot_db::held_read::HeldRead;
    use degenbot_db::read::ExchangeFamily;
    use degenbot_db::snapshot::TickMapDb;

    use super::HeldTickMaps;

    const CHAIN: i64 = 8453;
    const V3_POOL: &str = "0x7b8c1d2E3f4a5b6c7d8E9f0A1b2C3D4E5f6a7b8c";
    const V4_MANAGER: &str = "0x498581fF718922c3f8e6A244956aF099B2652b2b";
    const V4_POOL_HASH: &str = "0x96d4b53a38337a5733179751781178a2613306063c511b78cd02684739288c0a";

    /// A writable copy of the parity fixture: a held read takes the database's
    /// shared maintenance participation, which creates a lock file beside the
    /// file, so the frozen fixture itself is never opened.
    fn fixture_copy() -> Option<std::path::PathBuf> {
        let source = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../foundation/degenbot-db/tests/fixtures/parity.db");
        if !source.exists() {
            return None;
        }
        let copy =
            std::env::temp_dir().join(format!("degenbot-held-tick-maps-{}.db", std::process::id()));
        std::fs::copy(&source, &copy).expect("copy the parity fixture");
        Some(copy)
    }

    /// The seam answers exactly the raw tick-map door's values: the typed holder
    /// path and the per-call handle cannot drift.
    #[test]
    fn the_held_seam_answers_the_raw_tick_map_door() {
        let Some(database) = fixture_copy() else {
            eprintln!("skipping: parity fixture not present");
            return;
        };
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
        std::fs::remove_file(&database).expect("the temp copy is removable");
    }
}
