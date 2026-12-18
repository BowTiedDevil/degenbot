//! Tests for `assemble_v3_tick_map` / `assemble_v4_tick_map`.
//!
//! Branches per family:
//! - Db hit (non-empty) → `Ok(Some((ticks, Tracked)))`.
//! - Db hit (empty map) → `Ok(Some((empty, Tracked)))` — a DB-registered pool
//!   with no mapped liquidity is a legitimately-empty Tracked pool (no Chain
//!   probe; a liquidity event reactivates it).
//! - Db miss → Chain arm / `Ok(None)`; a Chain hit seeds `Sparse` coverage.
//! - Db error → `Err(DbError)` (propagated).
//! - `db = None` (cold-start) → `Ok(None)` when no chain transport is wired.

#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::panic_in_result_fn,
    clippy::cast_possible_truncation
)]
use hashbrown::HashMap;

use alloy::primitives::{aliases::U128, Address, U256};
use degenbot_db::discovery::{V3PoolRowInput, V4PoolRowInput};
use degenbot_db::fixture::FixtureDb;
use degenbot_db::ApplyLiquidityAtTick;

use super::{
    assemble_v3_tick_map, assemble_v4_tick_map, reconcile_tracked_seed_from_source,
    TickMapAssemblyError, TickWordReconcileSource,
};
use crate::planning::{TickMapPoolIdentity, TickMapSeed, TickMapSource};
use crate::tick_map_fixture::tests::SeededDb;
use crate::{PoolTickCoverage, TickInfo};
use degenbot_pools::{FetchedTickWord, TickWordFetchError, TickWordKey, TickWordSource};

// ── fixtures ──────────────────────────────────────────────────────────────

const CHAIN: i64 = 1;

fn make_pool_addr() -> Address {
    Address::from([0xaa; 20])
}
fn make_token0() -> Address {
    Address::from([0x11; 20])
}
fn make_token1() -> Address {
    Address::from([0x22; 20])
}
fn make_factory() -> Address {
    Address::from([0xdd; 20])
}
fn make_manager() -> Address {
    Address::from([0xbb; 20])
}

/// A distinct V4 `StateView` contract address for tests (dummy — the tests use
/// `chain=None` or a `FakeChainRpc` that ignores the address).
fn make_state_view() -> Address {
    Address::from([0xee; 20])
}

/// A tick that's easy to assert against in the hit cases.
fn sample_tick_info(tick: i32) -> TickInfo {
    TickInfo {
        liquidity_gross: U128::from(1_000_000u64 * u64::from(tick.unsigned_abs()) + 1),
        liquidity_net: i128::from(tick) * 1_000,
        block: 0,
    }
}

/// Seed a V3 pool in the DB; return the seeded fixture + internal `pool_id` so
/// the test can also seed ticks (init maps + liq positions) and the helper's
/// `fetch_liquidity_map` will find them.
fn v3_db_with_pool() -> (SeededDb, i64) {
    let fx = SeededDb::empty();
    let factory = make_factory();
    fx.writer
        .upsert_exchange(CHAIN, "uniswap_v3", factory, None)
        .unwrap();
    let pool_address = make_pool_addr();
    fx.writer
        .upsert_v3_pools(
            CHAIN,
            "uniswap_v3",
            1, // the first-inserted exchange's id; mirrors liquidity_updater tests.
            1_000_000,
            &[V3PoolRowInput {
                address: pool_address,
                token0_address: make_token0(),
                token1_address: make_token1(),
                fee: 0,
                tick_spacing: 10,
            }],
        )
        .unwrap();
    let addr_s = pool_address.to_checksum(None);
    let pool_id: i64 = {
        let conn = fx.writer.lock();
        let pool_id = conn
            .query_row(
                "SELECT id FROM pools WHERE address = ?1 LIMIT 1",
                [&addr_s],
                |r| r.get(0),
            )
            .unwrap();
        let exchange_id: i64 = conn
            .query_row(
                "SELECT id FROM exchanges WHERE name = 'uniswap_v3' AND chain_id = ?1 LIMIT 1",
                [CHAIN],
                |r| r.get(0),
            )
            .unwrap();
        let hash = format!("0x{}", "11".repeat(32));
        conn.execute(
            "INSERT INTO pool_sync_cursors \
             (subject_kind, subject_id, exchange_id, state, snapshot_block, snapshot_hash, \
              synced_through_block, synced_through_hash) \
             VALUES ('pool', ?1, ?2, 'ready', 100, ?3, 100, ?3)",
            rusqlite::params![pool_id, exchange_id, hash],
        )
        .unwrap();
        pool_id
    };
    (fx, pool_id)
}

/// Seed a V4 manager + pool in the DB; return the seeded fixture + `managed_pool_id` + `pool_id_hash`.
fn v4_db_with_pool() -> (SeededDb, i64, [u8; 32]) {
    let fx = SeededDb::empty();
    let manager = make_manager();
    fx.writer
        .upsert_exchange(CHAIN, "uniswap_v4", manager, None)
        .unwrap();
    fx.writer
        .upsert_pool_manager(manager, CHAIN, "uniswap_v4", None, 1)
        .unwrap();
    let pool_id: [u8; 32] = [0xcc; 32];
    let mut pool_hash = String::from("0x");
    for b in pool_id {
        use std::fmt::Write as _;
        let _ = write!(pool_hash, "{b:02x}");
    }
    fx.writer
        .upsert_v4_pools(
            CHAIN,
            &manager.to_checksum(None),
            1_000_000,
            &[V4PoolRowInput {
                pool_hash: pool_hash.clone(),
                hooks: Address::ZERO,
                currency0_address: make_token0(),
                currency1_address: make_token1(),
                fee: 0,
                tick_spacing: 10,
            }],
        )
        .unwrap();
    let managed_pool_id: i64 = {
        let conn = fx.writer.lock();
        let managed_pool_id = conn
            .query_row(
                "SELECT managed_pool_id FROM uniswap_v4_pools WHERE pool_hash = ?1",
                [&pool_hash],
                |r| r.get(0),
            )
            .unwrap();
        let exchange_id: i64 = conn
            .query_row(
                "SELECT id FROM exchanges WHERE name = 'uniswap_v4' AND chain_id = ?1 LIMIT 1",
                [CHAIN],
                |r| r.get(0),
            )
            .unwrap();
        let hash = format!("0x{}", "22".repeat(32));
        conn.execute(
            "INSERT INTO pool_sync_cursors \
             (subject_kind, subject_id, exchange_id, state, snapshot_block, snapshot_hash, \
              synced_through_block, synced_through_hash) \
             VALUES ('managed_pool', ?1, ?2, 'ready', 100, ?3, 100, ?3)",
            rusqlite::params![managed_pool_id, exchange_id, hash],
        )
        .unwrap();
        managed_pool_id
    };
    (fx, managed_pool_id, pool_id)
}

/// Seed V3 tick ROWS (the liquidity positions).
fn seed_v3_ticks(db: &FixtureDb, pool_id: i64, ticks: &[i32]) {
    let mut tick_data: HashMap<i32, ApplyLiquidityAtTick> = HashMap::new();
    for &tick in ticks {
        let info = sample_tick_info(tick);
        tick_data.insert(
            tick,
            ApplyLiquidityAtTick {
                liquidity_gross: info.liquidity_gross,
                liquidity_net: info.liquidity_net,
                block: 0,
            },
        );
    }
    db.upsert_v3_liquidity_positions(pool_id, &tick_data)
        .unwrap();
    db.lock()
        .execute(
            "UPDATE uniswap_v3_pools SET liquidity_update_block = 0 WHERE pool_id = ?1",
            [pool_id],
        )
        .unwrap();
}

/// Seed V4 tick ROWS (`managed_pool_id` version of `seed_v3_ticks`).
fn seed_v4_ticks(db: &FixtureDb, managed_pool_id: i64, ticks: &[i32]) {
    let mut tick_data: HashMap<i32, ApplyLiquidityAtTick> = HashMap::new();
    for &tick in ticks {
        let info = sample_tick_info(tick);
        tick_data.insert(
            tick,
            ApplyLiquidityAtTick {
                liquidity_gross: info.liquidity_gross,
                liquidity_net: info.liquidity_net,
                block: 0,
            },
        );
    }
    db.upsert_v4_liquidity_positions(managed_pool_id, &tick_data)
        .unwrap();
    db.lock()
        .execute(
            "UPDATE uniswap_v4_pools SET liquidity_update_block = 0 WHERE managed_pool_id = ?1",
            [managed_pool_id],
        )
        .unwrap();
}

// ── V3 tests ──────────────────────────────────────────────────────────────

#[test]
fn v3_store_miss_db_hit_non_empty_returns_tracked_ticks() {
    let (fx, pool_id) = v3_db_with_pool();
    seed_v3_ticks(&fx.writer, pool_id, &[10, 20]);
    let addr = make_pool_addr();

    // The Db arm's non-empty Tracked map is reconciled against CHAIN truth, so
    // the chain word 0 (bits 1,2 = the two seeded rows at spacing 10) is wired.
    let rpc = chain_word_rpc(
        (U256::from(1u64) << 1) | (U256::from(1u64) << 2),
        TickWordKey::V3 {
            address: addr,
            tick_spacing: 10,
        },
    );
    let result =
        assemble_v3_tick_map(Some(&fx.tick_maps().seam), addr, 0, 10, 0, Some(&rpc)).unwrap();
    let Some((ticks, coverage)) = result else {
        panic!("Db hit should return Some");
    };
    assert_eq!(coverage, PoolTickCoverage::Tracked);
    assert_eq!(ticks.len(), 2);
    assert_eq!(ticks.get(&10), Some(&sample_tick_info(10)));
    assert_eq!(ticks.get(&20), Some(&sample_tick_info(20)));
}

#[test]
fn v3_store_miss_db_hit_empty_map_returns_tracked_empty() {
    // Pool exists in the DB but has no init/liq rows — an empty snapshot. That
    // is a legitimately-empty TRACKED pool (authoritative: it came from the
    // DB, so no Chain/RPC probe), not a miss; a later liquidity event
    // reactivates it via the tracked tick-data path.
    let (fx, _pool_id) = v3_db_with_pool();

    let result =
        assemble_v3_tick_map(Some(&fx.tick_maps().seam), make_pool_addr(), 0, 10, 0, None).unwrap();
    let Some((ticks, coverage)) = result else {
        panic!("empty Db snapshot should resolve to Tracked-empty, not a miss");
    };
    assert_eq!(coverage, PoolTickCoverage::Tracked);
    assert!(ticks.is_empty(), "no mapped liquidity → empty tick map");
}

#[test]
fn v3_store_miss_db_miss_pool_not_found_returns_miss() {
    // A fresh DB with no pools at all — `fetch_liquidity_map` returns Ok(None).
    let fx = SeededDb::empty();

    let result =
        assemble_v3_tick_map(Some(&fx.tick_maps().seam), make_pool_addr(), 0, 10, 0, None).unwrap();
    assert!(result.is_none(), "pool not in DB → miss");
}

#[test]
fn v3_store_miss_db_error_is_propagated_not_swallowed() {
    // Corrupt the `liquidity_gross` column with an undecodable string. The Db
    // query returns `Err(DbError::Decode)`; the helper MUST propagate it
    // (Decision 8 (A) — behavior change from Python's contextlib.suppress).
    let (fx, pool_id) = v3_db_with_pool();
    seed_v3_ticks(&fx.writer, pool_id, &[10]);
    {
        let conn = fx.writer.lock();
        conn.execute(
            "UPDATE liquidity_positions SET liquidity_gross = 'not-a-number' \
             WHERE pool_id = ?1",
            [pool_id],
        )
        .unwrap();
    }

    let result = assemble_v3_tick_map(Some(&fx.tick_maps().seam), make_pool_addr(), 0, 10, 0, None);
    assert!(
        result.is_err(),
        "Db error must propagate (Decision 8 (A)) — helper must NOT swallow"
    );
    let err = result.unwrap_err();
    assert!(
        matches!(
            err,
            TickMapAssemblyError::Db(degenbot_db::DbError::Decode(_))
        ),
        "expected DbError::Decode from the bad VARCHAR, got {err:?}"
    );
}

#[test]
fn v3_db_none_cold_start_returns_miss() {
    let result = assemble_v3_tick_map(None, make_pool_addr(), 0, 10, 0, None).unwrap();
    assert!(result.is_none(), "cold-start (db=None, chain=None) → miss");
}

// ── V4 tests ──────────────────────────────────────────────────────────────

#[test]
fn v4_store_miss_db_hit_non_empty_returns_tracked_ticks() {
    let (fx, managed_id, pool_id) = v4_db_with_pool();
    seed_v4_ticks(&fx.writer, managed_id, &[-10, 10]);
    let mgr = make_manager();

    // Rows at ticks -10 (word -1, bit 255) and 10 (word 0, bit 1) span two
    // words, so the chain fake is word-aware; both chain words must agree.
    let rpc = WordMapChainRpc {
        words: [(-1, U256::from(1u64) << 255), (0, U256::from(1u64) << 1)]
            .into_iter()
            .collect(),
    };
    let result = assemble_v4_tick_map(
        Some(&fx.tick_maps().seam),
        mgr,
        make_state_view(),
        pool_id,
        0,
        10,
        0,
        Some(&rpc),
    )
    .unwrap();
    let Some((ticks, coverage)) = result else {
        panic!("Db hit should return Some");
    };
    assert_eq!(coverage, PoolTickCoverage::Tracked);
    assert_eq!(ticks.len(), 2);
    assert_eq!(ticks.get(&-10), Some(&sample_tick_info(-10)));
    assert_eq!(ticks.get(&10), Some(&sample_tick_info(10)));
}

#[test]
fn v4_store_miss_db_hit_empty_map_returns_tracked_empty() {
    // V4 twin: a DB-registered pool with an empty snapshot is a legitimately-
    // empty TRACKED pool (no Chain probe; a ModifyLiquidity event reactivates).
    let (fx, _managed_id, pool_id) = v4_db_with_pool();
    let result = assemble_v4_tick_map(
        Some(&fx.tick_maps().seam),
        make_manager(),
        make_state_view(),
        pool_id,
        0,
        10,
        0,
        None,
    )
    .unwrap();
    let Some((ticks, coverage)) = result else {
        panic!("empty Db snapshot should resolve to Tracked-empty, not a miss");
    };
    assert_eq!(coverage, PoolTickCoverage::Tracked);
    assert!(ticks.is_empty(), "no mapped liquidity → empty tick map");
}

#[test]
fn v4_store_miss_db_miss_pool_not_found_returns_miss() {
    let fx = SeededDb::empty();
    let pool_id = [0xee; 32];
    let result = assemble_v4_tick_map(
        Some(&fx.tick_maps().seam),
        make_manager(),
        make_state_view(),
        pool_id,
        0,
        10,
        0,
        None,
    )
    .unwrap();
    assert!(result.is_none(), "pool not in DB → miss");
}

#[test]
fn v4_store_miss_db_error_is_propagated_not_swallowed() {
    let (fx, managed_id, pool_id) = v4_db_with_pool();
    seed_v4_ticks(&fx.writer, managed_id, &[10]);
    {
        let conn = fx.writer.lock();
        conn.execute(
            "UPDATE managed_pool_liquidity_positions SET liquidity_gross = 'bad' \
             WHERE managed_pool_id = ?1",
            [managed_id],
        )
        .unwrap();
    }

    let result = assemble_v4_tick_map(
        Some(&fx.tick_maps().seam),
        make_manager(),
        make_state_view(),
        pool_id,
        0,
        10,
        0,
        None,
    );
    assert!(result.is_err(), "Db error must propagate (Decision 8 (A))");
    let err = result.unwrap_err();
    assert!(
        matches!(
            err,
            TickMapAssemblyError::Db(degenbot_db::DbError::Decode(_))
        ),
        "expected DbError::Decode, got {err:?}"
    );
}

#[test]
fn v4_db_none_cold_start_returns_miss() {
    let pool_id = [0xee; 32];
    let result = assemble_v4_tick_map(
        None,
        make_manager(),
        make_state_view(),
        pool_id,
        0,
        10,
        0,
        None,
    )
    .unwrap();
    assert!(result.is_none(), "cold-start (db=None, chain=None) → miss");
}

// ── Chain arm tests ─────────────────────────────

/// A `TickWordSource` fake for the Chain-arm tests, so the assemble-helper
/// tests stay self-contained.
#[derive(Debug)]
struct FakeChainRpc {
    /// The `FetchedTickWord` to return on a hit. `None` → the trait method
    /// returns `Ok(None)` (all-zero bitmap).
    hit: Option<FetchedTickWord>,
    /// If `true`, the trait method returns `Err(TickWordFetchError::FetchFailed)`.
    fail_rpc: bool,
    /// The pool identity the production assembly must address these reads by.
    expected_key: TickWordKey,
    /// The snapshot block every read must carry.
    expected_block: u64,
}

impl TickWordSource for FakeChainRpc {
    fn fetch_tick_word(
        &self,
        key: &TickWordKey,
        word: i32,
        block: u64,
    ) -> Result<Option<FetchedTickWord>, TickWordFetchError> {
        assert_eq!(
            key, &self.expected_key,
            "the chain read must address the pool identity of record"
        );
        assert_eq!(
            block, self.expected_block,
            "the chain read must carry the snapshot block"
        );
        if self.fail_rpc {
            return Err(TickWordFetchError::FetchFailed);
        }
        Ok(self.hit.clone().map(|hit| FetchedTickWord { word, ..hit }))
    }
}

/// A word-aware chain fake: each requested word's bitmap is returned, so a row
/// set spanning several words (a negative tick's word included) reconciles.
/// The requested representative tick (`word * 256 * spacing`) fixes the word.
#[derive(Debug)]
struct WordMapChainRpc {
    words: HashMap<i32, U256>,
}

impl WordMapChainRpc {
    fn fetch(&self, word: i32) -> FetchedTickWord {
        let bitmap = self.words.get(&word).copied().unwrap_or(U256::ZERO);
        FetchedTickWord {
            bitmap: Some(bitmap),
            word,
            ticks: HashMap::new(),
        }
    }
}

impl TickWordSource for WordMapChainRpc {
    fn fetch_tick_word(
        &self,
        _key: &TickWordKey,
        word: i32,
        _block: u64,
    ) -> Result<Option<FetchedTickWord>, TickWordFetchError> {
        Ok(Some(self.fetch(word)))
    }
}

fn chain_tick_info(tick: i32) -> TickInfo {
    TickInfo {
        liquidity_gross: U128::from(7_000u64 * u64::from(tick.unsigned_abs()) + 1),
        liquidity_net: i128::from(tick) * 700,
        block: 0,
    }
}

#[test]
fn v3_chain_hit_after_store_db_miss_returns_sparse_ticks() {
    // (a) Genuine Db miss (pool NOT in DB) + Chain hit → Some((ticks, Sparse)).
    // Sparse (NOT Tracked): only one word's ticks seeded. An EMPTY Db map is
    // now a Tracked-empty pool, so it no longer exercises the Chain arm.
    let fx = SeededDb::empty();
    let addr = make_pool_addr();
    let chain_hit = FetchedTickWord {
        bitmap: Some(U256::ZERO),
        word: 0,
        ticks: [(10, chain_tick_info(10)), (20, chain_tick_info(20))]
            .into_iter()
            .collect(),
    };
    let rpc = FakeChainRpc {
        hit: Some(chain_hit),
        fail_rpc: false,
        expected_key: TickWordKey::V3 {
            address: addr,
            tick_spacing: 1,
        },
        expected_block: 100,
    };

    let result =
        assemble_v3_tick_map(Some(&fx.tick_maps().seam), addr, 10, 1, 100, Some(&rpc)).unwrap();
    let Some((ticks, coverage)) = result else {
        panic!("Chain hit should return Some");
    };
    assert_eq!(coverage, PoolTickCoverage::Sparse, "Chain hit → Sparse");
    assert_eq!(ticks.len(), 2, "both seeded ticks present");
    assert_eq!(ticks.get(&10), Some(&chain_tick_info(10)));
    assert_eq!(ticks.get(&20), Some(&chain_tick_info(20)));
}

#[test]
fn mixed_pending_v3_map_is_bypassed_and_chain_truth_prevents_stale_liquidity() {
    use degenbot_db::snapshot::TickMapDb;

    let (fx, pool_id) = v3_db_with_pool();
    let addr = make_pool_addr();
    seed_v3_ticks(&fx.writer, pool_id, &[10]);
    fx.writer
        .lock()
        .execute(
            "UPDATE pool_sync_cursors SET state = 'pending' \
             WHERE subject_kind = 'pool' AND subject_id = ?1",
            rusqlite::params![pool_id],
        )
        .unwrap();

    let maps = fx.tick_maps();
    assert_eq!(
        maps.seam.fetch_liquidity_map(addr).unwrap(),
        None,
        "the pending V3 snapshot map at 100 is bypassed"
    );

    let stale = sample_tick_info(10);
    let mut post_mint = chain_tick_info(10);
    post_mint.liquidity_gross = U128::from(123_456u64);
    assert_ne!(post_mint.liquidity_gross, stale.liquidity_gross);
    let rpc = FakeChainRpc {
        hit: Some(FetchedTickWord {
            bitmap: Some(U256::from(1u64) << 1),
            word: 0,
            ticks: [(10, post_mint.clone())].into_iter().collect(),
        }),
        fail_rpc: false,
        expected_key: TickWordKey::V3 {
            address: addr,
            tick_spacing: 10,
        },
        expected_block: 150,
    };

    let result = assemble_v3_tick_map(Some(&maps.seam), addr, 10, 10, 150, Some(&rpc))
        .unwrap()
        .expect("chain truth must seed the Sparse pool");
    assert_eq!(
        result.1,
        PoolTickCoverage::Sparse,
        "bypassed pending DB map falls back to the chain arm"
    );
    assert_eq!(
        result.0.get(&10),
        Some(&post_mint),
        "the partial Mint at 150 is reflected instead of the stale DB map at 100"
    );
}

#[test]
fn v3_chain_zero_bitmap_returns_none() {
    // (b) Genuine Db miss + Chain returns None (all-zero bitmap) → Ok(None).
    // An EMPTY Db map would be Tracked-empty, so a fresh DB (pool absent)
    // exercises the Chain arm.
    let fx = SeededDb::empty();
    let addr = make_pool_addr();
    let rpc = FakeChainRpc {
        hit: None,
        fail_rpc: false,
        expected_key: TickWordKey::V3 {
            address: addr,
            tick_spacing: 1,
        },
        expected_block: 100,
    };

    let result =
        assemble_v3_tick_map(Some(&fx.tick_maps().seam), addr, 10, 1, 100, Some(&rpc)).unwrap();
    assert!(result.is_none(), "all-zero bitmap → Ok(None)");
}

#[test]
fn v3_chain_rpc_error_is_propagated_not_swallowed() {
    // (c) Genuine Db miss (pool absent) + TickWordFetchError::FetchFailed surfaces as
    // TickMapAssemblyError::Chain — NOT swallowed (Decision 8 (A)).
    let fx = SeededDb::empty();
    let addr = make_pool_addr();
    let rpc = FakeChainRpc {
        hit: None,
        fail_rpc: true,
        expected_key: TickWordKey::V3 {
            address: addr,
            tick_spacing: 1,
        },
        expected_block: 100,
    };

    let result = assemble_v3_tick_map(Some(&fx.tick_maps().seam), addr, 10, 1, 100, Some(&rpc));
    let err = result.expect_err("Chain Rpc error must propagate (Decision 8 (A))");
    assert!(
        matches!(
            err,
            TickMapAssemblyError::Chain(TickWordFetchError::FetchFailed)
        ),
        "expected Chain(TickWordFetchError::FetchFailed), got {err:?}"
    );
}

#[test]
fn v3_chain_none_falls_through_returns_none() {
    // (d) chain=None → Chain arm doesn't fire; true Db miss (pool absent) →
    // Ok(None). An EMPTY Db map is Tracked-empty, so it does not reach here.
    let fx = SeededDb::empty();
    let addr = make_pool_addr();

    let result = assemble_v3_tick_map(Some(&fx.tick_maps().seam), addr, 10, 1, 100, None).unwrap();
    assert!(result.is_none(), "chain=None + Db miss → Ok(None)");
}

#[test]
fn v4_chain_hit_after_store_db_miss_returns_sparse_ticks() {
    // V4 Chain hit — twin of the V3 one. Pool ABSENT from the DB (genuine
    // miss) so the Chain arm fires; an empty Db map is Tracked-empty.
    let fx = SeededDb::empty();
    let pool_id = [0xee; 32];
    let mgr = make_manager();
    let chain_hit = FetchedTickWord {
        bitmap: Some(U256::ZERO),
        word: 0,
        ticks: [(-10, chain_tick_info(-10)), (10, chain_tick_info(10))]
            .into_iter()
            .collect(),
    };
    let rpc = FakeChainRpc {
        hit: Some(chain_hit),
        fail_rpc: false,
        expected_key: TickWordKey::V4 {
            state_view: make_state_view(),
            pool_id,
            tick_spacing: 1,
        },
        expected_block: 100,
    };

    let result = assemble_v4_tick_map(
        Some(&fx.tick_maps().seam),
        mgr,
        make_state_view(),
        pool_id,
        10,
        1,
        100,
        Some(&rpc),
    )
    .unwrap();
    let Some((ticks, coverage)) = result else {
        panic!("Chain hit should return Some");
    };
    assert_eq!(coverage, PoolTickCoverage::Sparse);
    assert_eq!(ticks.len(), 2);
    assert_eq!(ticks.get(&-10), Some(&chain_tick_info(-10)));
    assert_eq!(ticks.get(&10), Some(&chain_tick_info(10)));
}

#[test]
fn v4_chain_rpc_error_is_propagated_not_swallowed() {
    // V4 Chain-error propagation — twin of the V3 test (c). Pool ABSENT from
    // the DB (genuine miss) so the Chain arm runs.
    let fx = SeededDb::empty();
    let pool_id = [0xee; 32];
    let mgr = make_manager();
    let rpc = FakeChainRpc {
        hit: None,
        fail_rpc: true,
        expected_key: TickWordKey::V4 {
            state_view: make_state_view(),
            pool_id,
            tick_spacing: 1,
        },
        expected_block: 100,
    };

    let result = assemble_v4_tick_map(
        Some(&fx.tick_maps().seam),
        mgr,
        make_state_view(),
        pool_id,
        10,
        1,
        100,
        Some(&rpc),
    );
    let err = result.expect_err("Chain Rpc error must propagate");
    assert!(
        matches!(
            err,
            TickMapAssemblyError::Chain(TickWordFetchError::FetchFailed)
        ),
        "expected Chain(TickWordFetchError::FetchFailed), got {err:?}"
    );
}

// ── Tracked intake reconciliation (chain truth)  ─────────────────
//
//  A Tracked Db snapshot's tick rows are reconciled against the word bitmaps
//  READ FROM CHAIN at the snapshot block: a liquidity_gross > 0 row must have
//  its bit set in the chain word that holds it, and every set bit of a chain
//  word must have a gross>0 row at that grid tick. A snapshot that disagrees
//  with the chain is REJECTED at intake with a typed InconsistentTickMap
//  error; a Tracked snapshot with no chain transport is a typed
//  ChainUnavailable refusal (never a silent pass). Sparse / Chain-arm data is
//  indeterminate by construction and is never checked. Snapshot-internal
//  consistency is not an intake gate — it is schema/decode validation.

/// The chain word (word 0) a `FakeChainRpc` reports: the bitmap fetched from
/// chain at the snapshot block drives the whole reconciliation.
fn chain_word_rpc(bitmap: U256, expected_key: TickWordKey) -> FakeChainRpc {
    FakeChainRpc {
        hit: Some(FetchedTickWord {
            bitmap: Some(bitmap),
            word: 0,
            ticks: HashMap::new(),
        }),
        fail_rpc: false,
        expected_key,
        expected_block: 0,
    }
}

/// Seed a V3 pool with tick ROWS. `rows`: (tick, `liquidity_gross`); gross 0 =
/// a de-initialized tick row still present in the table. The retired word-value
/// map is no longer seeded — the chain-truth reconciliation reads CHAIN words.
fn seed_v3_divergent(db: &FixtureDb, pool_id: i64, rows: &[(i32, u128)]) {
    let mut tick_data: HashMap<i32, ApplyLiquidityAtTick> = HashMap::new();
    for (tick, gross) in rows {
        tick_data.insert(
            *tick,
            ApplyLiquidityAtTick {
                liquidity_gross: U128::from(*gross),
                liquidity_net: i128::from(*gross as i64),
                block: 0,
            },
        );
    }
    db.upsert_v3_liquidity_positions(pool_id, &tick_data)
        .unwrap();
    db.lock()
        .execute(
            "UPDATE uniswap_v3_pools SET liquidity_update_block = 0 WHERE pool_id = ?1",
            [pool_id],
        )
        .unwrap();
}

fn seed_v4_divergent(db: &FixtureDb, managed_pool_id: i64, rows: &[(i32, u128)]) {
    let mut tick_data: HashMap<i32, ApplyLiquidityAtTick> = HashMap::new();
    for (tick, gross) in rows {
        tick_data.insert(
            *tick,
            ApplyLiquidityAtTick {
                liquidity_gross: U128::from(*gross),
                liquidity_net: i128::from(*gross as i64),
                block: 0,
            },
        );
    }
    db.upsert_v4_liquidity_positions(managed_pool_id, &tick_data)
        .unwrap();
    db.lock()
        .execute(
            "UPDATE uniswap_v4_pools SET liquidity_update_block = 0 WHERE managed_pool_id = ?1",
            [managed_pool_id],
        )
        .unwrap();
}

#[test]
fn v3_tracked_chain_bit_without_row_rejected_at_intake() {
    // The snapshot has one row at tick 20 (word 0 bit 2), but the CHAIN word 0
    // reports bits 2 AND 3 — bit 3 (tick 30) has no gross>0 snapshot row.
    let (fx, pool_id) = v3_db_with_pool();
    seed_v3_divergent(&fx.writer, pool_id, &[(20, 1_000_000)]);
    let rpc = chain_word_rpc(
        (U256::from(1u64) << 2) | (U256::from(1u64) << 3),
        TickWordKey::V3 {
            address: make_pool_addr(),
            tick_spacing: 10,
        },
    );
    let err = assemble_v3_tick_map(
        Some(&fx.tick_maps().seam),
        make_pool_addr(),
        0,
        10,
        0,
        Some(&rpc),
    )
    .expect_err("a chain bit without a row must be rejected at intake");
    assert!(
        matches!(err, TickMapAssemblyError::InconsistentTickMap { .. }),
        "expected InconsistentTickMap, got {err:?}"
    );
}

#[test]
fn v3_tracked_row_without_chain_bit_rejected_at_intake() {
    // The snapshot has a gross>0 row at tick 10 (bit 1), but the CHAIN word 0
    // reports only bit 2 — the row has no chain bit.
    let (fx, pool_id) = v3_db_with_pool();
    seed_v3_divergent(&fx.writer, pool_id, &[(10, 1_000_000)]);
    let rpc = chain_word_rpc(
        U256::from(1u64) << 2,
        TickWordKey::V3 {
            address: make_pool_addr(),
            tick_spacing: 10,
        },
    );
    let err = assemble_v3_tick_map(
        Some(&fx.tick_maps().seam),
        make_pool_addr(),
        0,
        10,
        0,
        Some(&rpc),
    )
    .expect_err("a gross>0 row without its chain bit must be rejected at intake");
    assert!(
        matches!(err, TickMapAssemblyError::InconsistentTickMap { .. }),
        "expected InconsistentTickMap, got {err:?}"
    );
}

#[test]
fn v3_tracked_consistent_snapshot_accepted() {
    // Snapshot rows at 10, 20 ⇔ the CHAIN word 0 bits 1, 2.
    let (fx, pool_id) = v3_db_with_pool();
    seed_v3_divergent(&fx.writer, pool_id, &[(10, 1_000_000), (20, 2_000_000)]);
    let rpc = chain_word_rpc(
        (U256::from(1u64) << 1) | (U256::from(1u64) << 2),
        TickWordKey::V3 {
            address: make_pool_addr(),
            tick_spacing: 10,
        },
    );
    let result = assemble_v3_tick_map(
        Some(&fx.tick_maps().seam),
        make_pool_addr(),
        0,
        10,
        0,
        Some(&rpc),
    )
    .unwrap();
    let Some((ticks, coverage)) = result else {
        panic!("a consistent snapshot must return Some");
    };
    assert_eq!(coverage, PoolTickCoverage::Tracked);
    assert_eq!(ticks.len(), 2);
    assert_eq!(
        ticks.get(&10),
        Some(&TickInfo {
            liquidity_gross: U128::from(1_000_000u128),
            liquidity_net: 1_000_000i128,
            block: 0,
        })
    );
}

#[test]
fn v3_tracked_gross_zero_row_is_ignored_by_chain_truth() {
    // CHAIN word 0 bit 1 (tick 10). The tick 20 row has gross == 0 (fully
    // de-initialized) — the row side skips it, so the map is consistent.
    let (fx, pool_id) = v3_db_with_pool();
    seed_v3_divergent(&fx.writer, pool_id, &[(10, 1_000_000), (20, 0)]);
    let rpc = chain_word_rpc(
        U256::from(1u64) << 1,
        TickWordKey::V3 {
            address: make_pool_addr(),
            tick_spacing: 10,
        },
    );
    let result = assemble_v3_tick_map(
        Some(&fx.tick_maps().seam),
        make_pool_addr(),
        0,
        10,
        0,
        Some(&rpc),
    )
    .unwrap();
    let Some((ticks, coverage)) = result else {
        panic!("a gross=0 row with no chain bit is consistent");
    };
    assert_eq!(coverage, PoolTickCoverage::Tracked);
    assert_eq!(ticks.len(), 2);
}

#[test]
fn v3_tracked_chain_bit_over_gross_zero_row_rejected() {
    // CHAIN word 0 bit 2 (tick 20) is set, but the snapshot's only tick-20 row
    // has gross == 0 — on the chain the bit means a live position the snapshot
    // does not carry.
    let (fx, pool_id) = v3_db_with_pool();
    seed_v3_divergent(&fx.writer, pool_id, &[(20, 0)]);
    let rpc = chain_word_rpc(
        U256::from(1u64) << 2,
        TickWordKey::V3 {
            address: make_pool_addr(),
            tick_spacing: 10,
        },
    );
    let err = assemble_v3_tick_map(
        Some(&fx.tick_maps().seam),
        make_pool_addr(),
        0,
        10,
        0,
        Some(&rpc),
    )
    .expect_err("a chain bit over a gross=0 row must be rejected at intake");
    assert!(
        matches!(err, TickMapAssemblyError::InconsistentTickMap { .. }),
        "expected InconsistentTickMap, got {err:?}"
    );
}

#[test]
fn v3_tracked_chain_unavailable_is_a_typed_failure() {
    // A non-empty Tracked snapshot with no chain transport cannot be
    // reconciled — the gate refuses rather than registering unverified.
    let (fx, pool_id) = v3_db_with_pool();
    seed_v3_divergent(&fx.writer, pool_id, &[(20, 1_000_000)]);
    let err = assemble_v3_tick_map(Some(&fx.tick_maps().seam), make_pool_addr(), 0, 10, 0, None)
        .expect_err("no chain transport → typed failure, never a silent pass");
    assert!(
        matches!(err, TickMapAssemblyError::ChainUnavailable),
        "expected ChainUnavailable, got {err:?}"
    );
}

#[test]
fn v3_tracked_chain_fetch_error_is_a_typed_failure() {
    // The chain transport is wired but the word fetch fails — a loud typed
    // refusal, not a silent pass.
    let (fx, pool_id) = v3_db_with_pool();
    seed_v3_divergent(&fx.writer, pool_id, &[(20, 1_000_000)]);
    let rpc = FakeChainRpc {
        hit: None,
        fail_rpc: true,
        expected_key: TickWordKey::V3 {
            address: make_pool_addr(),
            tick_spacing: 10,
        },
        expected_block: 0,
    };
    let err = assemble_v3_tick_map(
        Some(&fx.tick_maps().seam),
        make_pool_addr(),
        0,
        10,
        0,
        Some(&rpc),
    )
    .expect_err("a chain fetch failure must be a typed refusal");
    assert!(
        matches!(
            err,
            TickMapAssemblyError::Chain(TickWordFetchError::FetchFailed)
        ),
        "expected Chain(Rpc), got {err:?}"
    );
}

#[test]
fn v4_tracked_chain_bit_without_row_rejected_at_intake() {
    // V4 twin: the snapshot has a row at tick 10 (bit 1); the CHAIN word 0
    // reports bits 1 AND 2 — bit 2 has no row.
    let (fx, managed_pool_id, pool_id) = v4_db_with_pool();
    seed_v4_divergent(&fx.writer, managed_pool_id, &[(10, 1_000_000)]);
    let rpc = chain_word_rpc(
        (U256::from(1u64) << 1) | (U256::from(1u64) << 2),
        TickWordKey::V4 {
            state_view: make_state_view(),
            pool_id,
            tick_spacing: 10,
        },
    );
    let err = assemble_v4_tick_map(
        Some(&fx.tick_maps().seam),
        make_manager(),
        make_state_view(),
        pool_id,
        0,
        10,
        0,
        Some(&rpc),
    )
    .expect_err("V4: a chain bit without a row must be rejected at intake");
    assert!(
        matches!(err, TickMapAssemblyError::InconsistentTickMap { .. }),
        "expected InconsistentTickMap, got {err:?}"
    );
}

#[test]
fn v4_tracked_consistent_snapshot_accepted() {
    let (fx, managed_pool_id, pool_id) = v4_db_with_pool();
    seed_v4_divergent(
        &fx.writer,
        managed_pool_id,
        &[(10, 1_000_000), (20, 2_000_000)],
    );
    let rpc = chain_word_rpc(
        (U256::from(1u64) << 1) | (U256::from(1u64) << 2),
        TickWordKey::V4 {
            state_view: make_state_view(),
            pool_id,
            tick_spacing: 10,
        },
    );
    let result = assemble_v4_tick_map(
        Some(&fx.tick_maps().seam),
        make_manager(),
        make_state_view(),
        pool_id,
        0,
        10,
        0,
        Some(&rpc),
    )
    .unwrap();
    let Some((ticks, coverage)) = result else {
        panic!("V4 consistent snapshot must return Some");
    };
    assert_eq!(coverage, PoolTickCoverage::Tracked);
    assert_eq!(ticks.len(), 2);
}

/// The async reconciliation transport shares the sync arm's guard and
/// verification contract: a Tracked seed reconciles against its async source,
/// a row/word disagreement surfaces through the caller's error conversion, and
/// a Sparse seed carries no complete-map claim so the source is never consulted.
#[tokio::test]
async fn async_reconcile_shares_the_sync_guard_and_verification_contract() {
    struct MapSource {
        words: HashMap<i64, U256>,
    }

    struct MustNotRead;

    #[async_trait::async_trait]
    impl TickWordReconcileSource for MapSource {
        type Error = TickMapAssemblyError;

        async fn fetch_word_bitmap(&self, word: i64) -> Result<U256, TickMapAssemblyError> {
            Ok(self.words.get(&word).copied().unwrap_or(U256::ZERO))
        }
    }

    let tick_info = |_tick: i32| TickInfo {
        liquidity_gross: U128::from(1_000u64),
        liquidity_net: 1_000i128,
        block: 0,
    };
    let seed = TickMapSeed {
        ticks: HashMap::from([(20, tick_info(20))]),
        coverage: PoolTickCoverage::Tracked,
        seed_block: 0,
        source_block: None,
        identity: TickMapPoolIdentity::V3(make_pool_addr()),
        source: TickMapSource::Db,
    };
    let consistent = MapSource {
        words: HashMap::from([(0, U256::from(1u64) << 2)]),
    };
    reconcile_tracked_seed_from_source(&seed, 10, &consistent)
        .await
        .expect("row and chain bitmap agree");

    let divergent = MapSource {
        words: HashMap::from([(0, U256::from(1u64) << 3)]),
    };
    let err = reconcile_tracked_seed_from_source(&seed, 10, &divergent)
        .await
        .expect_err("a chain bit with no row must disagree");
    assert!(
        matches!(err, TickMapAssemblyError::InconsistentTickMap { .. }),
        "got {err:?}"
    );

    #[async_trait::async_trait]
    #[expect(clippy::items_after_statements)]
    impl TickWordReconcileSource for MustNotRead {
        type Error = TickMapAssemblyError;
        async fn fetch_word_bitmap(&self, _word: i64) -> Result<U256, TickMapAssemblyError> {
            panic!("a Sparse seed carries no complete-map claim to reconcile");
        }
    }
    let sparse = TickMapSeed {
        coverage: PoolTickCoverage::Sparse,
        ..seed
    };
    reconcile_tracked_seed_from_source(&sparse, 10, &MustNotRead)
        .await
        .expect("Sparse seed is untouched");
}

#[test]
fn tracked_reconcile_refuses_chain_hit_without_bitmap_provenance() {
    let (fx, pool_id) = v3_db_with_pool();
    seed_v3_ticks(&fx.writer, pool_id, &[10]);
    let rpc = FakeChainRpc {
        hit: Some(FetchedTickWord::new(0, HashMap::new())),
        fail_rpc: false,
        expected_key: TickWordKey::V3 {
            address: make_pool_addr(),
            tick_spacing: 10,
        },
        expected_block: 0,
    };
    let err = assemble_v3_tick_map(
        Some(&fx.tick_maps().seam),
        make_pool_addr(),
        0,
        10,
        0,
        Some(&rpc),
    )
    .expect_err("a miss-path word with no bitmap provenance must refuse verification");
    assert!(
        matches!(
            err,
            TickMapAssemblyError::Chain(TickWordFetchError::InvalidReturn)
        ),
        "got {err:?}"
    );
}
