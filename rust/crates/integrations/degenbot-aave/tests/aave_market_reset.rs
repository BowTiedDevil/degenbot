//! `aave reset`'s re-init half: a purged market must be observationally
//! identical to a freshly activated one, so the following update run enters the
//! same cold-boot path (the `ProxyCreated` bootstrap) an empty database takes.
//!
//! The equality is asserted on the committed dump of the market-scoped tables,
//! and the cold-boot entry is asserted by behaviour: over a completing replay
//! ledger the reset state runs the REAL cold boot — the bootstrap's
//! address-provider fetch + revision calls, then the chunk loop's fetch passes —
//! and lands a normal sync from the stamped cursor, while a warm market issues
//! none of the bootstrap's requests.
#![expect(clippy::unwrap_used)]

use degenbot_aave::updater::{ContinuousSyncError, ContinuousSyncReport, RunError};
use degenbot_aave::ETHEREUM_AAVE_V3_BOOTSTRAP_BLOCK;
use degenbot_db::aave_lifecycle::AaveActivationSeed;
use degenbot_db::fixture::FixtureDb;
use degenbot_db::sql_ledger::dump_tables_golden_json;
use degenbot_db::sync::StopReason;
use degenbot_db::DbError;
use degenbot_rpc::cassette::{
    entry_digest, entry_key, Cassette, CassetteEntry, CassetteProvenance, CassetteResponse,
    CassetteSpan,
};
use degenbot_rpc::cassette_replay::CassetteReplayTransport;
use rusqlite::params;

mod common;
#[path = "common/fixture_db.rs"]
mod fixture_db;
use common::forward::{self, ForwardRun};
use fixture_db::FixtureDatabase;

const CHAIN_ID: i64 = 1;

/// The fixture's own identity domain: the block hashes a tag read or a cursor
/// header synthesized outside the recorded logs are derived from.
const FIXTURE: &str = "aave_market_reset";
const MARKET_NAME: &str = "Aave Ethereum Market";
const POOL_ADDRESS_PROVIDER: &str = "0x2f39d218133AFaB8F2B819B1066c7E434Ad94E9e";
const GHO: &str = "0x40D16FC0246aD3160Ccc09B8D0D3A2cD28aE6C2f";
const POOL: &str = "0x87870Bca3F3fD6335C3F4ce8392D69350B4fA4E2";
const CONFIGURATOR: &str = "0x64b761D848206f447Fe2dd461b0c635Ec39EbB27";

/// The market-scoped tables the equality is asserted over. `erc20_tokens` is
/// deliberately excluded: it is chain-keyed, not market-keyed, so a purge
/// leaves the token rows other markets and pools share (the same posture
/// `aave activate` takes on a database that already carries them).
const MARKET_TABLES: &[&str] = &[
    "aave_gho_tokens",
    "aave_v3_asset_configs",
    "aave_v3_assets",
    "aave_v3_collateral_positions",
    "aave_v3_contracts",
    "aave_v3_debt_positions",
    "aave_v3_emode_categories",
    "aave_v3_markets",
    "aave_v3_user_collateral_configs",
    "aave_v3_users",
];

/// The production activation at the DB layer: the market row, the substrate the
/// activation seeds (`POOL_ADDRESS_PROVIDER`, the GHO token rows), and the
/// cold-boot cursor triple it states.
fn fresh_activated() -> (FixtureDatabase, i64) {
    let db = FixtureDatabase::create("fresh-activated.db");
    let market_id = {
        let conn = db.lock();
        FixtureDb::seed_market_activation_on_conn(
            &conn,
            &AaveActivationSeed {
                chain_id: CHAIN_ID,
                market_name: MARKET_NAME,
                pool_address_provider: POOL_ADDRESS_PROVIDER,
                gho_token_address: GHO,
                gho_name: Some("Gho Token"),
                gho_symbol: Some("GHO"),
                gho_decimals: Some(18),
                bootstrap_block: ETHEREUM_AAVE_V3_BOOTSTRAP_BLOCK,
            },
        )
        .unwrap()
    };
    (db, market_id)
}

/// The post-sync shape: the activation seed plus everything an update run
/// populates (the remaining contract rows, a reserve, a user, both position
/// kinds, an e-mode category, and the GHO discount columns).
fn populated() -> (FixtureDatabase, i64) {
    let (db, market_id) = fresh_activated();
    {
        let conn = db.lock();
        for (name, address) in [
            ("POOL", POOL),
            ("POOL_CONFIGURATOR", CONFIGURATOR),
            ("PRICE_ORACLE", "0x54586bE62E3c3580375aE3723C145253060Ca0C2"),
        ] {
            FixtureDb::apply_contract_inserted_if_absent_on_conn(
                &conn,
                market_id,
                name,
                address,
                Some(1),
            )
            .unwrap();
        }
        let underlying = FixtureDb::get_or_create_erc20_token_on_conn(
            &conn,
            CHAIN_ID,
            "0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48",
            None,
            None,
            None,
        )
        .unwrap();
        let a_token = FixtureDb::get_or_create_erc20_token_on_conn(
            &conn,
            CHAIN_ID,
            "0x98C23E9d8f34FEFb1B7BD6a91B7FF122F4e16F5c",
            None,
            None,
            None,
        )
        .unwrap();
        let v_token = FixtureDb::get_or_create_erc20_token_on_conn(
            &conn,
            CHAIN_ID,
            "0x72E95b8931767C79bA4EeE721354d6E99a61D004",
            None,
            None,
            None,
        )
        .unwrap();
        let asset_id = FixtureDb::apply_reserve_initialized_on_conn(
            &conn, market_id, underlying, a_token, 1, v_token, 1, None, None,
        )
        .unwrap();
        let user_id = {
            conn.execute(
                "INSERT INTO aave_v3_users \
                 (market_id, address, e_mode, gho_discount, stk_aave_balance, \
                  isolation_mode_collateral_asset_id, isolation_mode_debt) \
                 VALUES (?1, '0xuser', 0, 0, NULL, NULL, '0')",
                params![market_id],
            )
            .unwrap();
            conn.last_insert_rowid()
        };
        conn.execute(
            "INSERT INTO aave_v3_collateral_positions (user_id, asset_id, balance, last_index) \
             VALUES (?1, ?2, '10', '1')",
            params![user_id, asset_id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO aave_v3_debt_positions (user_id, asset_id, balance, last_index) \
             VALUES (?1, ?2, '5', '1')",
            params![user_id, asset_id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO aave_v3_emode_categories \
             (market_id, category_id, label, ltv, liquidation_threshold, liquidation_bonus) \
             VALUES (?1, 1, 'e', 1, 2, 3)",
            params![market_id],
        )
        .unwrap();
        // The GHO token's updater-populated columns.
        conn.execute(
            "UPDATE aave_gho_tokens SET v_token_id = ?1, \
             v_gho_discount_rate_strategy = '0x4c38EC4D1D2068540DfC11DFa4de41F733DDF812', \
             v_gho_discount_token = '0x4da27a545c0c5B758a6BA100e3a049001de870f5'",
            params![v_token],
        )
        .unwrap();
        // A cursor advanced by a prior sync.
        FixtureDb::set_market_last_update_block_on_conn(&conn, market_id, 26_130_445).unwrap();
    }
    (db, market_id)
}

/// The reset contract the CLI arm drives: the purge (rewinding the cursor to
/// the bootstrap block) and the activation completion in ONE transaction — what
/// [`AaveLifecycleWriter::reset`][degenbot_db::aave_lifecycle::AaveLifecycleWriter::reset]
/// composes.
fn reset_market(db: &FixtureDatabase, market_id: i64) {
    let mut guard = db.lock();
    let tx = guard.transaction().unwrap();
    FixtureDb::reset_aave_market_on_conn(&tx, market_id, ETHEREUM_AAVE_V3_BOOTSTRAP_BLOCK).unwrap();
    let id = FixtureDb::seed_market_activation_on_conn(
        &tx,
        &AaveActivationSeed {
            chain_id: CHAIN_ID,
            market_name: MARKET_NAME,
            pool_address_provider: POOL_ADDRESS_PROVIDER,
            gho_token_address: GHO,
            gho_name: None,
            gho_symbol: None,
            gho_decimals: None,
            bootstrap_block: ETHEREUM_AAVE_V3_BOOTSTRAP_BLOCK,
        },
    )
    .unwrap();
    tx.commit().unwrap();
    assert_eq!(id, market_id, "the completion reuses the purged market row");
}

fn dump(db: &FixtureDatabase) -> String {
    let conn = db.lock();
    dump_tables_golden_json(&conn, MARKET_TABLES).unwrap()
}

#[test]
fn a_reset_market_is_observationally_identical_to_a_freshly_activated_one() {
    let (populated_db, market_id) = populated();
    let populated_dump = dump(&populated_db);

    reset_market(&populated_db, market_id);

    let (fresh_db, fresh_id) = fresh_activated();
    assert_eq!(market_id, fresh_id);
    assert_ne!(
        populated_dump,
        dump(&populated_db),
        "the reset must actually change the market's state"
    );
    assert_eq!(
        dump(&populated_db),
        dump(&fresh_db),
        "a reset market must match a freshly activated one on every market-scoped table"
    );
}

#[test]
fn a_reset_market_keeps_the_cold_boot_precondition_and_no_populated_rows() {
    let (db, market_id) = populated();
    reset_market(&db, market_id);
    let conn = db.lock();

    // (b) the market row: present, active, cursor at the bootstrap block.
    let (active, stamp): (i64, Option<i64>) = conn
        .query_row(
            "SELECT active, last_update_block FROM aave_v3_markets WHERE id = ?1",
            params![market_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(active, 1, "the re-init re-activates the market");
    assert_eq!(
        stamp,
        Some(ETHEREUM_AAVE_V3_BOOTSTRAP_BLOCK),
        "the cursor sits at the bootstrap block the next update cold-boots from"
    );

    // (c) the POOL_ADDRESS_PROVIDER contract row (the bootstrap's fetch anchor).
    let ap_rows: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM aave_v3_contracts \
             WHERE market_id = ?1 AND name = 'POOL_ADDRESS_PROVIDER'",
            params![market_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(ap_rows, 1);

    // The populated rows the bootstrap re-resolves are gone.
    for name in ["POOL", "POOL_CONFIGURATOR"] {
        let rows: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM aave_v3_contracts WHERE market_id = ?1 AND name = ?2",
                params![market_id, name],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(rows, 0, "{name} is re-resolved by the cold boot");
    }

    // (d) no users / positions survive.
    for table in [
        "aave_v3_users",
        "aave_v3_collateral_positions",
        "aave_v3_debt_positions",
    ] {
        let rows: i64 = conn
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, 0, "{table} must be empty after a reset");
    }
}

// ── the completing cold-boot replay over the fixture window ──────────────

/// The six event topics `fetch_address_provider_logs` unions, in its order.
const ADDRESS_PROVIDER_TOPICS: [&str; 6] = [
    "0x9ef0e8c8e52743bb38b83b17d9429141d494b8041ca6d616a6c77cebae9cd8b7",
    "0x8932892569eba59c8382a089d9b732d1f49272878775235761a2a6b0309cd465",
    "0xc853974cfbf81487a14a23565917bee63f527853bcb5fa54f2ae1cdf8a38356d",
    "0x90affc163f1a2dfedcd36aa02ed992eeeba8100a4014f0b4cdc20ea265a66627",
    "0x56b5f80d8cac1479698aa7d01605fd6111e90b15fc4d2b377417f46034876cbd",
    "0x4a465a9bd819d9662563c1e11ae958f8109e437e7f4bf1c6ef0b9a7b3f35d478",
];

/// The bootstrap's `ProxyCreated` fetch window (mirrors the updater's
/// `BOOTSTRAP_WINDOW`).
const BOOTSTRAP_WINDOW: u64 = 2_000;

/// The reset cursor's next block and the fixture window's first block.
const FIXTURE_START_BLOCK: u64 = 16_291_071;
const POOL_PROXY_CREATED_BLOCK: u64 = 16_291_127;
const CONFIGURATOR_PROXY_CREATED_BLOCK: u64 = 16_291_130;
const INCENTIVES_PROXY_CREATED_BLOCK: u64 = 16_291_136;
const FIXTURE_END_BLOCK: u64 = INCENTIVES_PROXY_CREATED_BLOCK;

/// The POOL proxy's right-padded ASCII bytes32 id (the `ProxyCreated` topic 1).
const POOL_ID_TOPIC: &str = "0x504f4f4c00000000000000000000000000000000000000000000000000000000";
/// The `POOL_CONFIGURATOR` proxy's right-padded ASCII bytes32 id.
const CONFIGURATOR_ID_TOPIC: &str =
    "0x504f4f4c5f434f4e464947555241544f52000000000000000000000000000000";
const INCENTIVES_ID_TOPIC: &str =
    "0x703c2c8634bed68d98c029c18f310e7f7ec0e5d6342c590190b3cb8b3ba54532";

/// The `POOL_REVISION()` calldata (the no-arg selector `cast` signs).
const POOL_REVISION_CALLDATA: &str = "0x0148170e";
/// The `CONFIGURATOR_REVISION()` calldata.
const CONFIGURATOR_REVISION_CALLDATA: &str = "0x7af635a6";

/// The chain-verified implementation addresses the fixture's `ProxyCreated`
/// events name (the revision reads target them).
const POOL_IMPLEMENTATION: &str = "0x0c008e6479a83be6a6c49d95c2029a6064136688";
const CONFIGURATOR_IMPLEMENTATION: &str = "0x786dbff3f1292ae8f92ea68cf93c30b34b1ed04b";
const INCENTIVES_CONTROLLER: &str = "0x8164cc65827dcfe994ab23944cbc90e0aa80bfcb";
const INCENTIVES_IMPLEMENTATION: &str = "0xe7b67f44ea304dd7f6d215b13686637ff64cd2b2";

/// The five topic sets the chunk loop's fetch passes union over the fixture
/// window (the recorder's canonical sets; the empty scaled-token and stkAAVE
/// passes short-circuit before any request on this substrate).
const CONFIGURATOR_PASS_TOPICS: [&str; 5] = [
    "0x0acf8b4a3cace10779798a89a206a0ae73a71b63acdd3be2801d39c2ef7ab3cb",
    "0x3a0ca721fc364424566385a1aa271ed508cc2c0949c2272575fb3013a163a45f",
    "0x5bb69795b6a2ea222d73a5f8939c23471a1f85a99c7ca43c207f1b71f10c6264",
    "0x637febbda9275aea2e85c0ff690444c8d87eb2e8339bbede9715abcc89cb0995",
    "0x79409190108b26fcb0e4570f8e240f627bf18fd01a55f751010224d5bd486098",
];
const POOL_PASS_TOPICS: [&str; 11] = [
    "0x00058a56ea94653cdf4f152d227ace22d4c00ad99e2a43f58cb7d9e3feb295f2",
    "0x2b627736bca15cd5381dcf80b0bf11fd197d01a037c52b927a881a10fb73ba61",
    "0x2bccfb3fad376d59d7accf970515eb77b2f27b082c90ed0fb15583dd5a942699",
    "0x3115d1449a7b732c986cba18244e897a450f61e1bb8d589cd2e69e6c8924f9f7",
    "0x44c58d81365b66dd4b1a7f36c25aa97b8c71c361ee4937adc1a00000227db5dd",
    "0x804c9b842b2748a22bb64b345453a3de7ca54a6ca45ce00d415894979e22897a",
    "0xa534c8dbe71f871f9f3530e97a74601fea17b426cae02e1c5aee42c96c784051",
    "0xb3d084820fb1a9decffb176436bd02558d15fac9b0ddfed8c465bc7359d7dce0",
    "0xbfa21aa5d5f9a1f0120a95e7c0749f389863cbdbfff531aa7339077a5bc919de",
    "0xd728da875fc88944cbf17638bcbe4af0eedaef63becd1d1c57cc097eb4608d84",
    "0xe413a321e8681d831f4dbccbca790d2952b56f977908e45be37335533e005286",
];
const ORACLE_PASS_TOPIC: &str =
    "0x22c5b7b2d8561d39f7f210b6b326a1aa69f15311163082308ac4877db6339dc1";
const DISCOUNT_PASS_TOPICS: [&str; 2] = [
    "0x194bd59f47b230edccccc2be58b92dde3a5dadd835751a621af59006928bccef",
    "0x6b489e1dbfbe36f55c511c098bcc9d92fec7f04f74ceb75018697ab68f7d3529",
];

/// The address-provider log filter the bootstrap issues: the seeded
/// `POOL_ADDRESS_PROVIDER` row supplies the address, the whole bootstrap window
/// is the range, and the six topic unions ride one nested topic position.
fn bootstrap_filter(from_block: u64, boot_end: u64) -> serde_json::Value {
    serde_json::json!({
        "address": POOL_ADDRESS_PROVIDER.to_lowercase(),
        "fromBlock": from_block.to_string(),
        "toBlock": boot_end.to_string(),
        "topics": [ADDRESS_PROVIDER_TOPICS.to_vec()],
    })
}

/// The wire form of one `ProxyCreated` log (the recorder's canonical field
/// shape: decimal quantities, verbatim hex, boolean `removed`).
fn proxy_created_log(
    id: &str,
    proxy: &str,
    implementation: &str,
    block_number: u64,
    log_index: u64,
) -> serde_json::Value {
    let word = |addr: &str| format!("0x000000000000000000000000{}", &addr["0x".len()..]);
    serde_json::json!({
        "address": POOL_ADDRESS_PROVIDER.to_lowercase(),
        "blockHash": synthetic_block_hash(block_number),
        "blockNumber": block_number.to_string(),
        "blockTimestamp": "0",
        "data": "0x",
        "logIndex": log_index.to_string(),
        "removed": false,
        "topics": [
            "0x4a465a9bd819d9662563c1e11ae958f8109e437e7f4bf1c6ef0b9a7b3f35d478",
            id,
            word(proxy),
            word(implementation),
        ],
        "transactionHash": format!("0x{block_number:064x}"),
        "transactionIndex": "0",
    })
}

/// The synthetic captures' block identity: one hash per height, each naming the
/// previous height as its parent, so the exact-position evidence a projection
/// journals is coherent (a block hash names one block, ADR-105 D1).
fn synthetic_block_hash(number: u64) -> String {
    format!("0x{number:064x}")
}

/// The run's terminal evidence — the header of the block a window closes on.
fn terminal_header(terminal: u64) -> serde_json::Value {
    serde_json::json!({
        "number": terminal.to_string(),
        "hash": synthetic_block_hash(terminal),
        "parentHash": synthetic_block_hash(terminal.saturating_sub(1)),
    })
}

/// A completing replay ledger over the fixture window: everything the REAL
/// cold boot asks from the reset state. The bootstrap's address-provider fetch
/// answers the three `ProxyCreated` events; the revision reads answer the
/// chain-verified revisions; the chunk loop's fetch passes answer empty (the
/// window carries no operation events), so the chunk commits with the two
/// contract inserts and stamps the cursor at the window end.
#[expect(clippy::too_many_lines)]
fn completing_sync_cassette() -> Cassette {
    let from_block = FIXTURE_START_BLOCK;
    let boot_end = from_block + BOOTSTRAP_WINDOW;
    let span = CassetteSpan {
        from_block,
        to_block: FIXTURE_END_BLOCK,
    };
    let mut entries = std::collections::BTreeMap::new();
    let mut add = |method: &str, params: serde_json::Value, result: serde_json::Value| {
        let response = CassetteResponse::Success { result };
        entries.insert(
            entry_key(method, &params),
            CassetteEntry {
                digest: entry_digest(&response),
                response,
            },
        );
    };
    // The bootstrap's ProxyCreated fetch over the whole bootstrap window.
    add(
        "eth_getLogs",
        serde_json::Value::Array(vec![bootstrap_filter(from_block, boot_end)]),
        serde_json::json!([
            proxy_created_log(
                POOL_ID_TOPIC,
                POOL,
                POOL_IMPLEMENTATION,
                POOL_PROXY_CREATED_BLOCK,
                0
            ),
            proxy_created_log(
                CONFIGURATOR_ID_TOPIC,
                CONFIGURATOR,
                CONFIGURATOR_IMPLEMENTATION,
                CONFIGURATOR_PROXY_CREATED_BLOCK,
                1
            ),
            proxy_created_log(
                INCENTIVES_ID_TOPIC,
                INCENTIVES_CONTROLLER,
                INCENTIVES_IMPLEMENTATION,
                INCENTIVES_PROXY_CREATED_BLOCK,
                2
            ),
        ]),
    );

    // Every height the run anchors a chunk on owes a header: the cold-boot chunk's
    // FIRST block and its terminal, plus the bootstrap's `ProxyCreated` heights,
    // whose revision reads resolve to an exact anchor before the read (ADR-105 D3).
    // One coherent identity per height keeps the fence's parent continuity true.
    for number in FIXTURE_START_BLOCK..=FIXTURE_END_BLOCK {
        add(
            "eth_getBlockByNumber",
            serde_json::json!([format!("0x{number:x}"), false]),
            terminal_header(number),
        );
    }

    // The revision reads the two proxy ids resolve through, hash-pinned at the
    // exact anchor of the block that created the proxy.
    let revision = |add: &mut dyn FnMut(&str, serde_json::Value, serde_json::Value),
                    selector: &str,
                    target: &str,
                    block_number: u64,
                    value: u64| {
        add(
            "eth_call",
            serde_json::json!([
                {"data": selector, "to": target.to_lowercase()},
                {
                    "blockHash": synthetic_block_hash(block_number),
                    "requireCanonical": true,
                }
            ]),
            serde_json::json!(format!("0x{:064x}", value)),
        );
    };
    revision(
        &mut add,
        POOL_REVISION_CALLDATA,
        POOL_IMPLEMENTATION,
        POOL_PROXY_CREATED_BLOCK,
        11,
    );
    revision(
        &mut add,
        CONFIGURATOR_REVISION_CALLDATA,
        CONFIGURATOR_IMPLEMENTATION,
        CONFIGURATOR_PROXY_CREATED_BLOCK,
        8,
    );

    // The chunk loop's fetch passes over the full fixture window. The
    // address-provider pass re-serves the same two ProxyCreated events (the
    // idempotent re-encounter the bootstrap's apply is built for).
    let chunk_filter = |address: Option<&str>, topics: serde_json::Value| {
        let mut filter = serde_json::Map::new();
        if let Some(address) = address {
            filter.insert("address".to_string(), serde_json::json!(address));
        }
        filter.insert(
            "fromBlock".to_string(),
            serde_json::json!(from_block.to_string()),
        );
        filter.insert(
            "toBlock".to_string(),
            serde_json::json!(FIXTURE_END_BLOCK.to_string()),
        );
        filter.insert("topics".to_string(), topics);
        serde_json::Value::Object(filter)
    };
    add(
        "eth_getLogs",
        serde_json::Value::Array(vec![chunk_filter(
            Some(&POOL_ADDRESS_PROVIDER.to_lowercase()),
            serde_json::json!([ADDRESS_PROVIDER_TOPICS.to_vec()]),
        )]),
        serde_json::json!([
            proxy_created_log(
                POOL_ID_TOPIC,
                POOL,
                POOL_IMPLEMENTATION,
                POOL_PROXY_CREATED_BLOCK,
                0
            ),
            proxy_created_log(
                CONFIGURATOR_ID_TOPIC,
                CONFIGURATOR,
                CONFIGURATOR_IMPLEMENTATION,
                CONFIGURATOR_PROXY_CREATED_BLOCK,
                1
            ),
            proxy_created_log(
                INCENTIVES_ID_TOPIC,
                INCENTIVES_CONTROLLER,
                INCENTIVES_IMPLEMENTATION,
                INCENTIVES_PROXY_CREATED_BLOCK,
                2
            ),
        ]),
    );
    add(
        "eth_getLogs",
        serde_json::Value::Array(vec![chunk_filter(
            Some(&CONFIGURATOR.to_lowercase()),
            serde_json::json!([CONFIGURATOR_PASS_TOPICS.to_vec()]),
        )]),
        serde_json::json!([]),
    );
    add(
        "eth_getLogs",
        serde_json::Value::Array(vec![chunk_filter(
            Some(&POOL.to_lowercase()),
            serde_json::json!([POOL_PASS_TOPICS.to_vec()]),
        )]),
        serde_json::json!([]),
    );
    // The oracle pass runs chain-wide (no PRICE_ORACLE row survives the reset;
    // the discovery fetch omits the address and flattens the single topic).
    add(
        "eth_getLogs",
        serde_json::Value::Array(vec![chunk_filter(
            None,
            serde_json::json!([ORACLE_PASS_TOPIC]),
        )]),
        serde_json::json!([]),
    );
    add(
        "eth_getLogs",
        serde_json::Value::Array(vec![chunk_filter(
            None,
            serde_json::json!([DISCOUNT_PASS_TOPICS.to_vec()]),
        )]),
        serde_json::json!([]),
    );

    // The run's terminal anchor: resolved before anything is fetched.
    add(
        "eth_chainId",
        serde_json::Value::Null,
        serde_json::json!("0x1"),
    );
    add(
        "eth_getBlockByNumber",
        serde_json::json!([format!("0x{:x}", FIXTURE_END_BLOCK), false]),
        terminal_header(FIXTURE_END_BLOCK),
    );

    let evidence = common::candidate_evidence_entries(&entries, terminal_header);
    entries.extend(evidence);

    Cassette {
        schema: degenbot_rpc::cassette::CASSETTE_SCHEMA_V1.to_string(),
        chain_id: 1,
        provenance: CassetteProvenance {
            source: "test".to_string(),
            recorded_at: "1970-01-01T00:00:00Z".to_string(),
            span,
        },
        entries,
    }
}

/// A one-entry ledger carrying exactly the bootstrap's address-provider
/// `eth_getLogs`, keyed through the cassette's own canonical key. Its recorded
/// answer is empty, so the bootstrap resolves nothing and reports its failure —
/// the observable that a reset market re-entered the cold boot.
fn bootstrap_only_cassette(terminal: u64) -> Cassette {
    let from_block = FIXTURE_START_BLOCK;
    let boot_end = from_block + BOOTSTRAP_WINDOW;
    let span = CassetteSpan {
        from_block,
        to_block: terminal,
    };
    let params = serde_json::Value::Array(vec![bootstrap_filter(from_block, boot_end)]);
    let key = entry_key("eth_getLogs", &params);
    let response = CassetteResponse::Success {
        result: serde_json::json!([]),
    };
    let mut entries = std::collections::BTreeMap::new();
    entries.insert(
        key,
        CassetteEntry {
            digest: entry_digest(&response),
            response,
        },
    );
    // The run resolves its terminal anchor before anything else, so the ledger
    // carries that evidence even when the capture is deliberately incomplete.
    let anchors = [
        (
            "eth_chainId",
            serde_json::Value::Null,
            serde_json::json!("0x1"),
        ),
        (
            "eth_getBlockByNumber",
            serde_json::json!([format!("0x{terminal:x}"), false]),
            terminal_header(terminal),
        ),
    ];
    for (method, params, result) in anchors {
        let response = CassetteResponse::Success { result };
        entries.insert(
            entry_key(method, &params),
            CassetteEntry {
                digest: entry_digest(&response),
                response,
            },
        );
    }
    Cassette {
        schema: degenbot_rpc::cassette::CASSETTE_SCHEMA_V1.to_string(),
        chain_id: 1,
        provenance: CassetteProvenance {
            source: "test".to_string(),
            recorded_at: "1970-01-01T00:00:00Z".to_string(),
            span,
        },
        entries,
    }
}

fn run_once(
    db: &FixtureDatabase,
    transport: &CassetteReplayTransport,
    to_block: u64,
) -> (Result<ContinuousSyncReport, ContinuousSyncError>, u64, u64) {
    let result = ForwardRun::to(CHAIN_ID, 1, to_block, BOOTSTRAP_WINDOW + 1)
        .with_max_chunks(1)
        .run(db, transport.as_alloy_provider().provider_arc());
    let snapshot = transport.served_snapshot();
    (result, snapshot.requests, snapshot.served)
}

#[test]
fn a_reset_market_syncs_normally_over_the_fixture_window() {
    let (db, market_id) = populated();
    reset_market(&db, market_id);
    let cassette =
        forward::with_target_ceiling(&completing_sync_cassette(), FIXTURE_END_BLOCK, FIXTURE);
    let transport = CassetteReplayTransport::new(cassette);
    let (result, requests, served) = run_once(&db, &transport, FIXTURE_END_BLOCK);
    assert!(result.is_ok(), "the cold boot must complete: {result:?}");
    let report = result.unwrap();
    assert_eq!(report.chunks_committed, 1);
    assert_eq!(
        report.total_events_applied, 2,
        "the two ProxyCreated inserts"
    );
    assert_eq!(report.to_block, Some(FIXTURE_END_BLOCK));

    // The run's whole request set is served: the ledger IS the cold-boot
    // request surface a reset state issues (the replay drift gate). Two
    // bootstrap-window fetch passes (bootstrap + chunk), the revision call per
    // proxy id per dispatch phase (the bootstrap's memo and the chunk's), the
    // three empty passes + the chain-wide oracle pass, and the candidate
    // acquisition the bootstrap window's own logs force (the candidate block
    // header, and one complete receipt per candidate transaction), plus the two
    // exact-anchor header reads the bootstrap's `ProxyCreated` revision reads now
    // resolve first (ADR-105 D3: the revision is read at that block's hash, so the
    // block's identity is a request), and the forward driver's own resolution (the
    // run-scoped chain binding, the authoritative latest/finalized ceiling pair, and
    // one exact header per chunk boundary).
    assert_eq!(requests, 25);
    assert_eq!(served, 25);
    forward::assert_forward_evidence(
        &db,
        db.path(),
        market_id,
        FIXTURE_END_BLOCK,
        StopReason::TargetComplete,
        forward::CursorOrigin::Forward,
    );

    let conn = db.lock();
    let stamp: Option<i64> = conn
        .query_row(
            "SELECT last_update_block FROM aave_v3_markets WHERE id = ?1",
            params![market_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        stamp,
        Some(i64::try_from(FIXTURE_END_BLOCK).unwrap()),
        "the sync commits and advances the cursor normally"
    );
    let (pool_rev, cfg_rev): (Option<i64>, Option<i64>) = conn
        .query_row(
            "SELECT MAX(CASE WHEN name = 'POOL' THEN revision END), \
                    MAX(CASE WHEN name = 'POOL_CONFIGURATOR' THEN revision END) \
             FROM aave_v3_contracts WHERE market_id = ?1",
            params![market_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(pool_rev, Some(11));
    assert_eq!(cfg_rev, Some(8));
    let users: i64 = conn
        .query_row("SELECT COUNT(*) FROM aave_v3_users", [], |r| r.get(0))
        .unwrap();
    assert_eq!(users, 0, "the empty window carries no users");
}

/// The bootstrap's rows as stored: `(name, address, revision)` per row.
fn contract_rows(db: &FixtureDatabase) -> Vec<(String, String, Option<i64>)> {
    let conn = db.lock();
    let mut statement = conn
        .prepare("SELECT name, address, revision FROM aave_v3_contracts ORDER BY name, address")
        .unwrap();
    let rows = statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap();
    rows.collect::<Result<Vec<_>, _>>().unwrap()
}

/// The cold boot's interning is one idempotent window: the two resolved proxies
/// land once, and the chunk loop's own re-encounter of the same
/// `ProxyCreated` events interns nothing further.
#[test]
fn a_cold_boot_interns_the_bootstrap_roles_exactly_once() {
    let (db, market_id) = fresh_activated();
    let cassette =
        forward::with_target_ceiling(&completing_sync_cassette(), FIXTURE_END_BLOCK, FIXTURE);
    let transport = CassetteReplayTransport::new(cassette);
    let (result, requests, served) = run_once(&db, &transport, FIXTURE_END_BLOCK);
    assert!(result.is_ok(), "the cold boot must complete: {result:?}");
    let _report = result.unwrap();

    assert_eq!(
        contract_rows(&db),
        vec![
            ("POOL".to_string(), POOL.to_string(), Some(11)),
            (
                "POOL_ADDRESS_PROVIDER".to_string(),
                POOL_ADDRESS_PROVIDER.to_string(),
                None
            ),
            (
                "POOL_CONFIGURATOR".to_string(),
                CONFIGURATOR.to_string(),
                Some(8)
            ),
        ],
        "each proxy role is interned once, with the revision its own ProxyCreated \
         resolution read; the chunk's re-encounter adds no row"
    );
    forward::assert_forward_evidence(
        &db,
        db.path(),
        market_id,
        FIXTURE_END_BLOCK,
        StopReason::TargetComplete,
        forward::CursorOrigin::Forward,
    );
    assert_eq!(
        (requests, served),
        (25, 25),
        "the bootstrap's write boundary added no chain read: the surface is the one the \
         reset cold boot issues"
    );
}

/// A cold boot whose window resolves no proxy reports the miss and interns
/// nothing: the bootstrap's rows are all-or-none, and its failure keeps the
/// cursor where the activation stamped it.
#[test]
fn a_cold_boot_that_resolves_no_proxy_reports_the_miss_and_interns_nothing() {
    let (db, market_id) = fresh_activated();
    let cassette = forward::with_target_ceiling(
        &bootstrap_only_cassette(FIXTURE_END_BLOCK),
        FIXTURE_END_BLOCK,
        FIXTURE,
    );
    let transport = CassetteReplayTransport::new(cassette);
    let (result, _requests, _served) = run_once(&db, &transport, FIXTURE_END_BLOCK);

    assert!(
        matches!(
            &result,
            Err(ContinuousSyncError::Run {
                error: RunError::BootstrapFailed(id),
                ..
            }) if *id == market_id
        ),
        "an unresolvable bootstrap window reports its miss, got {result:?}"
    );
    assert_eq!(
        contract_rows(&db),
        vec![(
            "POOL_ADDRESS_PROVIDER".to_string(),
            POOL_ADDRESS_PROVIDER.to_string(),
            None
        )],
        "nothing resolved, so nothing is interned — not even a partial bootstrap"
    );
    let conn = db.lock();
    let stamp: Option<i64> = conn
        .query_row(
            "SELECT last_update_block FROM aave_v3_markets WHERE id = ?1",
            params![market_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        stamp,
        Some(ETHEREUM_AAVE_V3_BOOTSTRAP_BLOCK),
        "a refused bootstrap never advances the cursor"
    );
}

#[test]
fn a_warm_market_skips_the_bootstrap_and_reaches_the_chunk_fetch() {
    // The control: with the pool/configurator rows present the bootstrap is a
    // no-op, so the run proceeds to the chunk fetch instead of stopping at the
    // address-provider pass.
    // The cursor still sits where a prior sync left it (the populated seed's
    // stamp), so the run starts one block past it rather than at the
    // activation block the reset test uses.
    let (db, market_id) = populated();
    let terminal = 26_130_446;
    let cassette = bootstrap_only_cassette(terminal);
    let cassette = forward::with_cursor_header(&cassette, FIXTURE, terminal - 1);
    let cassette = forward::with_target_ceiling(&cassette, terminal, FIXTURE);
    forward::point_market_forward(&db, market_id, &cassette, terminal - 1);
    let before = contract_rows(&db);
    let transport = CassetteReplayTransport::new(cassette);
    let (result, requests, served) = run_once(&db, &transport, terminal);
    assert!(
        !matches!(
            result,
            Err(ContinuousSyncError::Run {
                error: RunError::BootstrapFailed(_),
                ..
            })
        ),
        "a warm market's bootstrap is a no-op, so the run reaches the chunk fetch \
         instead of reporting the bootstrap failed; got {result:?}"
    );
    assert_eq!(
        served, 7,
        "the cursor claim's chain binding and header proof, the authoritative ceiling pair, \
         and the chunk's own first-block and terminal anchors are served: the ledger's \
         single getLogs entry is the bootstrap filter, which a warm market never issues"
    );
    assert!(
        requests >= 1,
        "the warm market still issues the chunk's log fetch"
    );
    assert_eq!(
        contract_rows(&db),
        before,
        "a warm market's bootstrap interns nothing: it returns before the window, so no \
         role is re-resolved and no row is written"
    );
}

#[test]
fn purging_an_unknown_market_is_a_typed_db_failure() {
    let (db, _market_id) = populated();
    let mut guard = db.lock();
    let tx = guard.transaction().unwrap();
    let err = FixtureDb::purge_aave_market_on_conn(&tx, 999).unwrap_err();
    assert!(matches!(err, DbError::MissingRow(_)), "got {err:?}");
}
