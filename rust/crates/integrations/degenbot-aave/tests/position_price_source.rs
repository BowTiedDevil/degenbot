//! The position reader values a market against the price oracle that market
//! names.
//!
//! The oracle is *named in the database* — the market's `PRICE_ORACLE` contract
//! row — and the offline node below answers `getAssetPrice` at exactly that
//! address. A reader pointed anywhere else gets no answer at all, so a reading
//! with a health factor is itself the proof that the address came from the
//! market record.
//!
//! The mirror case is the one that matters for money: an asset the oracle does
//! not price refuses the read and names the asset. It never reaches a ratio
//! with the missing leg valued at nothing.

#![expect(clippy::expect_used, clippy::panic)]

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use alloy::primitives::{keccak256, Address, U256};
use degenbot_aave::{
    AavePositionObserver, AavePriceSource, OraclePriceSource, PriceSourceRefusal, WAD,
};
use degenbot_core::session_positions::{
    Freshness, HealthFactor, PositionIdentity, PositionObserver, PositionRefusal,
};
use degenbot_db::fixture::FixtureDb;
use degenbot_rpc::offline::{OfflineProvider, RecordedBlock};
use degenbot_rpc::provider::AlloyProvider;
use rusqlite::{params, Connection};

const CHAIN_ID: u64 = 1;

/// The block the seeded market's rows were applied at, and the block the
/// recorded node answers the oracle calls at.
const APPLIED_AT: u64 = 21_000_000;

const RECORDED_TIMESTAMP: u64 = 17_000_000_000;

/// The market's `POOL` contract — the address a position identity names.
const POOL: Address = Address::new([0x7b; 20]);

/// The account under test.
const ACCOUNT: Address = Address::new([0x8b; 20]);

/// The market's registered `PRICE_ORACLE` contract.
const ORACLE: Address = Address::new([0x54; 20]);

/// The supplied asset and the borrowed asset, in stored (`erc20_tokens`) form.
const COLLATERAL_ASSET: &str = "0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2";
const DEBT_ASSET: &str = "0x6b175474e89094c44da98b954eedeac495271d0f";

/// The oracle's answer for the priced asset: $1 in its 8-decimal base unit.
const UNIT_PRICE: u64 = 100_000_000;

fn asset(address: &str) -> Address {
    address.parse().expect("pinned asset address parses")
}

fn open_write_db(name: &str) -> (FixtureDb, PathBuf) {
    let path = std::env::temp_dir().join(format!(
        "degenbot-aave-price-source-{name}-{}.db",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    let (db, _state) = FixtureDb::open_for_writes(&path).expect("open a fresh Aave DB");
    (db, path)
}

/// `getAssetPrice(address)` calldata for `asset`, in the recorded-call key's
/// shape.
fn get_asset_price_calldata(asset: Address) -> String {
    let mut data = keccak256("getAssetPrice(address)").0[0..4].to_vec();
    data.extend_from_slice(&[0u8; 12]);
    data.extend_from_slice(asset.as_slice());
    format!("0x{}", alloy::hex::encode(data))
}

fn price_return(price: u64) -> String {
    alloy::hex::encode(U256::from(price).to_be_bytes::<32>())
}

/// A recorded node that prices `priced` at [`UNIT_PRICE`] and reverts on every
/// other asset it is asked about.
fn node_answering(priced: &[Address]) -> Arc<AlloyProvider> {
    let pairs: Vec<(Address, u64)> = priced
        .iter()
        .map(|address| (*address, UNIT_PRICE))
        .collect();
    node_answering_prices(&pairs)
}

/// A recorded node that answers each `(asset, price)` pair and reverts on every
/// other asset it is asked about.
fn node_answering_prices(priced: &[(Address, u64)]) -> Arc<AlloyProvider> {
    let to = ORACLE.to_checksum(None).to_lowercase();
    let mut calls: HashMap<String, Option<String>> = HashMap::new();
    for (address, price) in priced {
        calls.insert(
            format!("{to}:{}", get_asset_price_calldata(*address)),
            Some(price_return(*price)),
        );
    }
    let blocks = BTreeMap::from([(
        APPLIED_AT,
        RecordedBlock {
            timestamp: RECORDED_TIMESTAMP,
            calls,
            ..RecordedBlock::default()
        },
    )]);
    let recorded = serde_json::json!({ "chain_id": CHAIN_ID, "blocks": blocks }).to_string();
    Arc::new(
        OfflineProvider::from_json_str(&recorded)
            .expect("recorded chain data parses")
            .as_alloy_provider(),
    )
}

/// One market, its `POOL` contract row, its two assets, and an account
/// supplied with the first and owing the second.
fn seed_market(db: &FixtureDb) {
    let conn = db.lock();
    conn.execute(
        "INSERT INTO aave_v3_markets (id, chain_id, name, active, last_update_block) \
         VALUES (1, 1, 'Aave Ethereum Market', 1, ?1)",
        params![i64::try_from(APPLIED_AT).expect("the block fits an i64")],
    )
    .expect("seed the market");
    conn.execute(
        "INSERT INTO aave_v3_contracts (id, market_id, name, address, revision) \
         VALUES (1, 1, 'POOL', ?1, 1)",
        params![POOL.to_checksum(None)],
    )
    .expect("seed the pool contract");
    conn.execute(
        "INSERT INTO aave_v3_contracts (id, market_id, name, address, revision) \
         VALUES (2, 1, 'PRICE_ORACLE', ?1, 1)",
        params![ORACLE.to_checksum(None)],
    )
    .expect("seed the market's price oracle");
    seed_assets(&conn);
    seed_account(&conn);
}

fn seed_assets(conn: &Connection) {
    for (id, address) in [(1i64, COLLATERAL_ASSET), (2, DEBT_ASSET)] {
        conn.execute(
            "INSERT INTO erc20_tokens (id, chain, address) VALUES (?1, 1, ?2)",
            params![id, address],
        )
        .expect("seed the underlying token");
        conn.execute(
            "INSERT INTO aave_v3_assets \
             (id, market_id, underlying_asset_id, a_token_id, a_token_revision, \
              v_token_id, v_token_revision, liquidity_index, liquidity_rate, \
              borrow_index, borrow_rate) \
             VALUES (?1, 1, ?1, ?1, 1, ?1, 1, '1000000000000000000000000000', '0', \
                     '1000000000000000000000000000', '0')",
            params![id],
        )
        .expect("seed the asset");
        conn.execute(
            "INSERT INTO aave_v3_asset_configs (id, asset_id, ltv, liquidation_threshold, \
              liquidation_bonus, borrowing_enabled, stable_borrowing_enabled, \
              flash_loan_enabled, isolation_mode, borrowable_in_isolation) \
             VALUES (?1, ?1, 8000, 8500, 10500, 1, 1, 1, 0, 0)",
            params![id],
        )
        .expect("seed the asset config");
    }
}

fn seed_account(conn: &Connection) {
    conn.execute(
        "INSERT INTO aave_v3_users (id, market_id, address, e_mode, gho_discount, \
             isolation_mode_debt) VALUES (1, 1, ?1, 0, 0, '0')",
        params![ACCOUNT.to_checksum(None)],
    )
    .expect("seed the user");
    conn.execute(
        "INSERT INTO aave_v3_collateral_positions (id, user_id, asset_id, balance) \
         VALUES (1, 1, 1, '2000000000000000000')",
        [],
    )
    .expect("seed the collateral position");
    conn.execute(
        "INSERT INTO aave_v3_user_collateral_configs (id, user_id, asset_id, enabled) \
         VALUES (1, 1, 1, 1)",
        [],
    )
    .expect("seed the user collateral config");
    conn.execute(
        "INSERT INTO aave_v3_debt_positions (id, user_id, asset_id, balance) \
         VALUES (1, 1, 2, '1000000000000000000')",
        [],
    )
    .expect("seed the debt position");
}

fn identity() -> PositionIdentity {
    PositionIdentity::new(CHAIN_ID, POOL, ACCOUNT)
}

/// Two units of collateral at the unit price, shielded at 85%, against one unit
/// of debt: a health factor of exactly 1.7.
const EXPECTED_HEALTH_FACTOR: u64 = 1_700_000_000_000_000_000;

/// A priced market reads a health factor, and the oracle it is read from is the
/// one the market record names: the recorded node answers at
/// [`ORACLE`] and nowhere else.
#[test]
fn position_reader_prices_from_a_named_oracle_source() {
    let (db, path) = open_write_db("priced");
    seed_market(&db);
    let handle = db.into_handle();
    let prices: Arc<dyn AavePriceSource> = Arc::new(OraclePriceSource::new(node_answering(&[
        asset(COLLATERAL_ASSET),
        asset(DEBT_ASSET),
    ])));
    let observer = AavePositionObserver::with_price_source(Arc::clone(&handle), prices);

    let reading = observer
        .read_position(&identity(), &Freshness::Any)
        .expect("a priced market has a ratio to report");

    let HealthFactor::Ratio(ratio) = reading.health_factor() else {
        panic!(
            "a priced market reports a ratio, got {:?}",
            reading.health_factor()
        );
    };
    assert_eq!(
        ratio,
        U256::from(EXPECTED_HEALTH_FACTOR),
        "the reader values the position against the oracle the market names, exactly"
    );
    assert_eq!(reading.observed_block(), APPLIED_AT);
    assert!(!reading.health_factor().is_liquidatable());

    drop(observer);
    drop(handle);
    let _ = std::fs::remove_file(&path);
}

/// The acceptance for the reading's fixed point: the ratio it carries is the
/// analysis's integer quotient, and no decimal round-trip of a rendered float
/// could have produced it. This position's ratio is 17/30, whose `1e18` scale
/// has no exact `f64` image, so the float route lands 66 wei away — a reading
/// that re-derived its ratio from one would miss by exactly that.
#[test]
fn health_factor_is_not_a_re_derived_decimal() {
    let (db, path) = open_write_db("not-a-decimal");
    seed_market(&db);
    let handle = db.into_handle();
    let prices: Arc<dyn AavePriceSource> =
        Arc::new(OraclePriceSource::new(node_answering_prices(&[
            (asset(COLLATERAL_ASSET), 1),
            (asset(DEBT_ASSET), 3),
        ])));
    let observer = AavePositionObserver::with_price_source(Arc::clone(&handle), prices);

    let reading = observer
        .read_position(&identity(), &Freshness::Any)
        .expect("an oracle that prices both legs has a ratio to report");
    let HealthFactor::Ratio(ratio) = reading.health_factor() else {
        panic!(
            "a priced market reports a ratio, got {:?}",
            reading.health_factor()
        );
    };

    let exact =
        U256::from(2u64) * U256::from(8_500u64) * WAD / (U256::from(3u64) * U256::from(10_000u64));
    assert_eq!(
        ratio, exact,
        "the reading carries the analysis's integer quotient"
    );

    #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let via_decimal = U256::from((17.0f64 / 30.0f64 * 1e18).round() as u128);
    assert_ne!(
        ratio, via_decimal,
        "a reading that rounded its ratio through the rendered float would report {via_decimal} \
         instead of the position's {ratio}"
    );

    drop(observer);
    drop(handle);
    let _ = std::fs::remove_file(&path);
}

/// The oracle prices the collateral and reverts on the borrowed asset: the read
/// refuses and names that asset, instead of reporting a ratio in which the debt
/// leg is worth nothing.
#[test]
fn an_unpriced_asset_refuses_and_is_named() {
    let (db, path) = open_write_db("unpriced");
    seed_market(&db);
    let handle = db.into_handle();
    let prices: Arc<dyn AavePriceSource> =
        Arc::new(OraclePriceSource::new(node_answering(&[asset(
            COLLATERAL_ASSET,
        )])));
    let observer = AavePositionObserver::with_price_source(Arc::clone(&handle), prices);

    let refusal = observer
        .read_position(&identity(), &Freshness::Any)
        .expect_err("an unpriced debt leg leaves no ratio to report");

    let PositionRefusal::UnreadablePosition { reason, .. } = &refusal else {
        panic!("an unpriced asset refuses as unreadable, got {refusal:?}");
    };
    assert!(
        reason.contains("no oracle price for"),
        "the refusal says what is missing, got {reason}"
    );
    assert!(
        reason.to_lowercase().contains(DEBT_ASSET),
        "the refusal names the asset the oracle would not price, got {reason}"
    );
    assert!(
        !refusal.is_retryable(),
        "an oracle that does not price an asset is not a transient fault"
    );

    drop(observer);
    drop(handle);
    let _ = std::fs::remove_file(&path);
}

/// The acceptance for the oracle pairing: a `PriceOracleUpdated` committing
/// between the position cut and the price fetch cannot choose the oracle the
/// position is valued against. The source is handed the address its cut read —
/// the recorded node answers only for that one — while the update it commits
/// mid-fetch is the oracle the NEXT read will see.
#[test]
fn a_racing_price_oracle_update_cannot_pair_a_new_oracle_with_an_old_position() {
    let (db, path) = open_write_db("racing-oracle");
    seed_market(&db);
    let handle = db.into_handle();
    let racing = Arc::new(RacingOracleUpdate {
        inner: OraclePriceSource::new(node_answering(&[
            asset(COLLATERAL_ASSET),
            asset(DEBT_ASSET),
        ])),
        path: path.clone(),
        oracle_after: SUPERSEDING_ORACLE,
        handed: Mutex::new(None),
    });
    let prices: Arc<dyn AavePriceSource> = Arc::clone(&racing) as Arc<dyn AavePriceSource>;
    let observer = AavePositionObserver::with_price_source(Arc::clone(&handle), prices);

    let reading = observer
        .read_position(&identity(), &Freshness::Any)
        .expect("the reading prices against the oracle its own cut saw");

    let cut_oracle = ORACLE.to_checksum(None);
    assert_eq!(
        racing
            .handed
            .lock()
            .expect("the record is unpoisoned")
            .as_deref(),
        Some(cut_oracle.as_str()),
        "the source is handed the market's oracle as the cut resolved it, not the one committed \
         after it"
    );
    let HealthFactor::Ratio(ratio) = reading.health_factor() else {
        panic!(
            "a priced market reports a ratio, got {:?}",
            reading.health_factor()
        );
    };
    assert_eq!(ratio, U256::from(EXPECTED_HEALTH_FACTOR));

    drop(observer);
    drop(handle);
    let _ = std::fs::remove_file(&path);
}

/// The oracle a `PriceOracleUpdated` registers after the cut: an address the
/// recorded node answers nothing for, so a valuation that took it up would
/// refuse where one that kept the cut's oracle prices.
const SUPERSEDING_ORACLE: Address = Address::new([0x55; 20]);

/// A price source that commits a `PriceOracleUpdated` between the position cut
/// and the price fetch, then prices through the address it was handed — the
/// interleaving an updater's own chunk produces.
struct RacingOracleUpdate {
    inner: OraclePriceSource,
    path: PathBuf,
    oracle_after: Address,
    handed: Mutex<Option<String>>,
}

impl AavePriceSource for RacingOracleUpdate {
    fn prices(
        &self,
        oracle_address: &str,
        assets: &[String],
        block: u64,
    ) -> Result<HashMap<String, U256>, PriceSourceRefusal> {
        *self.handed.lock().expect("the record is unpoisoned") = Some(oracle_address.to_string());
        let (writer, _state) =
            FixtureDb::open_for_writes(&self.path).expect("the racing writer opens a connection");
        writer
            .lock()
            .execute(
                "UPDATE aave_v3_contracts SET address = ?1 \
                 WHERE market_id = 1 AND name = 'PRICE_ORACLE'",
                [self.oracle_after.to_checksum(None)],
            )
            .expect("the PriceOracleUpdated commit lands");
        self.inner.prices(oracle_address, assets, block)
    }
}

/// A market that registers no oracle cannot price anything, and says so rather
/// than reaching for a default.
#[test]
fn a_market_with_no_named_oracle_refuses() {
    let (db, path) = open_write_db("no-oracle");
    {
        let conn = db.lock();
        conn.execute(
            "INSERT INTO aave_v3_markets (id, chain_id, name, active, last_update_block) \
             VALUES (1, 1, 'Aave Ethereum Market', 1, ?1)",
            params![i64::try_from(APPLIED_AT).expect("the block fits an i64")],
        )
        .expect("seed the market");
        conn.execute(
            "INSERT INTO aave_v3_contracts (id, market_id, name, address, revision) \
             VALUES (1, 1, 'POOL', ?1, 1)",
            params![POOL.to_checksum(None)],
        )
        .expect("seed the pool contract");
        seed_assets(&conn);
        seed_account(&conn);
    }
    let handle = db.into_handle();
    let prices: Arc<dyn AavePriceSource> =
        Arc::new(OraclePriceSource::new(node_answering(&[asset(
            COLLATERAL_ASSET,
        )])));
    let observer = AavePositionObserver::with_price_source(Arc::clone(&handle), prices);

    let refusal = observer
        .read_position(&identity(), &Freshness::Any)
        .expect_err("an oracle-less market cannot be valued");
    let PositionRefusal::UnreadablePosition { reason, .. } = &refusal else {
        panic!("an oracle-less market refuses as unreadable, got {refusal:?}");
    };
    assert!(
        reason.contains("names no price oracle"),
        "the refusal names the missing oracle, got {reason}"
    );

    drop(observer);
    drop(handle);
    let _ = std::fs::remove_file(&path);
}
