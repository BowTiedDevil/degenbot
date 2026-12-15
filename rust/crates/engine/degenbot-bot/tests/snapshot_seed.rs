//! Snapshot seed and held-cut map-admission regressions.
//!
//! Write-seeded cases live here (an integration test) rather than under
//! `src/`, so production source names no write-capable DB constructor
//! (ADR-070).

#![expect(clippy::unwrap_used, clippy::expect_used, clippy::print_stderr)]

use std::path::{Path, PathBuf};

use degenbot_bot::bot_core::Bot;
use degenbot_db::fixture::FixtureDb;
use degenbot_db::read::{ExchangeFamily, FamilyAnchor};
use degenbot_db::snapshot::TickMapDb;
use degenbot_db::HeldRead;
use degenbot_substrate::held_tick_maps::HeldTickMaps;
use degenbot_substrate::state_lock::LockSite;

const CHAIN: i64 = 8453;

fn scratch(tag: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "degenbot-bot-snapshot-seed-{}-{}-{}.db",
        tag,
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ))
}

fn v3() -> alloy::primitives::Address {
    "0x0000000000000000000000000000000000000010"
        .parse()
        .unwrap()
}

fn v4_manager() -> alloy::primitives::Address {
    "0x0000000000000000000000000000000000000020"
        .parse()
        .unwrap()
}

fn v4_hash() -> alloy::primitives::B256 {
    "0x3333333333333333333333333333333333333333333333333333333333333333"
        .parse()
        .unwrap()
}

fn hash(byte: &str) -> String {
    format!("0x{}", byte.repeat(32))
}

fn seed_database(database: &Path, mixed_pending: bool) {
    let (fixture, _state) = FixtureDb::open_for_writes(database).unwrap();
    let conn = fixture.lock();
    let v3_state = if mixed_pending { "discovered" } else { "ready" };
    let v3_block = if mixed_pending { 100 } else { 300 };
    conn.execute_batch(&format!(
        "PRAGMA foreign_keys=OFF;
         INSERT INTO erc20_tokens (id, chain, address, name, symbol, decimals) VALUES
           (1, 8453, '0x0000000000000000000000000000000000000001', 'T0', 'T0', 18),
           (2, 8453, '0x0000000000000000000000000000000000000002', 'T1', 'T1', 18);
         INSERT INTO exchanges (id, chain_id, name, active, last_update_block, factory) VALUES
           (1, 8453, 'uniswap_v3', 1, 9999, '0x00000000000000000000000000000000000000f1'),
           (2, 8453, 'uniswap_v4', 1, 8888, '0x00000000000000000000000000000000000000f2');
         INSERT INTO pools (id, address, chain, kind, token0_id, token1_id, exchange_id) VALUES
           (10, '0x0000000000000000000000000000000000000010', 8453, 'uniswap_v3', 1, 2, 1),
           (11, '0x0000000000000000000000000000000000000011', 8453, 'uniswap_v3', 1, 2, 1);
         INSERT INTO uniswap_v3_pools
           (pool_id, tick_spacing, liquidity_update_block, liquidity_update_log_index,
            fee_token0, fee_token1, fee_denominator) VALUES
           (10, 10, {v3_block}, 0, 500, 500, 1000000),
           (11, 10, 400, 0, 500, 500, 1000000);
         INSERT INTO liquidity_positions (id, pool_id, tick, liquidity_net, liquidity_gross) VALUES
           (1, 10, 10, '111', '111'),
           (2, 11, 20, '222', '222');
         INSERT INTO pool_managers (id, address, chain, kind, state_view, exchange_id) VALUES
           (1, '0x0000000000000000000000000000000000000020', 8453, 'uniswap_v4', NULL, 2);
         INSERT INTO managed_pools (id, kind, manager_id) VALUES (20, 'uniswap_v4', 1);
         INSERT INTO uniswap_v4_pools
           (managed_pool_id, pool_hash, hooks, currency0_id, currency1_id,
            fee_currency0, fee_currency1, fee_denominator, tick_spacing, liquidity_update_block)
           VALUES
           (20, '0x3333333333333333333333333333333333333333333333333333333333333333',
            '0x0000000000000000000000000000000000000000', 1, 2, 500, 500, 1000000, 10, 250);
         INSERT INTO managed_pool_liquidity_positions
           (id, managed_pool_id, tick, liquidity_net, liquidity_gross) VALUES
           (1, 20, 30, '333', '333');
         INSERT INTO pool_sync_cursors
           (subject_kind, subject_id, exchange_id, state, snapshot_block, snapshot_hash,
            synced_through_block, synced_through_hash) VALUES
           ('pool', 10, 1, '{v3_state}', {v3_block}, '{}', {v3_block}, '{}'),
           ('pool', 11, 1, 'ready', 400, '{}', 400, '{}'),
           ('managed_pool', 20, 2, 'ready', 250, '{}', 250, '{}');",
        hash("11"),
        hash("11"),
        hash("22"),
        hash("22"),
        hash("33"),
        hash("33"),
    ))
    .unwrap();
    drop(conn);
    drop(fixture);
}

#[test]
fn load_snapshot_from_db_derives_seed_from_per_pool_coverage() {
    let database = scratch("ready");
    let _ = std::fs::remove_file(&database);
    seed_database(&database, false);

    let (held, _state) = HeldRead::open(&database).unwrap();
    let seam = HeldTickMaps::new(held.acquire().expect("an open cut admits holders"));
    let bot = Bot::new(u64::try_from(CHAIN).unwrap());
    bot.load_snapshot_from_db(&seam, u64::try_from(CHAIN).unwrap())
        .unwrap();
    let state = bot.state_arc();
    let core = state.read_at(LockSite::Core);
    assert_eq!(
        core.snapshot_seed_block(),
        Some(250),
        "S = min(min V3 synced 300, min V4 synced 250), not legacy markers"
    );
    let typed_seed = held.snapshot_seed_block(CHAIN).unwrap();
    assert_eq!(typed_seed, Some(250));
    assert_eq!(
        held.family_anchor(CHAIN, ExchangeFamily::V3).unwrap(),
        FamilyAnchor::Proven(300)
    );
    assert_eq!(
        held.family_anchor(CHAIN, ExchangeFamily::V4).unwrap(),
        FamilyAnchor::Proven(250)
    );
    drop(core);
    drop(seam);
    drop(bot);
    held.close().unwrap();
    std::fs::remove_file(&database).unwrap();
}

#[test]
fn mixed_pending_and_ready_families_veto_seed_and_bypass_all_db_maps() {
    let database = scratch("mixed");
    let _ = std::fs::remove_file(&database);
    seed_database(&database, true);

    let (held, _state) = HeldRead::open(&database).unwrap();
    let seam = HeldTickMaps::new(held.acquire().expect("an open cut admits holders"));
    let v3_pool = v3();
    let manager = v4_manager();
    let pool_hash = v4_hash();

    assert_eq!(
        held.family_anchor(CHAIN, ExchangeFamily::V3).unwrap(),
        FamilyAnchor::Unproven,
        "the pending V3 family is non-empty but unproven"
    );
    assert_eq!(
        held.family_anchor(CHAIN, ExchangeFamily::V4).unwrap(),
        FamilyAnchor::Proven(250),
        "the V4 family itself is proven"
    );
    assert_eq!(
        held.snapshot_seed_block(CHAIN).unwrap(),
        None,
        "the unproven V3 family vetoes the V4 250 seed"
    );
    assert_eq!(seam.fetch_liquidity_map(v3_pool).unwrap(), None);
    assert_eq!(
        seam.fetch_liquidity_map_v4(manager, pool_hash).unwrap(),
        None,
        "when the snapshot is unproven every held DB map is bypassed, even a proven family's"
    );

    let raw = degenbot_db::connection::DegenbotDb::open(&database)
        .unwrap()
        .0;
    assert!(
        raw.fetch_liquidity_map(v3_pool).unwrap().is_some(),
        "the stale V3 DB map really exists; admission—not absence—is what blocks it"
    );
    assert!(
        raw.fetch_liquidity_map_v4(manager, pool_hash)
            .unwrap()
            .is_some(),
        "the V4 DB map also exists"
    );

    let bot = Bot::new(u64::try_from(CHAIN).unwrap());
    bot.load_snapshot_from_db(&seam, u64::try_from(CHAIN).unwrap())
        .unwrap();
    let state = bot.state_arc();
    let core = state.read_at(LockSite::Core);
    assert_eq!(
        core.snapshot_seed_block(),
        None,
        "no snapshot gap is skipped: S=None makes the resume a genuine chain cold start"
    );
    drop(core);

    assert_eq!(held.token_catalog(CHAIN).unwrap().len(), 2);
    drop(seam);
    drop(bot);
    held.close().unwrap();
    std::fs::remove_file(&database).unwrap();
}

#[test]
fn discovered_only_parity_snapshot_bypasses_maps_and_keeps_cut_readable() {
    let source = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../foundation/degenbot-db/tests/fixtures/parity.db");
    if !source.exists() {
        eprintln!("skipping: parity fixture not present");
        return;
    }
    let database = scratch("discovered");
    let _ = std::fs::remove_file(&database);
    std::fs::copy(&source, &database).unwrap();

    let (held, _state) = HeldRead::open(&database).unwrap();
    let seam = HeldTickMaps::new(held.acquire().expect("an open cut admits holders"));
    assert_eq!(
        held.family_anchor(CHAIN, ExchangeFamily::V3).unwrap(),
        FamilyAnchor::Unproven
    );
    assert_eq!(
        held.family_anchor(CHAIN, ExchangeFamily::V4).unwrap(),
        FamilyAnchor::Unproven
    );
    assert_eq!(held.snapshot_seed_block(CHAIN).unwrap(), None);

    let v3_pool: alloy::primitives::Address = "0x7b8c1d2E3f4a5b6c7d8E9f0A1b2C3D4E5f6A7b8c"
        .parse()
        .unwrap();
    let manager: alloy::primitives::Address = "0x498581fF718922c3f8e6A244956aF099B2652b2b"
        .parse()
        .unwrap();
    let pool_hash: alloy::primitives::B256 =
        "0x96d4b53a38337a5733179751781178a2613306063c511b78cd02684739288c0a"
            .parse()
            .unwrap();
    assert!(seam.fetch_liquidity_map(v3_pool).unwrap().is_none());
    assert!(seam
        .fetch_liquidity_map_v4(manager, pool_hash)
        .unwrap()
        .is_none());

    let raw = degenbot_db::connection::DegenbotDb::open(&database)
        .unwrap()
        .0;
    assert!(raw.fetch_liquidity_map(v3_pool).unwrap().is_some());
    assert!(raw
        .fetch_liquidity_map_v4(manager, pool_hash)
        .unwrap()
        .is_some());

    let bot = Bot::new(u64::try_from(CHAIN).unwrap());
    bot.load_snapshot_from_db(&seam, u64::try_from(CHAIN).unwrap())
        .unwrap();
    let state = bot.state_arc();
    let core = state.read_at(LockSite::Core);
    assert_eq!(core.snapshot_seed_block(), None);
    drop(core);

    assert!(
        !held.token_catalog(CHAIN).unwrap().is_empty(),
        "the retained cut still serves non-map reads after the load"
    );
    drop(seam);
    drop(bot);
    held.close().unwrap();
    std::fs::remove_file(&database).unwrap();
}

/// A pure-Rust adapter that implements only the legacy `Option` family door.
/// Its default [`TickMapDb::fetch_family_anchor`] must be conservative: a
/// `None` cannot be mistaken for an absent family.
struct LegacyOptionTickMaps {
    v3: Option<i64>,
    v4: Option<i64>,
}

impl TickMapDb for LegacyOptionTickMaps {
    fn fetch_liquidity_map(
        &self,
        _pool_address: alloy::primitives::Address,
    ) -> Result<Option<degenbot_db::snapshot::LiquidityMap>, degenbot_db::error::DbError> {
        Ok(None)
    }

    fn fetch_liquidity_map_v4(
        &self,
        _pool_manager: alloy::primitives::Address,
        _pool_id_hash: alloy::primitives::B256,
    ) -> Result<Option<degenbot_db::snapshot::LiquidityMap>, degenbot_db::error::DbError> {
        Ok(None)
    }

    fn fetch_newest_update_block(
        &self,
        _chain: i64,
        family: ExchangeFamily,
    ) -> Result<Option<i64>, degenbot_db::error::DbError> {
        Ok(match family {
            ExchangeFamily::V3 => self.v3,
            ExchangeFamily::V4 => self.v4,
        })
    }

    fn fetch_liquidity_update_block(
        &self,
        _pool_address: alloy::primitives::Address,
    ) -> Result<Option<i64>, degenbot_db::error::DbError> {
        Ok(None)
    }

    fn fetch_liquidity_update_block_v4(
        &self,
        _pool_manager: alloy::primitives::Address,
        _pool_id_hash: alloy::primitives::B256,
    ) -> Result<Option<i64>, degenbot_db::error::DbError> {
        Ok(None)
    }
}

/// An external adapter that states all three anchor states explicitly.
struct ExplicitAnchorTickMaps {
    v3: FamilyAnchor,
    v4: FamilyAnchor,
}

impl TickMapDb for ExplicitAnchorTickMaps {
    fn fetch_liquidity_map(
        &self,
        _pool_address: alloy::primitives::Address,
    ) -> Result<Option<degenbot_db::snapshot::LiquidityMap>, degenbot_db::error::DbError> {
        Ok(None)
    }

    fn fetch_liquidity_map_v4(
        &self,
        _pool_manager: alloy::primitives::Address,
        _pool_id_hash: alloy::primitives::B256,
    ) -> Result<Option<degenbot_db::snapshot::LiquidityMap>, degenbot_db::error::DbError> {
        Ok(None)
    }

    fn fetch_newest_update_block(
        &self,
        _chain: i64,
        family: ExchangeFamily,
    ) -> Result<Option<i64>, degenbot_db::error::DbError> {
        Ok(match family {
            ExchangeFamily::V3 => self.v3.proven_block(),
            ExchangeFamily::V4 => self.v4.proven_block(),
        })
    }

    fn fetch_family_anchor(
        &self,
        _chain: i64,
        family: ExchangeFamily,
    ) -> Result<FamilyAnchor, degenbot_db::error::DbError> {
        Ok(match family {
            ExchangeFamily::V3 => self.v3,
            ExchangeFamily::V4 => self.v4,
        })
    }

    fn fetch_liquidity_update_block(
        &self,
        _pool_address: alloy::primitives::Address,
    ) -> Result<Option<i64>, degenbot_db::error::DbError> {
        Ok(None)
    }

    fn fetch_liquidity_update_block_v4(
        &self,
        _pool_manager: alloy::primitives::Address,
        _pool_id_hash: alloy::primitives::B256,
    ) -> Result<Option<i64>, degenbot_db::error::DbError> {
        Ok(None)
    }
}

#[test]
fn external_tick_map_adapters_cannot_reuse_proven_seed_around_unproven_family() {
    let legacy = LegacyOptionTickMaps {
        v3: None,
        v4: Some(250),
    };
    let bot = Bot::new(1);
    bot.load_snapshot_from_db(&legacy, 1).unwrap();
    assert_eq!(
        bot.snapshot_seed_block(),
        None,
        "aggressive Option default must not treat V3 None as Empty and record V4 250"
    );

    let explicit = ExplicitAnchorTickMaps {
        v3: FamilyAnchor::Empty,
        v4: FamilyAnchor::Proven(250),
    };
    let bot = Bot::new(1);
    bot.load_snapshot_from_db(&explicit, 1).unwrap();
    assert_eq!(
        bot.snapshot_seed_block(),
        Some(250),
        "explicit Empty V3 + Proven V4 anchors correctly record 250"
    );

    let explicit = ExplicitAnchorTickMaps {
        v3: FamilyAnchor::Unproven,
        v4: FamilyAnchor::Proven(250),
    };
    let bot = Bot::new(1);
    bot.load_snapshot_from_db(&explicit, 1).unwrap();
    assert_eq!(
        bot.snapshot_seed_block(),
        None,
        "explicit Unproven V3 vetoes the proven V4 seed"
    );
}

fn duplicate_hash() -> alloy::primitives::B256 {
    "0x4444444444444444444444444444444444444444444444444444444444444444"
        .parse()
        .unwrap()
}

fn seed_duplicate_identities(database: &Path, proven_chain: i64, reverse: bool) {
    let (fixture, _state) = FixtureDb::open_for_writes(database).unwrap();
    let conn = fixture.lock();
    let chain_rows = |chain: i64,
                      v3_ex: i64,
                      v4_ex: i64,
                      pool_id: i64,
                      managed_id: i64,
                      manager_id: i64,
                      v3_gross: &str,
                      v4_gross: &str,
                      block: i64,
                      hash: &str|
     -> String {
        let state = if chain == proven_chain {
            "ready"
        } else {
            "discovered"
        };
        format!(
            "INSERT INTO exchanges (id, chain_id, name, active, last_update_block, factory) VALUES
               ({v3_ex}, {chain}, 'uniswap_v3', 1, {block}, '0x00000000000000000000000000000000000000f1'),
               ({v4_ex}, {chain}, 'uniswap_v4', 1, {block}, '0x00000000000000000000000000000000000000f2');
             INSERT INTO pools (id, address, chain, kind, token0_id, token1_id, exchange_id) VALUES
               ({pool_id}, '0x0000000000000000000000000000000000000010', {chain}, 'uniswap_v3', 1, 2, {v3_ex});
             INSERT INTO uniswap_v3_pools
               (pool_id, tick_spacing, liquidity_update_block, liquidity_update_log_index,
                fee_token0, fee_token1, fee_denominator)
               VALUES ({pool_id}, 10, {block}, 0, 500, 500, 1000000);
             INSERT INTO liquidity_positions
               (id, pool_id, tick, liquidity_net, liquidity_gross)
               VALUES ({pool_id}, {pool_id}, 10, '{v3_gross}', '{v3_gross}');
             INSERT INTO pool_managers (id, address, chain, kind, state_view, exchange_id) VALUES
               ({manager_id}, '0x0000000000000000000000000000000000000020', {chain}, 'uniswap_v4', NULL, {v4_ex});
             INSERT INTO managed_pools (id, kind, manager_id) VALUES
               ({managed_id}, 'uniswap_v4', {manager_id});
             INSERT INTO uniswap_v4_pools
               (managed_pool_id, pool_hash, hooks, currency0_id, currency1_id,
                fee_currency0, fee_currency1, fee_denominator, tick_spacing, liquidity_update_block)
               VALUES ({managed_id}, '0x4444444444444444444444444444444444444444444444444444444444444444',
                       '0x0000000000000000000000000000000000000000', 1, 2, 500, 500, 1000000, 10, {block});
             INSERT INTO managed_pool_liquidity_positions
               (id, managed_pool_id, tick, liquidity_net, liquidity_gross)
               VALUES ({managed_id}, {managed_id}, 10, '{v4_gross}', '{v4_gross}');
             INSERT INTO pool_sync_cursors
               (subject_kind, subject_id, exchange_id, state, snapshot_block, snapshot_hash,
                synced_through_block, synced_through_hash) VALUES
               ('pool', {pool_id}, {v3_ex}, '{state}', {block}, '{hash}', {block}, '{hash}'),
               ('managed_pool', {managed_id}, {v4_ex}, '{state}', {block}, '{hash}', {block}, '{hash}');
             "
        )
    };
    let one = chain_rows(
        1,
        1,
        2,
        10,
        30,
        1,
        "111",
        "333",
        100,
        "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    );
    let two = chain_rows(
        CHAIN,
        3,
        4,
        20,
        31,
        2,
        "222",
        "444",
        200,
        "0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
    );
    let mut sql = String::from(
        "PRAGMA foreign_keys=OFF;
         INSERT INTO erc20_tokens (id, chain, address, name, symbol, decimals) VALUES
           (1, 1, '0x0000000000000000000000000000000000000001', 'T0', 'T0', 18),
           (2, 1, '0x0000000000000000000000000000000000000002', 'T1', 'T1', 18);",
    );
    if reverse {
        sql.push_str(&two);
        sql.push_str(&one);
    } else {
        sql.push_str(&one);
        sql.push_str(&two);
    }
    conn.execute_batch(&sql).unwrap();
    drop(conn);
    drop(fixture);
}

#[test]
fn multi_chain_same_identity_keeps_bot_chain_admission_and_ticks() {
    for (proven_chain, reverse) in [(1_i64, false), (CHAIN, true)] {
        let database = scratch("multi");
        let _ = std::fs::remove_file(&database);
        seed_duplicate_identities(&database, proven_chain, reverse);

        let bot = Bot::new(u64::try_from(CHAIN).unwrap());
        let held = bot
            .load_snapshot_from_db_path(
                database.to_str().expect("utf8 scratch path"),
                u64::try_from(CHAIN).unwrap(),
            )
            .expect("snapshot open against duplicate identity database");
        let seam = HeldTickMaps::new(held.acquire().expect("cut admits holder"));

        if proven_chain == CHAIN {
            assert_eq!(bot.snapshot_seed_block(), Some(200));
            assert_eq!(
                held.family_anchor(CHAIN, ExchangeFamily::V3).unwrap(),
                FamilyAnchor::Proven(200)
            );
            let v3_map = seam
                .fetch_liquidity_map(v3())
                .unwrap()
                .expect("8453 V3 map");
            assert_eq!(
                v3_map
                    .tick_data
                    .get(&10)
                    .unwrap()
                    .liquidity_gross
                    .to::<u64>(),
                222,
                "bot chain returns its own V3 ticks, never chain 1's 111"
            );
            assert_eq!(seam.fetch_liquidity_update_block(v3()).unwrap(), Some(200));
            let v4_map = seam
                .fetch_liquidity_map_v4(v4_manager(), duplicate_hash())
                .unwrap()
                .expect("8453 V4 map");
            assert_eq!(
                v4_map
                    .tick_data
                    .get(&10)
                    .unwrap()
                    .liquidity_gross
                    .to::<u64>(),
                444,
                "bot chain returns its own V4 ticks, never chain 1's 333"
            );
            assert_eq!(
                seam.fetch_liquidity_update_block_v4(v4_manager(), duplicate_hash())
                    .unwrap(),
                Some(200)
            );
        } else {
            assert_eq!(bot.snapshot_seed_block(), None);
            assert_eq!(
                held.family_anchor(CHAIN, ExchangeFamily::V3).unwrap(),
                FamilyAnchor::Unproven
            );
            assert_eq!(
                seam.fetch_liquidity_map(v3()).unwrap(),
                None,
                "unproven bot chain bypasses the map despite proven chain 1"
            );
            assert_eq!(
                seam.fetch_liquidity_map_v4(v4_manager(), duplicate_hash())
                    .unwrap(),
                None
            );
            assert_eq!(seam.fetch_liquidity_update_block(v3()).unwrap(), None);
            assert_eq!(
                seam.fetch_liquidity_update_block_v4(v4_manager(), duplicate_hash())
                    .unwrap(),
                None
            );
        }

        drop(seam);
        drop(held);
        drop(bot);
        std::fs::remove_file(&database).unwrap();
    }
}
