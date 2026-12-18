//! The typed Aave market and account aggregates against real `SQLite`: parity
//! with the raw doors, the market-constrained account lookup, the empty and
//! missing semantics, and one frozen cut under a concurrent writer.

#![expect(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::sync::Arc;

use tempfile::TempDir;

use crate::aave::AaveUserRecord;
use crate::connection::DegenbotDb;
use crate::error::DbError;
use crate::maintenance::MaintenanceGuard;
use crate::read_session::{AavePositionReader, Observation, ReadError, ScopeError};
use crate::sync::identity::{ProjectionFamily, ProjectionId};

const NOW_MS: i64 = 1_000_000;
const CHAIN: i64 = 8453;
const MARKET: i64 = 1;
const OTHER_MARKET: i64 = 2;
const CURSOR: i64 = 500;
const USER_ONE: &str = "0xA000000000000000000000000000000000000001";
const USER_TWO: &str = "0xA000000000000000000000000000000000000002";
const USER_NO_DEBT: &str = "0xA000000000000000000000000000000000000003";
const USER_OTHER_MARKET: &str = "0xA000000000000000000000000000000000000004";
const POOL_ONE: &str = "0x0000000000000000000000000000000000000B01";
const POOL_TWO: &str = "0x0000000000000000000000000000000000000B02";
const UNSERVED_POOL: &str = "0x0000000000000000000000000000000000000B03";

fn write_database(dir: &Path) -> PathBuf {
    let path = dir.join("degenbot.db");
    crate::ops::create_new_database(&path).unwrap();
    path
}

fn seed(database: &Path, sql: &str) {
    let (db, _state) = DegenbotDb::open_for_writes(database).unwrap();
    let conn = db.lock();
    conn.execute_batch("PRAGMA foreign_keys=OFF;").unwrap();
    conn.execute_batch(sql).unwrap();
}

fn read_only(path: &Path) -> DegenbotDb {
    DegenbotDb::open(path).map(|(db, _state)| db).unwrap()
}

fn observation(head: i64) -> Observation {
    Observation::at(NOW_MS, head)
}

fn market_scope(database: &Path, market_id: i64) -> ProjectionId {
    ProjectionId::aave_market(database, market_id).unwrap()
}

/// Two markets: the first carries a debt-bearing user, a user whose only
/// collateral makes it debt-free, an isolation-mode user, a price oracle, and
/// two assets; the second carries one user and one asset of its own, so a
/// user id from that market is reachable only under that market's scope.
const SEEDED_MARKETS: &str = "
    INSERT INTO erc20_tokens (id, chain, address, name, symbol, decimals) VALUES
        (1, 8453, '0xF000000000000000000000000000000000000001', 'Wrapped Ether', 'WETH', 18),
        (2, 8453, '0xF000000000000000000000000000000000000002', 'Aave WETH', 'aWETH', 18),
        (3, 8453, '0xF000000000000000000000000000000000000003', 'Debt WETH', 'dWETH', 18),
        (4, 8453, '0xF000000000000000000000000000000000000004', 'USD Coin', 'USDC', 6),
        (5, 8453, '0xF000000000000000000000000000000000000005', 'Aave USDC', 'aUSDC', 6),
        (6, 8453, '0xF000000000000000000000000000000000000006', 'Debt USDC', 'dUSDC', 6);
    INSERT INTO aave_v3_markets (id, chain_id, name, active, last_update_block) VALUES
        (1, 8453, 'aave_v3_base', 1, 12345678),
        (2, 8453, 'aave_v3_base_two', 1, 12345678);
    INSERT INTO aave_v3_contracts (id, market_id, name, address, revision) VALUES
        (1, 1, 'PRICE_ORACLE', '0x0000000000000000000000000000000000000A01', 1),
        (2, 1, 'POOL', '0x0000000000000000000000000000000000000B01', 1),
        (3, 2, 'PRICE_ORACLE', '0x0000000000000000000000000000000000000A02', 1);
    INSERT INTO aave_v3_emode_categories
        (id, market_id, category_id, label, ltv, liquidation_threshold, liquidation_bonus) VALUES
        (1, 1, 1, 'ETH', 9300, 9500, 200);
    INSERT INTO aave_v3_assets
        (id, market_id, underlying_asset_id, a_token_id, a_token_revision, v_token_id,
         v_token_revision, e_mode_category_id, last_update_block, liquidity_index,
         liquidity_rate, borrow_index, borrow_rate) VALUES
        (1, 1, 1, 2, 1, 3, 1, 1, 12345678, '1000000000000000000000001000', '0',
         '1000000000000000000000002000', '0'),
        (2, 1, 4, 5, 1, 6, 1, NULL, 12345678, '1000000000000000000000003000', '0',
         '1000000000000000000000004000', '0'),
        (3, 2, 4, 5, 1, 6, 1, NULL, 12345678, '1000000000000000000000000000', '0',
         '1000000000000000000000000000', '0');
    INSERT INTO aave_v3_asset_configs
        (id, asset_id, ltv, liquidation_threshold, liquidation_bonus, e_mode_category_id,
         borrowing_enabled, stable_borrowing_enabled, flash_loan_enabled, isolation_mode,
         borrowable_in_isolation, debt_ceiling) VALUES
        (1, 1, 8000, 8250, 500, 1, 1, 0, 1, 0, 0, NULL),
        (2, 2, 7800, 8000, 500, NULL, 1, 0, 1, 0, 0, NULL),
        (3, 3, 7500, 7700, 500, NULL, 1, 0, 1, 1, 1, '1180591620717411303424');
    INSERT INTO aave_v3_users
        (id, market_id, address, e_mode, gho_discount, isolation_mode_collateral_asset_id,
         isolation_mode_debt) VALUES
        (1, 1, '0xA000000000000000000000000000000000000001', 0, 0, NULL, '0'),
        (2, 1, '0xA000000000000000000000000000000000000002', 0, 0, 3, '1180591620717411303424'),
        (3, 1, '0xA000000000000000000000000000000000000003', 0, 0, NULL, '0'),
        (4, 2, '0xA000000000000000000000000000000000000004', 0, 0, NULL, '0');
    INSERT INTO aave_v3_collateral_positions (id, user_id, asset_id, balance, last_index) VALUES
        (1, 1, 1, '1180591620717411303424', '1000000000000000000000001000'),
        (2, 2, 3, '2361183241434822606848', '1000000000000000000000000000'),
        (3, 3, 2, '1000', '1000000000000000000000003000'),
        (4, 4, 3, '999', '1000000000000000000000000000');
    INSERT INTO aave_v3_debt_positions (id, user_id, asset_id, balance, last_index) VALUES
        (1, 1, 2, '1000', '1000000000000000000000004000'),
        (2, 2, 3, '2000', '1000000000000000000000000000'),
        (3, 4, 3, '3000', '1000000000000000000000000000');
    INSERT INTO aave_v3_user_collateral_configs (id, user_id, asset_id, enabled) VALUES
        (1, 1, 1, 1),
        (2, 1, 2, 0),
        (3, 2, 3, 1),
        (4, 4, 3, 1);
";

fn seeded(dir: &Path) -> (PathBuf, DegenbotDb) {
    let database = write_database(dir);
    seed(&database, SEEDED_MARKETS);
    let db = read_only(&database);
    (database, db)
}

fn user_record(db: &DegenbotDb, market_id: i64, address: &str) -> AaveUserRecord {
    db.fetch_aave_user_record_by_address(market_id, address)
        .unwrap()
        .expect("the seeded market holds the account")
}

#[test]
fn market_snapshot_matches_the_raw_reads() {
    let dir = TempDir::new().unwrap();
    let (database, db) = seeded(dir.path());
    let scope = market_scope(&database, MARKET);

    let snapshot = db
        .observe_at(&scope, observation(CURSOR), NOW_MS, |session| {
            session.aave_market_snapshot(None)
        })
        .unwrap();

    assert_eq!(snapshot.market_id(), MARKET);
    assert_eq!(
        snapshot.users_with_debt(),
        db.fetch_aave_users_with_debt(MARKET, None)
            .unwrap()
            .as_slice(),
        "the aggregate population is the raw debt-bearing read"
    );
    assert_eq!(
        snapshot.oracle_address(),
        db.fetch_aave_oracle_address(MARKET).unwrap().as_deref(),
        "the aggregate oracle is the raw oracle read"
    );
    assert_eq!(
        snapshot.asset_addresses(),
        db.fetch_aave_asset_addresses(MARKET).unwrap().as_slice(),
        "the aggregate asset set is the raw asset read"
    );
    assert_eq!(
        snapshot
            .users_with_debt()
            .iter()
            .map(|user| user.id)
            .collect::<Vec<_>>(),
        vec![1, 2],
        "the debt-free user 3 is filtered out of the market population"
    );
    assert_eq!(
        snapshot.asset_addresses(),
        [
            "0xF000000000000000000000000000000000000001".to_string(),
            "0xF000000000000000000000000000000000000004".to_string(),
        ],
        "asset addresses are deduplicated by address and sorted"
    );
}

#[test]
fn market_snapshot_slices_the_limit_after_the_debt_filter() {
    let dir = TempDir::new().unwrap();
    let (database, db) = seeded(dir.path());
    let scope = market_scope(&database, MARKET);

    let limited = db
        .observe_at(&scope, observation(CURSOR), NOW_MS, |session| {
            session.aave_market_snapshot(Some(1))
        })
        .unwrap();
    let all = db
        .observe_at(&scope, observation(CURSOR), NOW_MS, |session| {
            session.aave_market_snapshot(None)
        })
        .unwrap();

    assert_eq!(limited.users_with_debt().len(), 1);
    assert_eq!(
        limited.users_with_debt()[0].id,
        all.users_with_debt()[0].id,
        "the limit slices the filtered population, not the table"
    );
    assert_eq!(
        limited.oracle_address(),
        all.oracle_address(),
        "the limit never truncates the market's oracle"
    );
    assert_eq!(limited.asset_addresses(), all.asset_addresses());
}

#[test]
fn account_snapshot_matches_the_raw_reads() {
    let dir = TempDir::new().unwrap();
    let (database, db) = seeded(dir.path());
    let scope = market_scope(&database, MARKET);
    let raw = read_only(&database);

    for (user_id, address) in [(1_i64, USER_ONE), (2, USER_TWO), (3, USER_NO_DEBT)] {
        let account = db
            .observe_at(&scope, observation(CURSOR), NOW_MS, |session| {
                session.aave_account(user_id)
            })
            .unwrap()
            .expect("the seeded market holds the account");

        assert_eq!(
            account.user(),
            &user_record(&raw, MARKET, address),
            "the account row is the raw user read, ceiling join included"
        );
        assert_eq!(
            account.collateral_positions(),
            raw.fetch_aave_collateral_positions(user_id)
                .unwrap()
                .as_slice()
        );
        assert_eq!(
            account.debt_positions(),
            raw.fetch_aave_debt_positions(user_id).unwrap().as_slice()
        );
        assert_eq!(
            account.collateral_config(),
            &raw.fetch_aave_collateral_config_map(user_id).unwrap()
        );
    }
}

#[test]
fn an_account_from_another_market_is_not_this_market_s_account() {
    let dir = TempDir::new().unwrap();
    let (database, db) = seeded(dir.path());
    let scope = market_scope(&database, MARKET);
    let own_scope = market_scope(&database, OTHER_MARKET);

    let cross = db
        .observe_at(&scope, observation(CURSOR), NOW_MS, |session| {
            session.aave_account(4)
        })
        .unwrap();
    assert_eq!(
        cross, None,
        "a user id from another market is not this market's account"
    );

    let own = db
        .observe_at(&own_scope, observation(CURSOR), NOW_MS, |session| {
            session.aave_account(4)
        })
        .unwrap()
        .expect("the second market holds its own user");
    assert_eq!(own.user().id, 4);
    assert_eq!(own.user().address, USER_OTHER_MARKET);
    assert_eq!(own.user().market_id, OTHER_MARKET);
    assert_eq!(
        own.collateral_config(),
        &db.fetch_aave_collateral_config_map(4).unwrap(),
        "the account's rows are its own market's rows"
    );
}

#[test]
fn a_missing_user_reads_as_none() {
    let dir = TempDir::new().unwrap();
    let (database, db) = seeded(dir.path());
    let scope = market_scope(&database, MARKET);

    let missing = db
        .observe_at(&scope, observation(CURSOR), NOW_MS, |session| {
            session.aave_account(999_999)
        })
        .unwrap();

    assert_eq!(missing, None);
}

#[test]
fn an_unseeded_market_reads_as_empty_rather_than_refusing() {
    let dir = TempDir::new().unwrap();
    let (database, db) = seeded(dir.path());
    let scope = market_scope(&database, 999);

    db.observe_at(&scope, observation(CURSOR), NOW_MS, |session| {
        let snapshot = session.aave_market_snapshot(None)?;
        assert_eq!(snapshot.users_with_debt(), []);
        assert_eq!(snapshot.asset_addresses().len(), 0);
        assert_eq!(snapshot.oracle_address(), None);
        assert_eq!(
            session.aave_account(1)?,
            None,
            "an absent market holds no account, even one another market holds"
        );
        Ok(())
    })
    .unwrap();
}

#[test]
fn a_session_sees_one_cut_across_a_concurrent_writer_commit() {
    let dir = TempDir::new().unwrap();
    let (database, db) = seeded(dir.path());
    let scope = market_scope(&database, MARKET);
    let independent = read_only(&database);

    let (frozen, repeated) = db
        .observe_at(&scope, observation(CURSOR), NOW_MS, |session| {
            let frozen = (
                session.aave_market_snapshot(None)?,
                session.aave_account(1)?,
            );
            seed(
                &database,
                "INSERT INTO aave_v3_users
                     (id, market_id, address, e_mode, gho_discount,
                      isolation_mode_collateral_asset_id, isolation_mode_debt) VALUES
                     (7, 1, '0xA000000000000000000000000000000000000007', 0, 0, NULL, '0');
                 INSERT INTO aave_v3_debt_positions (id, user_id, asset_id, balance, last_index)
                     VALUES (7, 7, 2, '42', '1000000000000000000000004000');
                 UPDATE aave_v3_contracts
                     SET address = '0x0000000000000000000000000000000000000A09'
                     WHERE market_id = 1 AND name = 'PRICE_ORACLE';
                 UPDATE aave_v3_user_collateral_configs SET enabled = 1
                     WHERE user_id = 1 AND asset_id = 2;",
            );
            let repeated = (
                session.aave_market_snapshot(None)?,
                session.aave_account(1)?,
            );
            Ok((frozen, repeated))
        })
        .unwrap();

    assert_eq!(
        frozen, repeated,
        "every aggregate read is one snapshot for the session's lifetime"
    );

    let live_market = db
        .observe_at(&scope, observation(CURSOR), NOW_MS, |session| {
            session.aave_market_snapshot(None)
        })
        .unwrap();
    let live_account = db
        .observe_at(&scope, observation(CURSOR), NOW_MS, |session| {
            session.aave_account(1)
        })
        .unwrap()
        .unwrap();
    assert_eq!(
        live_market.users_with_debt().len(),
        3,
        "a fresh session sees the writer's committed user"
    );
    assert_eq!(
        live_market.oracle_address(),
        Some("0x0000000000000000000000000000000000000A09"),
        "a fresh session sees the writer's committed oracle"
    );
    assert_eq!(
        frozen.1.as_ref().unwrap().collateral_config().get(&2),
        Some(&false),
        "the frozen account read keeps the configuration it began with"
    );
    assert_eq!(
        live_account.collateral_config().get(&2),
        Some(&true),
        "a fresh account read sees the writer's committed configuration write"
    );
    assert_eq!(
        independent
            .fetch_aave_users_with_debt(MARKET, None)
            .unwrap()
            .len(),
        3,
        "the commit itself landed"
    );
}

#[test]
fn both_aave_doors_refuse_a_non_market_scope() {
    let dir = TempDir::new().unwrap();
    let (database, db) = seeded(dir.path());
    let pool_scope = ProjectionId::pool_exchange(&database, CHAIN, 1).unwrap();

    let error = db
        .observe_at(&pool_scope, observation(CURSOR), NOW_MS, |session| {
            session.aave_market_snapshot(None)
        })
        .unwrap_err();
    assert!(
        matches!(
            error,
            ReadError::Scope(ScopeError::NotAnAaveMarket {
                family: ProjectionFamily::PoolExchange { .. }
            })
        ),
        "a pool-exchange scope is not an Aave market, got {error:?}"
    );

    let error = db
        .observe_at(&pool_scope, observation(CURSOR), NOW_MS, |session| {
            session.aave_account(1)
        })
        .unwrap_err();
    assert!(
        matches!(
            error,
            ReadError::Scope(ScopeError::NotAnAaveMarket {
                family: ProjectionFamily::PoolExchange { .. }
            })
        ),
        "the account door refuses the same scope, got {error:?}"
    );
}

#[test]
fn the_position_reader_answers_the_market_and_the_account_from_one_cut() {
    let dir = TempDir::new().unwrap();
    let (database, db) = seeded(dir.path());
    let db = Arc::new(db);
    let reader = AavePositionReader::new(Arc::clone(&db));

    let (frozen, repeated) = reader
        .read(CHAIN, POOL_ONE, |position| {
            let market = position
                .market()
                .expect("the seeded market serves its pool");
            assert_eq!(market.id, MARKET);
            assert_eq!(market.chain_id, CHAIN);
            assert_eq!(market.last_update_block, Some(12_345_678));
            let frozen = position.account(USER_ONE)?;
            seed(
                &database,
                "UPDATE aave_v3_users SET e_mode = 2 WHERE id = 1;
                 UPDATE aave_v3_user_collateral_configs SET enabled = 1
                     WHERE user_id = 1 AND asset_id = 2;",
            );
            let repeated = position.account(USER_ONE)?;
            Ok((frozen, repeated))
        })
        .unwrap();

    assert_eq!(
        frozen, repeated,
        "every account read re-enters the session's one cut"
    );
    assert!(
        db.try_lock().is_some(),
        "the door leaves no connection, transaction, or snapshot behind"
    );
    let frozen = frozen.expect("the seeded market holds the account");
    assert_eq!(
        frozen.user().e_mode,
        0,
        "the frozen read keeps the user row it began with"
    );
    assert_eq!(
        frozen.collateral_config().get(&2),
        Some(&false),
        "the frozen read keeps the configuration it began with"
    );

    let live = reader
        .read(CHAIN, POOL_ONE, |position| position.account(USER_ONE))
        .unwrap()
        .expect("the seeded market holds the account");
    assert_eq!(
        live.user().e_mode,
        2,
        "a fresh read sees the writer's committed user row"
    );
    assert_eq!(
        live.collateral_config().get(&2),
        Some(&true),
        "a fresh read sees the writer's committed configuration"
    );
    assert_eq!(
        live.user(),
        &db.fetch_aave_user_record_by_address(MARKET, USER_ONE)
            .unwrap()
            .unwrap(),
        "the account row is the raw user read, ceiling join included"
    );

    let market = reader
        .read(CHAIN, POOL_ONE, |position| Ok(position.market().cloned()))
        .unwrap()
        .expect("the seeded market serves its pool");
    assert_eq!(
        market,
        db.fetch_aave_market_by_pool_address(CHAIN, POOL_ONE)
            .unwrap()
            .unwrap(),
        "the market row is the raw by-pool-address read"
    );
}

#[test]
fn a_pool_no_active_market_serves_reads_as_no_market_and_no_account() {
    let dir = TempDir::new().unwrap();
    let (database, db) = seeded(dir.path());
    let reader = AavePositionReader::new(Arc::new(db));

    let unserved = reader
        .read(CHAIN, UNSERVED_POOL, |position| {
            assert!(
                position.market().is_none(),
                "no active market names that pool"
            );
            position.account(USER_ONE)
        })
        .unwrap();
    assert_eq!(
        unserved, None,
        "a market that is not there holds no account"
    );

    seed(
        &database,
        "UPDATE aave_v3_markets SET active = 0 WHERE id = 1;",
    );
    let deactivated = reader
        .read(CHAIN, POOL_ONE, |position| Ok(position.market().is_none()))
        .unwrap();
    assert!(deactivated, "a deactivated market is not served");

    let other_chain = reader
        .read(CHAIN + 1, POOL_ONE, |position| {
            Ok(position.market().is_none())
        })
        .unwrap();
    assert!(other_chain, "another chain's market is not this chain's");
}

#[test]
#[expect(clippy::redundant_closure_for_method_calls)]
fn an_unserved_pool_oracle_read_is_a_no_market_refusal() {
    let dir = TempDir::new().unwrap();
    let (_database, db) = seeded(dir.path());
    let reader = AavePositionReader::new(Arc::new(db));

    let error = reader
        .read(CHAIN, UNSERVED_POOL, |position| {
            assert!(position.market().is_none());
            position.oracle_address().map(|_| ())
        })
        .unwrap_err();
    assert!(
        matches!(error, ReadError::NoMarket),
        "an unserved pool's oracle read is not the same as an oracle-less market: {error:?}"
    );

    let oracle = reader
        .read(CHAIN, POOL_ONE, |position| position.oracle_address())
        .unwrap();
    assert_eq!(
        oracle.as_deref(),
        Some("0x0000000000000000000000000000000000000A01"),
        "a served market still answers its oracle"
    );
}

#[test]
fn exclusive_maintenance_refuses_a_file_backed_exploratory_position_read() {
    let dir = TempDir::new().unwrap();
    let (database, db) = seeded(dir.path());
    let reader = AavePositionReader::new(Arc::new(db));

    let maintenance = MaintenanceGuard::acquire(&database).unwrap();
    let mut ran = false;
    let refused = reader.read(CHAIN, POOL_ONE, |position| {
        ran = true;
        Ok(position.market().is_some())
    });
    assert!(
        matches!(
            &refused,
            Err(ReadError::Db(DbError::MaintenanceHeld { .. }))
        ),
        "a file-backed exploratory read is a maintenance participant, got {refused:?}"
    );
    assert!(!ran, "a refused read never runs its closure");
    drop(maintenance);

    reader
        .read(CHAIN, POOL_ONE, |position| {
            assert!(position.market().is_some());
            assert!(
                matches!(
                    MaintenanceGuard::acquire(&database),
                    Err(DbError::MaintenanceHeld { .. })
                ),
                "the read holds participation for its whole closure"
            );
            Ok(())
        })
        .unwrap();
    assert!(
        MaintenanceGuard::acquire(&database).is_ok(),
        "the participation hold is released with the read"
    );
}

#[test]
fn an_in_memory_exploratory_position_read_joins_no_maintenance_fence() {
    let (db, _state) = DegenbotDb::open_in_memory_for_writes().unwrap();
    {
        let conn = db.lock();
        conn.execute_batch("PRAGMA foreign_keys=OFF;").unwrap();
        conn.execute_batch(SEEDED_MARKETS).unwrap();
    }
    let reader = AavePositionReader::new(Arc::new(db));

    let account = reader
        .read(CHAIN, POOL_ONE, |position| {
            assert!(
                position.market().is_some(),
                "the in-memory market serves its pool"
            );
            position.account(USER_ONE)
        })
        .unwrap()
        .expect("the in-memory market holds the account");
    assert_eq!(account.user().id, 1);
}

#[test]
fn the_account_door_is_this_market_s_account() {
    let dir = TempDir::new().unwrap();
    let (database, db) = seeded(dir.path());
    seed(
        &database,
        "INSERT INTO aave_v3_contracts (id, market_id, name, address, revision) \
         VALUES (4, 2, 'POOL', '0x0000000000000000000000000000000000000B02', 1);",
    );
    let reader = AavePositionReader::new(Arc::new(db));

    let cross = reader
        .read(CHAIN, POOL_ONE, |position| {
            position.account(USER_OTHER_MARKET)
        })
        .unwrap();
    assert_eq!(
        cross, None,
        "another market's account is not this market's account"
    );

    let own = reader
        .read(CHAIN, POOL_TWO, |position| {
            position.account(USER_OTHER_MARKET)
        })
        .unwrap()
        .expect("the second market holds its own account");
    assert_eq!(own.user().id, 4);
    assert_eq!(own.user().market_id, OTHER_MARKET);
    assert_eq!(own.user().address, USER_OTHER_MARKET);
}
