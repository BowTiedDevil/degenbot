//! The projection equivalence suite: the committed old-pipeline goldens drive the
//! forward-only backfill (ADR-105 D7, D8; ADR-111 D1-D4).
//!
//! Each captured fixture is driven through the supported forward entry
//! ([`run_aave_sync`]) and must land what the retired journaled
//! pipeline landed, fact for fact:
//!
//! - **the canonical delta stream** — every reduced delta, encoded, byte for
//!   byte, at the fixture's commit geometry;
//! - **the natural-key oracle** — per-table row counts and content digests over
//!   the relational families, keyed by natural identity so no surrogate row id
//!   reaches either the content or the ordering;
//! - **the forward evidence** — the numeric/hash/`Forward` cursor triple plus the
//!   run registry's terminal record, with the journaled pipeline's tables empty.
//!
//! The fixtures are the two real config/update cassettes, the real GHO
//! first-mint cassette, and the explicitly synthetic two-refresh fixture (its
//! block hashes are generated and its ledger is built in code; only the two
//! block heights and the two transaction hashes are real). The goldens are
//! unchanged from the old pipeline: the drop of the journal, the checkpoint, and
//! the global anchors changes no chain-derived fact.

#![expect(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use alloy::primitives::{keccak256, I256};
use degenbot_aave::updater::{
    run_aave_sync, AaveChunkProgress, AaveSyncSpec, CanonicalDelta, ContinuousSyncError,
    ContinuousSyncReport, DeltaEffect, PollPolicy, ProgressSink, RunError, VerifyPolicy,
};
use degenbot_core::canonical_head::{ChainAnchor, LogRef};
use degenbot_db::fixture::FixtureDb;
use degenbot_db::sql_ledger::restore_aave_seed_json;
use degenbot_db::sync::{
    CursorOrigin, Lifecycle, ProjectionId, RunRecord, RunRegistry, StopReason, StoppingPolicy,
    TerminalDisposition,
};
use degenbot_db::{
    digest_encoded_rows, encode_field, AaveUpdaterDb, DbError, TableDigest,
    NATURAL_KEY_SERIALIZATION,
};
use degenbot_rpc::block_target::DEFAULT_REORG_HORIZON;
use degenbot_rpc::cassette::{
    entry_digest, entry_key, read_artifact, verify_cassette_bytes, Cassette, CassetteEntry,
    CassetteResponse,
};
use degenbot_rpc::cassette_replay::CassetteReplayTransport;
use degenbot_rpc::replay_surface::{
    ReplayCapture, ReplaySurface, AAVE_CONFIG_CAPTURE, AAVE_UPDATE_CAPTURE,
};
use serde_json::{json, Value};
use tempfile::TempDir;

mod common;

const CHAIN_ID: i64 = 1;
const MARKET_ID: i64 = 1;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../..")
}

/// The four named fixtures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fixture {
    /// The real update-era cassette (`aave_update_chunk_26130440-26130445`).
    Update,
    /// The real config-era cassette (`aave_config_chunk_19091050-19091059`).
    Config,
    /// The real GHO first-mint cassette (`aave_gho_first_mint_17699253`).
    FirstMint,
    /// The explicitly synthetic two-refresh fixture.
    Synthetic,
}

impl Fixture {
    const ALL: [Self; 4] = [Self::Update, Self::Config, Self::FirstMint, Self::Synthetic];

    const fn id(self) -> &'static str {
        match self {
            Self::Update => "aave_update_chunk_26130440-26130445",
            Self::Config => "aave_config_chunk_19091050-19091059",
            Self::FirstMint => "aave_gho_first_mint_17699253",
            Self::Synthetic => "aave_discount_refresh_synthetic",
        }
    }

    /// The captured span (`from`, `to`) the fixture drives.
    const fn span(self) -> (u64, u64) {
        match self {
            Self::Update => (26_130_440, 26_130_445),
            Self::Config => (19_091_050, 19_091_059),
            Self::FirstMint => (17_699_253, 17_699_253),
            Self::Synthetic => (17_699_253, 17_701_049),
        }
    }

    /// The fixture's substrate, seeded exactly as the capture's recorder built
    /// it. Each path gets its own file: the paths must not share a market.
    fn prepare(self, dir: &Path, name: &str) -> (FixtureDb, PathBuf) {
        let path = dir.join(format!("{name}.db"));
        let db = match self {
            Self::Update => seed_real_market(&path, self.span().0, UPDATE_RESERVES),
            Self::Config => seed_real_market(&path, self.span().0, CONFIG_RESERVES),
            Self::FirstMint => seed_first_mint(&path),
            Self::Synthetic => seed_synthetic(&path),
        };
        (db, path)
    }

    /// The fixture's replay ledger.
    fn cassette(self) -> Cassette {
        match self {
            Self::Update => committed_cassette(AAVE_UPDATE_CAPTURE),
            Self::Config => committed_cassette(AAVE_CONFIG_CAPTURE),
            Self::FirstMint => committed_cassette("aave_gho_first_mint_17699253"),
            Self::Synthetic => synthetic_cassette(),
        }
    }
}

// ── the real cassettes' substrate ─────────────────────────────────────────

/// The Aave V3 Ethereum bootstrap block (`activate_aave_market`'s fresh-seed
/// stamp; both real config/update captures were seeded with it).
const AAVE_BOOTSTRAP_BLOCK: i64 = 16_291_070;

const POOL_ADDRESS_PROVIDER: &str = "0x2f39d218133AFaB8F2B819B1066c7E434Ad94E9e";
const POOL: &str = "0x87870Bca3F3fD6335C3F4ce8392D69350B4fA4E2";
const POOL_REVISION: i64 = 11;
const POOL_CONFIGURATOR: &str = "0x64b761D848206f447Fe2dd461b0c635Ec39EbB27";
const CONFIGURATOR_REVISION: i64 = 8;
const PRICE_ORACLE: &str = "0x54586bE62E3c3580375aE3723C145253060Ca0C2";

const GHO: &str = "0x40D16FC0246aD3160Ccc09B8D0D3A2cD28aE6C2f";
const GHO_NAME: &str = "Gho Token";
const GHO_SYMBOL: &str = "GHO";
const GHO_DECIMALS: i64 = 18;

/// The config-era span's reserve assets as `(underlying, a_token, v_token)`,
/// in the recorder's candidate order (address-ascending by underlying: GHO,
/// WETH, USDT).
const CONFIG_RESERVES: [(&str, &str, &str); 3] = [
    (
        "0x40D16FC0246aD3160Ccc09B8D0D3A2cD28aE6C2f",
        "0x00907f9921424583e7ffBfEdf84F92B7B2Be4977",
        "0x786dBff3f1292ae8F92ea68Cf93c30b34B1ed04B",
    ),
    (
        "0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2",
        "0x4d5F47FA6A74757f35C14fD3a6Ef8E3C9BC514E8",
        "0xeA51d7853EEFb32b6ee06b1C12E6dcCA88Be0fFE",
    ),
    (
        "0xdAC17F958D2ee523a2206206994597C13D831ec7",
        "0x23878914EFE38d27C4D67Ab83ed1b93A74D4086a",
        "0x6df1C1E379bC5a00a7b4C6e67A203333772f45A8",
    ),
];

/// The update-era span's reserve assets as `(underlying, a_token, v_token)`,
/// in the recorder's candidate order (address-ascending by underlying: USDC,
/// WETH, USDT). The aToken/vToken set IS the run's scaled-token OR-set, so the
/// seed must match the recorder's exactly or the pass's getLogs filter misses
/// its recorded entry (a loud fixture gap, by design).
const UPDATE_RESERVES: [(&str, &str, &str); 3] = [
    (
        "0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48",
        "0x98C23E9d8f34FEFb1B7BD6a91B7FF122F4e16F5c",
        "0x72E95b8931767C79bA4EeE721354d6E99a61D004",
    ),
    (
        "0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2",
        "0x4d5F47FA6A74757f35C14fD3a6Ef8E3C9BC514E8",
        "0xeA51d7853EEFb32b6ee06b1C12E6dcCA88Be0fFE",
    ),
    (
        "0xdAC17F958D2ee523a2206206994597C13D831ec7",
        "0x23878914EFE38d27C4D67Ab83ed1b93A74D4086a",
        "0x6df1C1E379bC5a00a7b4C6e67A203333772f45A8",
    ),
];

/// Seeded aToken/vToken revision (the recorder's `AAVE_SEED_TOKEN_REVISION`).
const SEED_TOKEN_REVISION: i64 = 1;

/// The committed statement-ledger-era seed both real config/update captures
/// read: `activate_aave_market`'s fresh-seed substrate, the warm-boot contract
/// rows with their chain-verified revisions, the span cursor, and the span's
/// reserves (the GHO reserve carrying the vToken link).
fn seed_real_market(path: &Path, span_from: u64, reserves: [(&str, &str, &str); 3]) -> FixtureDb {
    let (db, _state) = FixtureDb::open_for_writes(path).unwrap();
    let conn = db.lock();
    conn.execute(
        "INSERT INTO aave_v3_markets (chain_id, name, active, last_update_block)          VALUES (?1, ?2, 1, ?3)",
        rusqlite::params![1i64, "Aave Ethereum Market", AAVE_BOOTSTRAP_BLOCK],
    )
    .unwrap();
    let market_id = conn.last_insert_rowid();
    FixtureDb::apply_contract_inserted_if_absent_on_conn(
        &conn,
        market_id,
        "POOL_ADDRESS_PROVIDER",
        POOL_ADDRESS_PROVIDER,
        None,
    )
    .unwrap();
    FixtureDb::get_or_create_erc20_token_on_conn(
        &conn,
        1,
        GHO,
        Some(GHO_NAME),
        Some(GHO_SYMBOL),
        Some(GHO_DECIMALS),
    )
    .unwrap();
    FixtureDb::get_or_create_gho_token_on_conn(&conn, 1, GHO).unwrap();
    for (name, address, revision) in [
        ("POOL", POOL, Some(POOL_REVISION)),
        (
            "POOL_CONFIGURATOR",
            POOL_CONFIGURATOR,
            Some(CONFIGURATOR_REVISION),
        ),
        ("PRICE_ORACLE", PRICE_ORACLE, None),
    ] {
        FixtureDb::apply_contract_inserted_if_absent_on_conn(
            &conn, market_id, name, address, revision,
        )
        .unwrap();
    }
    FixtureDb::set_market_last_update_block_on_conn(
        &conn,
        market_id,
        i64::try_from(span_from - 1).unwrap(),
    )
    .unwrap();
    for (underlying, a_token, v_token) in reserves {
        let underlying_id =
            FixtureDb::get_or_create_erc20_token_on_conn(&conn, 1, underlying, None, None, None)
                .unwrap();
        let a_token_id =
            FixtureDb::get_or_create_erc20_token_on_conn(&conn, 1, a_token, None, None, None)
                .unwrap();
        let v_token_id =
            FixtureDb::get_or_create_erc20_token_on_conn(&conn, 1, v_token, None, None, None)
                .unwrap();
        let gho_link = if underlying == GHO {
            Some(FixtureDb::get_or_create_gho_token_on_conn(&conn, 1, GHO).unwrap())
        } else {
            None
        };
        FixtureDb::apply_reserve_initialized_on_conn(
            &conn,
            market_id,
            underlying_id,
            a_token_id,
            SEED_TOKEN_REVISION,
            v_token_id,
            SEED_TOKEN_REVISION,
            None,
            gho_link,
        )
        .unwrap();
    }
    drop(conn);
    db
}

/// The first-mint capture's committed replay seed (the recorder's
/// `--seed-out`), restored through the case-preserving codec.
fn seed_first_mint(path: &Path) -> FixtureDb {
    let seed_path =
        repo_root().join("tests/fixtures/cassettes/aave_gho_first_mint_17699253.seed.json");
    let seed = std::fs::read_to_string(&seed_path)
        .unwrap_or_else(|e| panic!("the committed seed {} must exist: {e}", seed_path.display()));
    let (db, _state) = FixtureDb::open_for_writes(path).unwrap();
    {
        let conn = db.lock();
        restore_aave_seed_json(&conn, &seed)
            .expect("the committed seed restores through the case-preserving codec");
    }
    db
}

/// The capture's committed cassette, verified through the drift gate.
fn committed_cassette(capture_id: &str) -> Cassette {
    let surface = ReplaySurface::load_committed(&repo_root())
        .expect("the committed replay-surface authority must load");
    let capture: ReplayCapture = surface
        .capture(capture_id)
        .unwrap_or_else(|error| panic!("the authority governs capture {capture_id}: {error}"))
        .clone();
    let path = repo_root().join(&capture.cassette);
    let bytes = read_artifact(&path)
        .unwrap_or_else(|e| panic!("capture {}: cassette {}: {e}", capture.id, path.display()));
    verify_cassette_bytes(&bytes).expect("the committed cassette must pass the drift gate");
    Cassette::from_json_bytes(&bytes).unwrap()
}
// ── the explicitly synthetic two-refresh fixture ───────────────────────────
//
// Rebuilt in code, exactly as its committed delta-stream golden was recorded:
// one chunk over two GHO vToken mints, each in its own transaction, whose
// refresh reads the committed stkAAVE balance at the second transaction's
// parent. The block hashes are generated (`synthetic_block_hash`); only the two
// block heights and the two transaction hashes are real.

const SYNTHETIC_MARKET_NAME: &str = "Aave Discount Token Generation Market";
const SYNTHETIC_PROVIDER: &str = "0x2f39d218133afab8f2b819b1066c7e434ad94e9e";
const SYNTHETIC_POOL: &str = "0x87870bca3f3fd6335c3f4ce8392d69350b4fa4e2";
const SYNTHETIC_CONFIGURATOR: &str = "0x64b761d848206f447fe2dd461b0c635ec39ebb27";
const SYNTHETIC_GHO: &str = "0x40d16fc0246ad3160ccc09b8d0d3a2cdd286ae77";
const SYNTHETIC_VTOKEN: &str = "0x3050e2f0b4db4a08e0cbb8ce4225eb1c3ffbc159";
const SYNTHETIC_ATOKEN: &str = "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const SYNTHETIC_T0: &str = "0x4da27a545dcf524758366dd7361f6931ed2df65b";
const SYNTHETIC_USER: &str = "0x4242424242424242424242424242424242424242";

const SYNTHETIC_EARLY_BLOCK: u64 = 17_699_253;
const SYNTHETIC_LATE_BLOCK: u64 = 17_701_049;
const SYNTHETIC_EARLY_TX: &str =
    "0x97858017903ffbe793a4c5789293f170719f5a9d918db52e31e7f74e1129dd75";
const SYNTHETIC_LATE_TX: &str =
    "0x2d99b1e744cd78185373f40938646647a696321ed030e720ff13b75265b1bbfe";

const SYNTHETIC_ADDRESS_PROVIDER_TOPICS: [&str; 6] = [
    "0x9ef0e8c8e52743bb38b83b17d9429141d494b8041ca6d616a6c77cebae9cd8b7",
    "0x8932892569eba59c8382a089d9b732d1f49272878775235761a2a6b0309cd465",
    "0xc853974cfbf81487a14a23565917bee63f527853bcb5fa54f2ae1cdf8a38356d",
    "0x90affc163f1a2dfedcd36aa02ed992eeeba8100a4014f0b4cdc20ea265a66627",
    "0x56b5f80d8cac1479698aa7d01605fd6111e90b15fc4d2b377417f46034876cbd",
    "0x4a465a9bd819d9662563c1e11ae958f8109e437e7f4bf1c6ef0b9a7b3f35d478",
];
const SYNTHETIC_CONFIGURATOR_TOPICS: [&str; 5] = [
    "0x0acf8b4a3cace10779798a89a206a0ae73a71b63acdd3be2801d39c2ef7ab3cb",
    "0x3a0ca721fc364424566385a1aa271ed508cc2c0949c2272575fb3013a163a45f",
    "0x5bb69795b6a2ea222d73a5f8939c23471a1f85a99c7ca43c207f1b71f10c6264",
    "0x637febbda9275aea2e85c0ff690444c8d87eb2e8339bbede9715abcc89cb0995",
    "0x79409190108b26fcb0e4570f8e240f627bf18fd01a55f751010224d5bd486098",
];
const SYNTHETIC_POOL_TOPICS: [&str; 11] = [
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
const SYNTHETIC_ORACLE_TOPIC: &str =
    "0x22c5b7b2d8561d39f7f210b6b326a1aa69f15311163082308ac4877db6339dc1";
const SYNTHETIC_DISCOUNT_TOPICS: [&str; 2] = [
    "0x194bd59f47b230edccccc2be58b92dde3a5dadd835751a621af59006928bccef",
    "0x6b489e1dbfbe36f55c511c098bcc9d92fec7f04f74ceb75018697ab68f7d3529",
];
const SYNTHETIC_TRANSFER_TOPIC: &str =
    "0xddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef";
const SYNTHETIC_MINT_TOPIC: &str =
    "0x458f5fa412d0f69b08dd84872b0215675cc67bc1d5b6fd93300a1c3878b86196";
const SYNTHETIC_REDEEM_TOPIC: &str =
    "0x3f693fff038bb8a046aa76d9516190ac7444f7d69cf952c4cbdc086fdef2d6fc";
const SYNTHETIC_STAKED_TOPIC: &str =
    "0x6c86f3fd5118b3aa8bb4f389a617046de0a3d3d477de1a1673d227f802f616dc";
const SYNTHETIC_BALANCE_OF_SELECTOR: &str = "0x70a08231";

fn checksum(addr: &str) -> String {
    degenbot_core::address_utils::address_to_checksum_string(&addr.parse().unwrap())
}

/// The right-padded address word of a log topic.
fn word(addr: &str) -> String {
    format!("0x000000000000000000000000{}", &addr[2..])
}

fn data_word(n: u64) -> String {
    format!("{n:064x}")
}

/// The synthetic captures' block identity: one hash per height, each naming the
/// previous height as its parent, so the exact-position evidence the projection
/// journals is coherent (a block hash names one block, ADR-105 D1).
fn synthetic_block_hash(number: u64) -> String {
    format!("0x{number:064x}")
}

fn seed_synthetic(path: &Path) -> FixtureDb {
    let (db, _state) = FixtureDb::open_for_writes(path).unwrap();
    {
        let conn = db.lock();
        conn.execute(
            "INSERT INTO aave_v3_markets (id, chain_id, name, active, last_update_block)              VALUES (1, ?1, ?2, 1, 99)",
            rusqlite::params![CHAIN_ID, SYNTHETIC_MARKET_NAME],
        )
        .unwrap();
        for (name, address) in [
            ("POOL_ADDRESS_PROVIDER", SYNTHETIC_PROVIDER),
            ("POOL", SYNTHETIC_POOL),
            ("POOL_CONFIGURATOR", SYNTHETIC_CONFIGURATOR),
        ] {
            FixtureDb::apply_contract_inserted_if_absent_on_conn(
                &conn,
                MARKET_ID,
                name,
                &checksum(address),
                Some(1),
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO erc20_tokens (id, chain, address) VALUES (1, ?1, ?2), (2, ?1, ?3), \
             (3, ?1, ?4)",
            rusqlite::params![
                CHAIN_ID,
                checksum(SYNTHETIC_GHO),
                checksum(SYNTHETIC_VTOKEN),
                checksum(SYNTHETIC_ATOKEN)
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO aave_gho_tokens (id, token_id, v_token_id, v_gho_discount_token) \
             VALUES (1, 1, 2, ?1)",
            rusqlite::params![checksum(SYNTHETIC_T0)],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO aave_v3_assets (id, market_id, underlying_asset_id, a_token_id, \
             a_token_revision, v_token_id, v_token_revision, liquidity_index, liquidity_rate, \
             borrow_index, borrow_rate) VALUES (1, 1, 1, 3, 1, 2, 1, '0', '0', '0', '0')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO aave_v3_users (id, market_id, address, e_mode, gho_discount, \
             stk_aave_balance, isolation_mode_debt) VALUES (1, 1, ?1, 0, 0, NULL, '0')",
            rusqlite::params![checksum(SYNTHETIC_USER)],
        )
        .unwrap();
        conn.execute(
            "UPDATE aave_v3_markets SET last_update_block = ?1 WHERE id = 1",
            rusqlite::params![i64::try_from(SYNTHETIC_EARLY_BLOCK - 1).unwrap()],
        )
        .unwrap();
    }
    db
}

/// The GHO vToken `Mint` (the pure interest-accrual shape: `value ==
/// balance_increase` → a zero scaled delta, a live `should_refresh_discount`
/// signal).
fn synthetic_mint_log(tx: &str, block: u64, log_index: u64) -> Value {
    json!({
        "address": SYNTHETIC_VTOKEN.to_lowercase(),
        "blockHash": synthetic_block_hash(block),
        "blockNumber": block.to_string(),
        "blockTimestamp": "0",
        "data": format!("0x{}{}{}", data_word(1_000), data_word(1_000), data_word(1_000_000_000)),
        "logIndex": log_index.to_string(),
        "removed": false,
        "topics": [
            SYNTHETIC_MINT_TOPIC,
            word("0x1111111111111111111111111111111111111111"),
            word(SYNTHETIC_USER),
        ],
        "transactionHash": tx,
        "transactionIndex": "0",
    })
}

fn synthetic_filter(address: &Value, topics: &[Value], from_block: u64, to_block: u64) -> Value {
    let mut filter = serde_json::Map::new();
    if !address.is_null() {
        filter.insert("address".to_string(), address.clone());
    }
    filter.insert("fromBlock".to_string(), json!(from_block.to_string()));
    filter.insert("toBlock".to_string(), json!(to_block.to_string()));
    filter.insert("topics".to_string(), json!(topics));
    Value::Object(filter)
}

/// The synthetic ledger builder: one entry per distinct wire request.
struct SyntheticLedger {
    entries: std::collections::BTreeMap<String, CassetteEntry>,
    from_block: u64,
    to_block: u64,
}

impl SyntheticLedger {
    fn new(from_block: u64, to_block: u64) -> Self {
        Self {
            entries: std::collections::BTreeMap::new(),
            from_block,
            to_block,
        }
    }

    fn add_get_logs(&mut self, addresses: &[&str], topics: &[Vec<String>], result: Value) {
        let address: Value = match addresses.len() {
            0 => Value::Null,
            1 => json!(addresses[0].to_lowercase()),
            _ => json!(addresses
                .iter()
                .map(|a| a.to_lowercase())
                .collect::<Vec<_>>()),
        };
        let wire_topics: Vec<Value> = topics
            .iter()
            .map(|position| match position.len() {
                0 => json!([]),
                1 => json!(position[0].to_lowercase()),
                _ => json!(position
                    .iter()
                    .map(|t| t.to_lowercase())
                    .collect::<Vec<_>>()),
            })
            .collect();
        let params = json!([synthetic_filter(
            &address,
            &wire_topics,
            self.from_block,
            self.to_block
        )]);
        let response = CassetteResponse::Success { result };
        self.entries.insert(
            entry_key("eth_getLogs", &params),
            CassetteEntry {
                digest: entry_digest(&response),
                response,
            },
        );
    }

    /// The refresh's `balanceOf(user)` `eth_call` on `token` at `block - 1`
    /// (the pre-block balance contract).
    fn add_balance_of(&mut self, token: &str, user: &str, block: u64, balance: u64) {
        let input = format!(
            "{SYNTHETIC_BALANCE_OF_SELECTOR}000000000000000000000000{}",
            &user[2..]
        );
        let params = json!([
            {"data": input, "to": token.to_lowercase()},
            {
                "blockHash": synthetic_block_hash(block - 1),
                "requireCanonical": true,
            },
        ]);
        let response = CassetteResponse::Success {
            result: json!(format!("0x{:064x}", balance)),
        };
        self.entries.insert(
            entry_key("eth_call", &params),
            CassetteEntry {
                digest: entry_digest(&response),
                response,
            },
        );
    }

    fn scaled_topics() -> Vec<Vec<String>> {
        vec![vec![
            "0x74ab9665e7c36c29ddb78ef88a3e2eac73d35b8b16de7bc573e313e320104956".to_string(),
            "0xbc7cd75a20ee27fd9adebab32041f755214dbc6bffa90cc0225b39da2e5c2d3b".to_string(),
            "0x4beccb90f994c31aced7a23b5611020728a23d8ec5cddd1a3e9d97b96fda8666".to_string(),
            "0x4cf25bc1d991c17529c25213d3cc0cda295eeaad5f13f361969b12ea48015f90".to_string(),
            SYNTHETIC_MINT_TOPIC.to_string(),
            SYNTHETIC_TRANSFER_TOPIC.to_string(),
        ]]
    }

    fn stk_aave_topics() -> Vec<Vec<String>> {
        vec![vec![
            SYNTHETIC_REDEEM_TOPIC.to_string(),
            SYNTHETIC_STAKED_TOPIC.to_string(),
            SYNTHETIC_TRANSFER_TOPIC.to_string(),
        ]]
    }

    /// The main pass set every chunk issues: the five unconditioned passes, the
    /// scaled-token pass, the chain-wide discount pass, and the committed
    /// generation's stkAAVE pass.
    fn add_main_passes(&mut self, scaled: Option<Value>, discount: Value, stk_aave: Option<Value>) {
        self.add_get_logs(
            &[SYNTHETIC_PROVIDER],
            &[SYNTHETIC_ADDRESS_PROVIDER_TOPICS
                .iter()
                .map(std::string::ToString::to_string)
                .collect()],
            json!([]),
        );
        self.add_get_logs(
            &[SYNTHETIC_CONFIGURATOR],
            &[SYNTHETIC_CONFIGURATOR_TOPICS
                .iter()
                .map(std::string::ToString::to_string)
                .collect()],
            json!([]),
        );
        self.add_get_logs(
            &[SYNTHETIC_POOL],
            &[SYNTHETIC_POOL_TOPICS
                .iter()
                .map(std::string::ToString::to_string)
                .collect()],
            json!([]),
        );
        self.add_get_logs(&[], &[vec![SYNTHETIC_ORACLE_TOPIC.to_string()]], json!([]));
        self.add_get_logs(
            &[],
            &[SYNTHETIC_DISCOUNT_TOPICS
                .iter()
                .map(std::string::ToString::to_string)
                .collect()],
            discount,
        );
        if let Some(result) = scaled {
            self.add_get_logs(
                &[SYNTHETIC_ATOKEN, SYNTHETIC_VTOKEN],
                &Self::scaled_topics(),
                result,
            );
        }
        if let Some(result) = stk_aave {
            self.add_get_logs(&[SYNTHETIC_T0], &Self::stk_aave_topics(), result);
        }
    }

    /// The run's terminal evidence: the endpoint's chain id and the headers of
    /// the block the span closes on and its parent (the pre-block stkAAVE seed
    /// read position).
    fn add_terminal_anchor(&mut self) {
        let chain = CassetteResponse::Success {
            result: json!("0x1"),
        };
        self.entries.insert(
            entry_key("eth_chainId", &Value::Null),
            CassetteEntry {
                digest: entry_digest(&chain),
                response: chain,
            },
        );
        for number in [
            self.to_block,
            self.to_block.saturating_sub(1),
            self.from_block.saturating_sub(1),
        ] {
            let header = CassetteResponse::Success {
                result: json!({
                    "number": number.to_string(),
                    "hash": synthetic_block_hash(number),
                    "parentHash": synthetic_block_hash(number.saturating_sub(1)),
                }),
            };
            let params = json!([format!("0x{number:x}"), false]);
            self.entries.insert(
                entry_key("eth_getBlockByNumber", &params),
                CassetteEntry {
                    digest: entry_digest(&header),
                    response: header,
                },
            );
        }
    }

    fn into_cassette(mut self) -> Cassette {
        self.add_terminal_anchor();
        let evidence = common::candidate_evidence_entries(&self.entries, |block| {
            json!({
                "number": block.to_string(),
                "hash": synthetic_block_hash(block),
                "parentHash": synthetic_block_hash(block.saturating_sub(1)),
            })
        });
        self.entries.extend(evidence);
        Cassette {
            schema: degenbot_rpc::cassette::CASSETTE_SCHEMA_V1.to_string(),
            chain_id: 1,
            provenance: degenbot_rpc::cassette::CassetteProvenance {
                source: "test".to_string(),
                recorded_at: "1970-01-01T00:00:00Z".to_string(),
                span: degenbot_rpc::cassette::CassetteSpan {
                    from_block: self.from_block,
                    to_block: self.to_block,
                },
            },
            entries: self.entries,
        }
    }
}

/// The synthetic two-refresh ledger: one chunk over both mints, with the
/// refresh balance reads pinned at each mint's parent.
fn synthetic_cassette() -> Cassette {
    let mut ledger = SyntheticLedger::new(SYNTHETIC_EARLY_BLOCK, SYNTHETIC_LATE_BLOCK);
    ledger.add_main_passes(
        Some(json!([
            synthetic_mint_log(SYNTHETIC_EARLY_TX, SYNTHETIC_EARLY_BLOCK, 339),
            synthetic_mint_log(SYNTHETIC_LATE_TX, SYNTHETIC_LATE_BLOCK, 271),
        ])),
        json!([]),
        Some(json!([])),
    );
    ledger.add_balance_of(SYNTHETIC_T0, SYNTHETIC_USER, SYNTHETIC_EARLY_BLOCK, 0);
    ledger.add_balance_of(
        SYNTHETIC_T0,
        SYNTHETIC_USER,
        SYNTHETIC_LATE_BLOCK,
        909_764_547_577_110_203,
    );
    ledger.into_cassette()
}
// ── the corpus's pre-span chain facts ─────────────────────────────────────

fn header_key(number: u64) -> String {
    entry_key("eth_getBlockByNumber", &json!([number.to_string(), false]))
}

fn pre_span_header(cassette: &Cassette, number: u64) -> Option<Value> {
    let entry = cassette.entries.get(&header_key(number))?;
    let CassetteResponse::Success { result } = &entry.response else {
        panic!("the recorded header at {number} is an answer");
    };
    Some(result.clone())
}

fn hex_of(hash: impl AsRef<[u8]>) -> String {
    format!("0x{}", alloy::hex::encode(hash))
}

// ── the three paths ───────────────────────────────────────────────────────

#[derive(Default)]
struct Collector(Mutex<Vec<AaveChunkProgress>>);

impl ProgressSink for Collector {
    fn report_chunk(&self, progress: &AaveChunkProgress) {
        self.0.lock().unwrap().push(progress.clone());
    }
}

impl Collector {
    fn take(&self) -> Vec<AaveChunkProgress> {
        self.0.lock().unwrap().clone()
    }
}

/// A delta's exact source position, in the report's own words.
fn position_text(source: LogRef) -> String {
    format!(
        "chain {} block {} ({}) tx {} #{} log {}",
        source.tx().anchor().chain_id(),
        source.tx().anchor().number(),
        hex_of(*source.tx().anchor().hash()),
        hex_of(*source.tx().hash()),
        source.tx().index(),
        source.index()
    )
}

/// Why two paths' canonical delta streams disagree, naming the exact source
/// position of the first differing delta.
struct DeltaStreamMismatch {
    index: usize,
    note: &'static str,
    expected: String,
    produced: String,
    expected_source: String,
    produced_source: String,
}

impl std::fmt::Display for DeltaStreamMismatch {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "{}: delta #{} differs\n  expected {}: {}\n  produced {}: {}",
            self.note,
            self.index,
            self.expected_source,
            self.expected,
            self.produced_source,
            self.produced
        )
    }
}

/// Compare two paths' canonical delta streams byte-for-byte, reporting the
/// exact source position of the first disagreement.
fn compare_streams(
    expected: &[CanonicalDelta],
    produced: &[CanonicalDelta],
) -> Result<(), DeltaStreamMismatch> {
    let shared = expected.len().min(produced.len());
    for index in 0..shared {
        let (left, right) = (&expected[index], &produced[index]);
        if left.source() != right.source() {
            return Err(DeltaStreamMismatch {
                index,
                note: "the paths journaled different positions at one ordinal",
                expected: left.encode(),
                produced: right.encode(),
                expected_source: position_text(left.source()),
                produced_source: position_text(right.source()),
            });
        }
        if left.encode() != right.encode() {
            return Err(DeltaStreamMismatch {
                index,
                note: "the paths encoded one position's effect differently",
                expected: left.encode(),
                produced: right.encode(),
                expected_source: position_text(left.source()),
                produced_source: position_text(right.source()),
            });
        }
    }
    if expected.len() != produced.len() {
        let index = shared;
        let (expected_encoding, produced_encoding) = (
            expected
                .get(index)
                .map_or_else(String::new, CanonicalDelta::encode),
            produced
                .get(index)
                .map_or_else(String::new, CanonicalDelta::encode),
        );
        return Err(DeltaStreamMismatch {
            index,
            note: "the paths' streams differ in length",
            expected: expected_encoding,
            produced: produced_encoding,
            expected_source: expected.get(index).map_or_else(
                || "stream end".to_string(),
                |delta| position_text(delta.source()),
            ),
            produced_source: produced.get(index).map_or_else(
                || "stream end".to_string(),
                |delta| position_text(delta.source()),
            ),
        });
    }
    Ok(())
}

// ── the natural-key relational oracle (M1.3) ──────────────────────────────
//
// The delta-stream arms prove the reduced stream agrees; this section pins the
// other half: the relational state that stream settles, as a versioned
// natural-key digest the forward path must reproduce (plan section 8.2, steps
// 4-7).
//
// The observer is the existing in-memory stream (AaveChunkProgress.deltas): no
// second production observer and no journal dependence. The row digests reuse
// degenbot-db::digest's field encoding and SHA-256, so this suite carries no hash
// implementation of its own.

/// One natural-key projection: the table it reads, the SQL that projects one row
/// per logical entity in natural-key order, and the declared columns the
/// projection leaves out.
///
/// A surrogate row id appears in neither the content nor the ordering, so two
/// runs that assign ids in a different order digest identically. Every surrogate
/// reference RESOLVES through its natural identity: a market through its
/// (chain, name) pair, an asset through its underlying token address, an e-mode
/// category through its `category_id`, and a position through its user's address
/// and its asset's underlying address.
struct Projection {
    table: &'static str,
    sql: &'static str,
    /// The declared columns this projection excludes: the surrogate primary key
    /// every projection drops, plus the run stamps a content hash must not carry
    /// (the market's and the assets' `last_update_block`, asserted separately).
    excluded: &'static [&'static str],
}

const PROJECTIONS: [Projection; 11] = [
    Projection {
        table: "erc20_tokens",
        sql: "SELECT t.chain, t.address, t.name, t.symbol, t.decimals \
              FROM erc20_tokens t \
              ORDER BY t.chain, t.address",
        excluded: &["id"],
    },
    Projection {
        table: "aave_gho_tokens",
        sql: "SELECT tt.chain, tt.address, tv.address, g.v_gho_discount_rate_strategy, \
                     g.v_gho_discount_token \
              FROM aave_gho_tokens g \
              JOIN erc20_tokens tt ON tt.id = g.token_id \
              LEFT JOIN erc20_tokens tv ON tv.id = g.v_token_id \
              ORDER BY tt.chain, tt.address",
        excluded: &["id"],
    },
    Projection {
        table: "aave_v3_markets",
        sql: "SELECT m.chain_id, m.name, m.active \
              FROM aave_v3_markets m \
              ORDER BY m.chain_id, m.name",
        excluded: &[
            "id",
            "last_update_block",
            "last_update_block_hash",
            "cursor_origin",
            "continuous_eligibility",
            "continuous_observed_finalized",
            "continuous_observed_at_ms",
        ],
    },
    Projection {
        table: "aave_v3_assets",
        sql: "SELECT m.chain_id, m.name, tu.address, ta.address, a.a_token_revision, \
                     tv.address, a.v_token_revision, e.category_id, a.price_source, \
                     a.liquidity_index, a.liquidity_rate, a.borrow_index, a.borrow_rate \
              FROM aave_v3_assets a \
              JOIN aave_v3_markets m ON m.id = a.market_id \
              JOIN erc20_tokens tu ON tu.id = a.underlying_asset_id \
              JOIN erc20_tokens ta ON ta.id = a.a_token_id \
              JOIN erc20_tokens tv ON tv.id = a.v_token_id \
              LEFT JOIN aave_v3_emode_categories e ON e.id = a.e_mode_category_id \
              ORDER BY m.chain_id, m.name, tu.address",
        excluded: &["id", "last_update_block"],
    },
    Projection {
        table: "aave_v3_asset_configs",
        sql: "SELECT m.chain_id, m.name, tu.address, ac.ltv, ac.liquidation_threshold, \
                     ac.liquidation_bonus, e.category_id, ac.borrowing_enabled, \
                     ac.stable_borrowing_enabled, ac.flash_loan_enabled, ac.isolation_mode, \
                     ac.borrowable_in_isolation, ac.debt_ceiling \
              FROM aave_v3_asset_configs ac \
              JOIN aave_v3_assets a ON a.id = ac.asset_id \
              JOIN aave_v3_markets m ON m.id = a.market_id \
              JOIN erc20_tokens tu ON tu.id = a.underlying_asset_id \
              LEFT JOIN aave_v3_emode_categories e ON e.id = ac.e_mode_category_id \
              ORDER BY m.chain_id, m.name, tu.address",
        excluded: &["id"],
    },
    Projection {
        table: "aave_v3_emode_categories",
        sql: "SELECT m.chain_id, m.name, e.category_id, e.label, e.ltv, \
                     e.liquidation_threshold, e.liquidation_bonus, e.price_source \
              FROM aave_v3_emode_categories e \
              JOIN aave_v3_markets m ON m.id = e.market_id \
              ORDER BY m.chain_id, m.name, e.category_id",
        excluded: &["id"],
    },
    Projection {
        table: "aave_v3_users",
        sql: "SELECT m.chain_id, m.name, u.address, u.e_mode, u.gho_discount, \
                     u.stk_aave_balance, tic.address, u.isolation_mode_debt \
              FROM aave_v3_users u \
              JOIN aave_v3_markets m ON m.id = u.market_id \
              LEFT JOIN aave_v3_assets ia ON ia.id = u.isolation_mode_collateral_asset_id \
              LEFT JOIN erc20_tokens tic ON tic.id = ia.underlying_asset_id \
              ORDER BY m.chain_id, m.name, u.address",
        excluded: &["id"],
    },
    Projection {
        table: "aave_v3_collateral_positions",
        sql: "SELECT m.chain_id, m.name, u.address, tu.address, c.balance, c.last_index \
              FROM aave_v3_collateral_positions c \
              JOIN aave_v3_users u ON u.id = c.user_id \
              JOIN aave_v3_markets m ON m.id = u.market_id \
              JOIN aave_v3_assets a ON a.id = c.asset_id \
              JOIN erc20_tokens tu ON tu.id = a.underlying_asset_id \
              ORDER BY m.chain_id, m.name, u.address, tu.address",
        excluded: &["id"],
    },
    Projection {
        table: "aave_v3_debt_positions",
        sql: "SELECT m.chain_id, m.name, u.address, tu.address, d.balance, d.last_index \
              FROM aave_v3_debt_positions d \
              JOIN aave_v3_users u ON u.id = d.user_id \
              JOIN aave_v3_markets m ON m.id = u.market_id \
              JOIN aave_v3_assets a ON a.id = d.asset_id \
              JOIN erc20_tokens tu ON tu.id = a.underlying_asset_id \
              ORDER BY m.chain_id, m.name, u.address, tu.address",
        excluded: &["id"],
    },
    Projection {
        table: "aave_v3_user_collateral_configs",
        sql: "SELECT m.chain_id, m.name, u.address, tu.address, uc.enabled \
              FROM aave_v3_user_collateral_configs uc \
              JOIN aave_v3_users u ON u.id = uc.user_id \
              JOIN aave_v3_markets m ON m.id = u.market_id \
              JOIN aave_v3_assets a ON a.id = uc.asset_id \
              JOIN erc20_tokens tu ON tu.id = a.underlying_asset_id \
              ORDER BY m.chain_id, m.name, u.address, tu.address",
        excluded: &["id"],
    },
    Projection {
        table: "aave_v3_contracts",
        sql: "SELECT m.chain_id, m.name, c.name, c.address, c.revision \
              FROM aave_v3_contracts c \
              JOIN aave_v3_markets m ON m.id = c.market_id \
              ORDER BY m.chain_id, m.name, c.name",
        excluded: &["id"],
    },
];

/// The market stamp carried BESIDE the table digests: the run's own
/// `aave_v3_markets` cursor, which no table content hash carries.
#[derive(Debug, Clone, PartialEq, Eq)]
struct MarketStamp {
    last_update_block: Option<i64>,
}

/// The run's exact terminal `ChainAnchor`, carried verbatim and separately (plan
/// section 8.2, step 7): an arm that lands the same state on a different block is
/// not the same landing.
#[derive(Debug, Clone, PartialEq, Eq)]
struct TerminalAnchor {
    chain_id: u64,
    number: u64,
    hash: String,
    parent_hash: String,
}

/// One run's natural-key relational landing: the per-table row counts and
/// digests, the carried market stamp, and the exact terminal anchor.
#[derive(Debug, Clone, PartialEq, Eq)]
struct NaturalKeyOracle {
    fixture: String,
    terminal: TerminalAnchor,
    market: MarketStamp,
    tables: Vec<TableDigest>,
}

impl NaturalKeyOracle {
    const fn version() -> &'static str {
        NATURAL_KEY_SERIALIZATION
    }

    fn load(path: &Path) -> Self {
        let text_value = std::fs::read_to_string(path).unwrap_or_else(|error| {
            panic!(
                "the committed natural-key oracle {} must exist: {error}",
                path.display()
            )
        });
        let value: Value = serde_json::from_str(&text_value).expect("a natural-key oracle is JSON");
        assert_eq!(
            value["serialization"].as_str(),
            Some(Self::version()),
            "{}: the oracle names the serialization version it was emitted under",
            path.display()
        );
        let anchor = value["terminal_anchor"]
            .as_object()
            .expect("an oracle states its terminal anchor");
        let tables = value["tables"]
            .as_object()
            .expect("an oracle states its table records");
        let mut records: Vec<TableDigest> = tables
            .iter()
            .map(|(name, record)| TableDigest {
                table: name.clone(),
                rows: record["rows"]
                    .as_u64()
                    .expect("a table record states its row count"),
                digest: record["digest"]
                    .as_str()
                    .expect("a table record states its digest")
                    .to_string(),
            })
            .collect();
        records.sort_by(|left, right| left.table.cmp(&right.table));
        Self {
            fixture: value["fixture"]
                .as_str()
                .expect("an oracle states its fixture")
                .to_string(),
            terminal: TerminalAnchor {
                chain_id: anchor["chain_id"]
                    .as_u64()
                    .expect("an anchor states its chain"),
                number: anchor["number"]
                    .as_u64()
                    .expect("an anchor states its height"),
                hash: anchor["hash"]
                    .as_str()
                    .expect("an anchor states its hash")
                    .to_string(),
                parent_hash: anchor["parent_hash"]
                    .as_str()
                    .expect("an anchor states its parent")
                    .to_string(),
            },
            market: MarketStamp {
                last_update_block: value["market_stamp"]["last_update_block"].as_i64(),
            },
            tables: records,
        }
    }
}

/// The projection's SELECT items, in projection order: every item is an
/// alias-qualified column reference, so the field label is the column name.
fn select_items(sql: &str) -> Vec<String> {
    let head = sql
        .strip_prefix("SELECT ")
        .expect("a projection states its select list");
    let list = head
        .split_once(" FROM ")
        .expect("a projection selects from exactly one table")
        .0;
    list.split(',')
        .map(|item| {
            item.trim()
                .rsplit_once('.')
                .expect("a projection names its columns by alias")
                .1
                .to_string()
        })
        .collect()
}

/// A projection's ORDER BY clause — the natural key, in natural-key order.
fn order_by(sql: &str) -> &str {
    sql.split_once(" ORDER BY ")
        .expect("a projection states its natural key")
        .1
}

/// The table's declared columns, in declaration order.
fn declared_columns(conn: &rusqlite::Connection, table: &str) -> Vec<String> {
    let mut statement = conn
        .prepare(&format!("PRAGMA table_info(\"{table}\")"))
        .unwrap();
    statement
        .query_map([], |row| row.get::<_, String>(1))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
}

/// One projection's natural-key record: the row count and the SHA-256 of every
/// row's canonically encoded fields, in the projection's own order.
fn natural_key_table(
    conn: &rusqlite::Connection,
    projection: &Projection,
) -> Result<TableDigest, DbError> {
    let columns = select_items(projection.sql);
    let mut statement = conn.prepare(projection.sql)?;
    let mut rows = statement.query([])?;
    let mut encoded: Vec<String> = Vec::new();
    while let Some(row) = rows.next()? {
        let mut line = String::new();
        for (index, column) in columns.iter().enumerate() {
            if index > 0 {
                line.push('|');
            }
            encode_field(row.get_ref(index)?, projection.table, column, &mut line)?;
        }
        encoded.push(line);
    }
    Ok(TableDigest {
        table: projection.table.to_string(),
        rows: u64::try_from(encoded.len()).unwrap_or(u64::MAX),
        digest: digest_encoded_rows(&encoded),
    })
}

fn terminal_anchor(anchor: ChainAnchor) -> TerminalAnchor {
    TerminalAnchor {
        chain_id: anchor.chain_id(),
        number: anchor.number(),
        hash: hex_of(*anchor.hash()),
        parent_hash: hex_of(*anchor.parent_hash()),
    }
}

/// The market's carried stamp, read from the row the run advanced — never from a
/// table content hash.
fn market_stamp_on_conn(conn: &rusqlite::Connection) -> MarketStamp {
    let last_update_block = conn
        .query_row(
            "SELECT last_update_block FROM aave_v3_markets WHERE id = ?1",
            rusqlite::params![MARKET_ID],
            |row| row.get::<_, Option<i64>>(0),
        )
        .expect("the fixture's market row states its stamp");
    MarketStamp { last_update_block }
}

fn natural_key_oracle(db: &FixtureDb, fixture: Fixture, terminal: ChainAnchor) -> NaturalKeyOracle {
    let conn = db.lock();
    let mut tables: Vec<TableDigest> = PROJECTIONS
        .iter()
        .map(|projection| {
            natural_key_table(&conn, projection).unwrap_or_else(|error| {
                panic!("{}: {} digests: {error}", fixture.id(), projection.table)
            })
        })
        .collect();
    tables.sort_by(|left, right| left.table.cmp(&right.table));
    NaturalKeyOracle {
        fixture: fixture.id().to_string(),
        terminal: terminal_anchor(terminal),
        market: market_stamp_on_conn(&conn),
        tables,
    }
}

fn oracle_path(fixture: Fixture) -> PathBuf {
    repo_root().join(format!(
        "tests/fixtures/aave_projection/{}.natural-key.json",
        fixture.id()
    ))
}

fn delta_stream_path(fixture: Fixture) -> PathBuf {
    repo_root().join(format!(
        "tests/fixtures/sql_goldens/{}.delta-stream.json",
        fixture.id()
    ))
}

/// A run's chunks' canonical delta stream, encoded the committed goldens' way
/// (one encoded delta per line, terminated by a single dot).
fn encoded_stream(chunks: &[AaveChunkProgress]) -> String {
    let encoded: Vec<String> = chunks
        .iter()
        .flat_map(|chunk| chunk.deltas.iter().map(CanonicalDelta::encode))
        .collect();
    format!("{}.\n", encoded.join("\n"))
}

fn committed_delta_stream(fixture: Fixture) -> String {
    let path = delta_stream_path(fixture);
    std::fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!(
            "the committed stream {} must exist: {error}",
            path.display()
        )
    })
}

/// One run's landing: the in-memory observer's exact encoded delta stream, the
/// deltas themselves (so a comparison can name the ordinals where two runs' streams
/// drift), and the relational oracle the same run settled.
struct Landing {
    stream: String,
    deltas: Vec<CanonicalDelta>,
    oracle: NaturalKeyOracle,
}

fn landing_of(
    db: &FixtureDb,
    chunks: &[AaveChunkProgress],
    fixture: Fixture,
    terminal: ChainAnchor,
) -> Landing {
    let deltas: Vec<CanonicalDelta> = chunks
        .iter()
        .flat_map(|chunk| chunk.deltas.iter().cloned())
        .collect();
    Landing {
        stream: encoded_stream(chunks),
        deltas,
        oracle: natural_key_oracle(db, fixture, terminal),
    }
}

// ── the forward-only driver's one-chunk oracle ───────────────────────────
//
// The forward driver is the incremental arm's replacement. It keeps the same
// resolution and the same relational apply, and it deliberately drops the
// journal, the checkpoint, and the global anchor: its recovery contract is
// detect-and-reset and its completeness claim is the numeric cursor plus one
// terminal hash. These arms prove the DROP changes no chain-derived fact — the
// raw delta stream and the natural-key landing are the committed old-pipeline
// baseline's, byte for byte, with no golden regenerated.

/// One forward arm's seed: a copy of the fixture's substrate, whose schema head
/// already carries the cursor triple the arm then states itself.
fn forward_seed(seed: &Path, dir: &Path, name: &str) -> (FixtureDb, PathBuf) {
    let path = copied_seed(seed, dir, name);
    let db = open_seeded(&path);
    (db, path)
}

/// Point a forward arm's seed at `height` as a Forward claim, with the exact
/// terminal hash the arm's OWN ledger states there: a recorded header where the
/// corpus carries one, the suite's deliberate synthesized identity where it
/// cannot (the same evidence the corpus's pre-span cursor needs).
/// The returned hash is the claim the driver must prove canonical before it
/// compares any target.
fn point_seed_forward(db: &FixtureDb, cassette: &Cassette, height: u64) -> String {
    let header = pre_span_header(cassette, height).unwrap_or_else(|| {
        panic!(
            "the arm's ledger states a header at {height}: its cursor triple has no other evidence"
        )
    });
    let hash = header["hash"]
        .as_str()
        .expect("a stated header names its hash")
        .to_string();
    let conn = db.lock();
    let changed = conn
        .execute(
            "UPDATE aave_v3_markets SET last_update_block = ?1, last_update_block_hash = ?2, \
             cursor_origin = 'forward' WHERE id = ?3",
            rusqlite::params![i64::try_from(height).unwrap(), hash, MARKET_ID],
        )
        .unwrap();
    assert_eq!(changed, 1, "the arm's seed states its own cursor");
    hash
}

/// The tagged ceiling an arm's typed numeric target is validated against. The
/// committed captures record no `latest`/`finalized` read — the legacy numeric
/// driver never made one — so the forward arm states those two observations
/// itself: a complete block body per tag, above the arm's target and the reorg
/// horizon. Only the two observations the typed target contract requires are
/// added; no recorded answer and no expected golden changes.
fn with_tagged_ceiling(fixture: Fixture, cassette: &Cassette, target: u64) -> Cassette {
    let mut out = cassette.clone();
    for (tag, number) in [
        ("finalized", target + 10),
        ("latest", target + DEFAULT_REORG_HORIZON + 10),
    ] {
        let response = CassetteResponse::Success {
            result: tagged_block(fixture, number),
        };
        out.entries.insert(
            entry_key("eth_getBlockByNumber", &json!([tag, false])),
            CassetteEntry {
                digest: entry_digest(&response),
                response,
            },
        );
        // The acquisition resolves a tag answer into an anchor BY NUMBER, so the
        // fixture states that height's own header beside the tag it answered.
        let identity = CassetteResponse::Success {
            result: json!({
                "number": format!("0x{:x}", number),
                "hash": hash_at_or_synthesized(fixture, number),
                "parentHash": hash_at_or_synthesized(fixture, number.saturating_sub(1)),
            }),
        };
        out.entries.insert(
            entry_key("eth_getBlockByNumber", &json!([number.to_string(), false])),
            CassetteEntry {
                digest: entry_digest(&identity),
                response: identity,
            },
        );
    }
    out
}

/// The hash a fixture's own tagged-block domain states for `number`.
fn hash_at_or_synthesized(fixture: Fixture, number: u64) -> String {
    hex_of(keccak256(format!("{}:tag-block:{number}", fixture.id())))
}

/// A complete block body for a tag's height: alloy's RPC block deserialization
/// requires every header field, while a numeric height read needs only its
/// identity. The tag reads are the only full-body reads in this suite.
fn tagged_block(fixture: Fixture, number: u64) -> Value {
    let hash = |height: u64| hex_of(keccak256(format!("{}:tag-block:{height}", fixture.id())));
    json!({
        "number": format!("0x{number:x}"),
        "hash": hash(number),
        "parentHash": hash(number.saturating_sub(1)),
        "sha3Uncles": format!("0x{}", "11".repeat(32)),
        "miner": format!("0x{}", "ee".repeat(20)),
        "stateRoot": format!("0x{}", "22".repeat(32)),
        "transactionsRoot": format!("0x{}", "33".repeat(32)),
        "receiptsRoot": format!("0x{}", "44".repeat(32)),
        "logsBloom": format!("0x{}", "00".repeat(256)),
        "difficulty": "0x0",
        "gasLimit": "0x1c9c380",
        "gasUsed": "0x0",
        "timestamp": "0x64",
        "extraData": "0x",
        "mixHash": format!("0x{}", "55".repeat(32)),
        "nonce": "0x0000000000000000",
        "totalDifficulty": "0x1",
        "size": "0x20a",
    })
}

/// One forward-only driver arm: the committed cassette as its erased provider
/// (exactly what the console builds), the in-memory chunk observer, and the
/// numeric target its old counterpart ran. `max_chunks` is the reopened arm's
/// first half.
fn run_forward_span(
    db: &FixtureDb,
    cassette: &Cassette,
    target: u64,
    chunk_size: u64,
    max_chunks: Option<usize>,
) -> (
    Result<ContinuousSyncReport, ContinuousSyncError>,
    Vec<AaveChunkProgress>,
    CassetteReplayTransport,
) {
    let transport = CassetteReplayTransport::new(cassette.clone());
    let sink = Arc::new(Collector::default());
    let provider = transport.as_alloy_provider();
    let result = run_aave_sync(
        &AaveUpdaterDb::borrow_fixture(db),
        AaveSyncSpec {
            chain_id: CHAIN_ID,
            market_id: MARKET_ID,
            stopping: StoppingPolicy::update_at(target),
            observe: Arc::new(degenbot_rpc::observation::AlloyObservationProvider::new(
                provider.clone(),
            )),
            provider,
            poll: PollPolicy::production(),
            cadence: degenbot_aave::updater::CheckpointCadence::every(32)
                .unwrap_or_else(|_| unreachable!("32 is non-zero")),
            limits: degenbot_db::sync::EvidenceLimits::DEFAULT,
            chunk_size,
            max_block_range: 10_000,
            max_chunks,
            verify: VerifyPolicy::default(),
            cancel: Arc::new(AtomicBool::new(false)),
            progress: sink.clone(),
            now_ms: 1_000,
        },
    );
    let chunks = sink.take();
    (result, chunks, transport)
}

/// The market's committed forward cursor triple: the numeric range end, its
/// terminal hash, and the origin, which the chunk's ONE commit writes together.
fn forward_triple(db: &FixtureDb) -> (Option<i64>, Option<String>, String) {
    let conn = db.lock();
    conn.query_row(
        "SELECT last_update_block, last_update_block_hash, cursor_origin \
         FROM aave_v3_markets WHERE id = ?1",
        rusqlite::params![MARKET_ID],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )
    .unwrap()
}

/// The run registry's terminal record for the market.
fn run_record(db: &FixtureDb, path: &Path) -> RunRecord {
    let registry = RunRegistry::new(path).unwrap();
    let projection = ProjectionId::aave_market(path, MARKET_ID).unwrap();
    let conn = db.lock();
    registry
        .load(&conn, &projection)
        .unwrap()
        .expect("the forward run records its terminal outcome")
}

/// The forward path's committed evidence: the numeric/hash/Forward triple and the
/// registry's terminal record, which together are the run's whole durability claim.
fn assert_forward_landing_evidence(
    db: &FixtureDb,
    path: &Path,
    anchor: &TerminalAnchor,
    reason: StopReason,
) {
    assert_eq!(
        forward_triple(db),
        (
            Some(i64::try_from(anchor.number).unwrap()),
            Some(anchor.hash.clone()),
            CursorOrigin::Forward.as_str().to_string(),
        ),
        "the forward chunk commits the numeric/hash/Forward triple atomically"
    );
    let record = run_record(db, path);
    assert_eq!(record.cursor, Some(i64::try_from(anchor.number).unwrap()));
    assert_eq!(record.cursor_hash.as_deref(), Some(anchor.hash.as_str()));
    assert_eq!(record.cursor_origin, Some(CursorOrigin::Forward));
    assert_eq!(record.stop_reason, Some(reason));
    assert_eq!(record.lifecycle, Lifecycle::Stopped);
    assert_eq!(record.disposition, TerminalDisposition::Clean);
}

/// One forward-only driver arm over a fixture's whole span, on a fresh copy of
/// the fixture's seed.
struct ForwardOneChunk {
    db: FixtureDb,
    path: PathBuf,
    /// The stored cursor's terminal hash, which the run proves canonical first.
    claimed: String,
    report: ContinuousSyncReport,
    terminal: ChainAnchor,
    landing: Landing,
}

fn forward_one_chunk(dir: &Path, fixture: Fixture) -> ForwardOneChunk {
    let (from, to) = fixture.span();
    let seed = {
        let (db, path) = fixture.prepare(dir, "forward-seed");
        drop(db);
        path
    };
    let (headers, _synthesized) = resliced_cassette(fixture, &fixture.cassette(), &[(from, to)]);
    let cassette = with_tagged_ceiling(fixture, &headers, to);
    let (db, path) = forward_seed(&seed, dir, "forward-one-chunk");
    let claimed = point_seed_forward(&db, &cassette, from - 1);
    let (result, chunks, _transport) = run_forward_span(&db, &cassette, to, to - from + 1, None);
    let report = result.unwrap_or_else(|error| {
        panic!(
            "{}: the forward one-chunk run commits: {error}",
            fixture.id()
        )
    });
    let terminal = committed_anchor(&cassette, to);
    let landing = landing_of(&db, &chunks, fixture, terminal);
    ForwardOneChunk {
        db,
        path,
        claimed,
        report,
        terminal,
        landing,
    }
}

/// One fixture's ONE-CHUNK landing through the forward driver IS the committed
/// old-pipeline baseline: first the encoded delta stream, then the relational
/// rows, with the market stamp and the terminal anchor the run itself resolved.
fn assert_forward_driver_matches_the_committed_oracle(fixture: Fixture) {
    let dir = TempDir::new().unwrap();
    let (from, to) = fixture.span();
    let arm = forward_one_chunk(dir.path(), fixture);

    assert_eq!(
        arm.report.from_block,
        Some(from),
        "{}: the arm opens on the span's first block",
        fixture.id()
    );
    assert_eq!(arm.report.to_block, Some(to));
    assert_eq!(
        arm.report.chunks_committed,
        1,
        "{}: the baseline is one chunk over the whole span",
        fixture.id()
    );
    assert_eq!(arm.report.outcome, StopReason::TargetComplete);
    assert_eq!(arm.report.total_events_applied, arm.landing.deltas.len());

    // The produced anchor is the run's own resolution of the chain it read —
    // never the stored claim, and never a copy of the committed oracle's.
    let reached = terminal_anchor(arm.terminal);
    assert_eq!(
        reached.number,
        to,
        "{}: the produced terminal anchor is the span's last block",
        fixture.id()
    );
    assert_ne!(
        reached.hash,
        arm.claimed,
        "{}: the terminal anchor is the run's own resolution, not the seed's claim",
        fixture.id()
    );
    assert_eq!(reached, arm.landing.oracle.terminal);

    // 4. The encoded canonical delta stream, before any relational state.
    assert_eq!(
        arm.landing.stream,
        committed_delta_stream(fixture),
        "{}: the forward driver's RAW stream must be the committed canonical delta stream",
        fixture.id()
    );

    // 5-7. The relational rows, the carried stamp, and the anchor.
    assert_eq!(
        arm.landing.oracle,
        NaturalKeyOracle::load(&oracle_path(fixture)),
        "{}: the forward one-chunk landing must be the committed natural-key oracle",
        fixture.id()
    );
    assert_eq!(
        arm.landing.oracle.market.last_update_block,
        Some(i64::try_from(to).unwrap()),
        "{}: the forward run advances the market stamp to the span end",
        fixture.id()
    );
    assert_forward_landing_evidence(&arm.db, &arm.path, &reached, StopReason::TargetComplete);
}

#[test]
fn the_update_cassette_matches_its_committed_oracle_through_the_forward_driver() {
    assert_forward_driver_matches_the_committed_oracle(Fixture::Update);
}

#[test]
fn the_config_cassette_matches_its_committed_oracle_through_the_forward_driver() {
    assert_forward_driver_matches_the_committed_oracle(Fixture::Config);
}

#[test]
fn the_first_mint_cassette_matches_its_committed_oracle_through_the_forward_driver() {
    assert_forward_driver_matches_the_committed_oracle(Fixture::FirstMint);
}

#[test]
fn the_synthetic_two_refresh_fixture_matches_its_committed_oracle_through_the_forward_driver() {
    assert_forward_driver_matches_the_committed_oracle(Fixture::Synthetic);
}

/// Every projection must state HOW its rows are keyed and WHAT they carry: the
/// natural key orders by natural identities, no surrogate row id reaches either
/// the content or the ordering, and every declared column is either projected or
/// explicitly excluded (so a schema addition cannot silently escape the digest).
#[test]
fn natural_key_projections_project_every_column_and_no_surrogate_row_id() {
    let (db, _state) = FixtureDb::open_in_memory_for_writes().unwrap();
    let conn = db.lock();

    let mut tables: Vec<&str> = PROJECTIONS
        .iter()
        .map(|projection| projection.table)
        .collect();
    tables.sort_unstable();
    assert_eq!(
        tables,
        vec![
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
            "erc20_tokens",
        ],
        "the projections cover the market's whole relational family"
    );

    for projection in &PROJECTIONS {
        let declared = declared_columns(&conn, projection.table);
        assert!(
            projection.excluded.contains(&"id"),
            "{}: every table's surrogate primary key is excluded",
            projection.table
        );
        for excluded in projection.excluded {
            assert!(
                declared.contains(&(*excluded).to_string()),
                "{}: excluded column {excluded} is a declared column",
                projection.table
            );
        }
        let stamps: Vec<&str> = projection
            .excluded
            .iter()
            .copied()
            .filter(|column| *column != "id")
            .collect();
        match projection.table {
            // The market's run state is the cursor triple plus its continuous
            // observation: none of it is market content.
            "aave_v3_markets" => assert_eq!(
                stamps,
                vec![
                    "last_update_block",
                    "last_update_block_hash",
                    "cursor_origin",
                    "continuous_eligibility",
                    "continuous_observed_finalized",
                    "continuous_observed_at_ms",
                ],
                "{}: only the run state is excluded from content",
                projection.table
            ),
            "aave_v3_assets" => assert_eq!(
                stamps,
                vec!["last_update_block"],
                "{}: only the run stamp is excluded from content",
                projection.table
            ),
            table => assert!(stamps.is_empty(), "{table}: no stamp column to exclude"),
        }
        for column in &declared {
            if projection.excluded.contains(&column.as_str()) {
                continue;
            }
            assert!(
                projection.sql.contains(&format!(".{column}")),
                "{}: column {column} is neither projected nor declared excluded",
                projection.table
            );
        }
        for item in select_items(projection.sql) {
            let natural_identity = item == "chain_id" || item == "category_id";
            assert!(
                natural_identity || !(item == "id" || item.ends_with("_id")),
                "{}: {item} is a surrogate reference, not a natural identity",
                projection.table
            );
        }
        for term in order_by(projection.sql).split(',') {
            let term = term.trim();
            let natural_identity = term == "m.chain_id" || term == "e.category_id";
            assert!(
                natural_identity || !(term == ".id" || term.ends_with("_id")),
                "{}: {term} is a surrogate reference, not a natural key",
                projection.table
            );
        }
    }
}

/// Every named fixture commits a natural-key oracle, and every oracle names the
/// same version, the same projection family, and its own span.
#[test]
fn every_named_fixture_has_a_committed_natural_key_oracle() {
    let mut expected: Vec<&str> = PROJECTIONS
        .iter()
        .map(|projection| projection.table)
        .collect();
    expected.sort_unstable();
    for fixture in Fixture::ALL {
        let oracle = NaturalKeyOracle::load(&oracle_path(fixture));
        assert_eq!(oracle.fixture, fixture.id());
        let produced: Vec<&str> = oracle
            .tables
            .iter()
            .map(|table| table.table.as_str())
            .collect();
        assert_eq!(
            produced,
            expected,
            "{}: the oracle covers every projection",
            fixture.id()
        );
        for table in &oracle.tables {
            assert_eq!(
                table.digest.len(),
                64,
                "{}: {} digests as lowercase hex",
                fixture.id(),
                table.table
            );
        }
        let (_, to) = fixture.span();
        assert_eq!(oracle.terminal.number, to);
        assert_eq!(
            oracle.market.last_update_block,
            Some(i64::try_from(to).unwrap())
        );
    }
}

// ── the old pipeline at several commit granularities ─────────────────────

/// The frozen seed the arms are copied from: ONE seeded DB file per fixture. The
/// one-chunk baseline arm runs it untouched; every reduced-span arm moves the
/// copy's cursor first (`point_seed_at_the_arm_cursor`).
fn copied_seed(seed: &Path, dir: &Path, name: &str) -> PathBuf {
    let path = dir.join(format!("{name}.db"));
    std::fs::copy(seed, &path)
        .unwrap_or_else(|error| panic!("copy the seeded DB to {}: {error}", path.display()));
    path
}

/// The committed capture re-sliced for a different commit granularity.
///
/// A recorded `eth_getLogs` answer is the span's logs for one pass, so a request for
/// a SUB-RANGE is that answer's own logs inside the range: the same chain, the
/// same pass, a narrower window. Recorded headers are indexed for every height the
/// corpus names (a header's own height, and the parent height its parentHash
/// names). A height neither names gets a fixture-synthesized identity — the same
/// deliberate synthesis its pre-span cursor needs — and
/// the returned list names those heights, so a test can assert exactly which chain
/// facts the committed corpus cannot state.
#[expect(clippy::too_many_lines)]
fn resliced_cassette(
    fixture: Fixture,
    cassette: &Cassette,
    ranges: &[(u64, u64)],
) -> (Cassette, Vec<u64>) {
    let (from, to) = fixture.span();
    let mut named: std::collections::BTreeMap<u64, String> = std::collections::BTreeMap::new();
    for (key, entry) in &cassette.entries {
        let Ok(request) = serde_json::from_str::<Value>(key) else {
            continue;
        };
        if request.get(0).and_then(Value::as_str) != Some("eth_getBlockByNumber") {
            continue;
        }
        let CassetteResponse::Success { result } = &entry.response else {
            continue;
        };
        let Some(number) = result
            .get("number")
            .and_then(Value::as_str)
            .and_then(|number| number.parse::<u64>().ok())
        else {
            continue;
        };
        named.insert(
            number,
            result["hash"]
                .as_str()
                .expect("a recorded header states its hash")
                .to_string(),
        );
        if let Some(parent) = number.checked_sub(1) {
            named.insert(
                parent,
                result["parentHash"]
                    .as_str()
                    .expect("a recorded header states its parent")
                    .to_string(),
            );
        }
    }

    let synthesize = |number: u64| -> String {
        hex_of(keccak256(format!(
            "{}:derived-block:{number}",
            fixture.id()
        )))
    };
    let heights: Vec<u64> = (from.saturating_sub(1)..=to).collect();
    let synthesized: Vec<u64> = heights
        .iter()
        .copied()
        .filter(|number| !named.contains_key(number))
        .collect();
    let chain: std::collections::BTreeMap<u64, String> = heights
        .iter()
        .map(|number| {
            (
                *number,
                named
                    .get(number)
                    .cloned()
                    .unwrap_or_else(|| synthesize(*number)),
            )
        })
        .collect();
    let hash_of = |number: u64| -> String {
        chain
            .get(&number)
            .cloned()
            .unwrap_or_else(|| synthesize(number))
    };

    let mut out = cassette.clone();
    for number in &heights {
        let response = CassetteResponse::Success {
            result: json!({
                "hash": hash_of(*number),
                "number": number.to_string(),
                "parentHash": hash_of(number.saturating_sub(1)),
            }),
        };
        out.entries
            .entry(entry_key(
                "eth_getBlockByNumber",
                &json!([number.to_string(), false]),
            ))
            .or_insert(CassetteEntry {
                digest: entry_digest(&response),
                response,
            });
    }

    let mut additions: Vec<(String, CassetteEntry)> = Vec::new();
    for (range_from, range_to) in ranges {
        for (key, entry) in &cassette.entries {
            let Ok(request) = serde_json::from_str::<Value>(key) else {
                continue;
            };
            if request.get(0).and_then(Value::as_str) != Some("eth_getLogs") {
                continue;
            }
            let CassetteResponse::Success { result } = &entry.response else {
                continue;
            };
            let Some(logs) = result.as_array() else {
                continue;
            };
            let mut filter = request[1][0].clone();
            filter["fromBlock"] = json!(range_from.to_string());
            filter["toBlock"] = json!(range_to.to_string());
            let logs: Vec<Value> = logs
                .iter()
                .filter(|log| {
                    log["blockNumber"]
                        .as_str()
                        .and_then(|block| block.parse::<u64>().ok())
                        .is_some_and(|block| block >= *range_from && block <= *range_to)
                })
                .cloned()
                .collect();
            let response = CassetteResponse::Success {
                result: Value::Array(logs),
            };
            additions.push((
                entry_key("eth_getLogs", &json!([filter])),
                CassetteEntry {
                    digest: entry_digest(&response),
                    response,
                },
            ));
        }
    }
    out.entries.extend(additions);
    (out, synthesized)
}

fn open_seeded(path: &Path) -> FixtureDb {
    FixtureDb::open_for_writes(path)
        .unwrap_or_else(|error| panic!("reopen the arm's DB at {}: {error}", path.display()))
        .0
}

// ── the oracle's own mutation probes ──────────────────────────────────────

/// The tables whose digest differs between two landings, for a refusal that names
/// the family rather than merely detecting a difference.
fn moved_tables<'a>(left: &'a NaturalKeyOracle, right: &'a NaturalKeyOracle) -> Vec<&'a str> {
    left.tables
        .iter()
        .zip(&right.tables)
        .filter(|(left, right)| left.digest != right.digest)
        .map(|(left, _)| left.table.as_str())
        .collect()
}

/// A relational CONTENT change moves exactly the table that carries it, while
/// every other table's digest and every row count stay put.
#[test]
fn a_relational_content_change_moves_the_natural_digest() {
    let dir = TempDir::new().unwrap();
    let fixture = Fixture::Update;
    let arm = forward_one_chunk(dir.path(), fixture);
    let baseline = arm.landing.oracle.clone();
    let terminal = arm.terminal;

    {
        let conn = arm.db.lock();
        let changed = conn
            .execute(
                "UPDATE aave_v3_users SET gho_discount = gho_discount + 1 \
                 WHERE id = (SELECT MIN(id) FROM aave_v3_users)",
                [],
            )
            .unwrap();
        assert_eq!(changed, 1, "the fixture settles at least one user");
    }
    let after_discount = natural_key_oracle(&arm.db, fixture, terminal);
    assert_eq!(
        moved_tables(&baseline, &after_discount),
        vec!["aave_v3_users"],
        "{}: the discount column moves the users family and nothing else",
        fixture.id()
    );
    assert_eq!(after_discount.market, baseline.market);
    assert_eq!(after_discount.terminal, baseline.terminal);

    {
        let conn = arm.db.lock();
        let changed = conn
            .execute(
                "UPDATE aave_v3_collateral_positions SET last_index = '1' \
                 WHERE id = (SELECT MIN(id) FROM aave_v3_collateral_positions)",
                [],
            )
            .unwrap();
        assert_eq!(changed, 1, "the fixture settles at least one position");
    }
    let after_position = natural_key_oracle(&arm.db, fixture, terminal);
    assert_eq!(
        moved_tables(&after_discount, &after_position),
        vec!["aave_v3_collateral_positions"],
        "{}: a position field moves the position family and nothing else",
        fixture.id()
    );
    for (left, right) in after_position.tables.iter().zip(&after_discount.tables) {
        if left.table == "aave_v3_collateral_positions" {
            continue;
        }
        assert_eq!(
            (left.table.as_str(), left.rows, left.digest.as_str()),
            (right.table.as_str(), right.rows, right.digest.as_str()),
            "{}: row counts stay put",
            fixture.id()
        );
    }
}

/// The run stamps are OUTSIDE table content: advancing the market's and the
/// assets' `last_update_block` leaves every table digest alone, while the carried
/// market stamp moves — the stamp is compared, not hashed.
#[test]
fn a_stamp_only_change_moves_only_the_carried_market_stamp() {
    let dir = TempDir::new().unwrap();
    let fixture = Fixture::Update;
    let arm = forward_one_chunk(dir.path(), fixture);
    let baseline = arm.landing.oracle.clone();
    let terminal = arm.terminal;
    let stamped = baseline
        .market
        .last_update_block
        .expect("the run stamped the market");

    {
        let conn = arm.db.lock();
        let markets = conn
            .execute(
                "UPDATE aave_v3_markets SET last_update_block = last_update_block + 100 \
                 WHERE id = ?1",
                rusqlite::params![MARKET_ID],
            )
            .unwrap();
        assert_eq!(markets, 1);
        conn.execute(
            "UPDATE aave_v3_assets SET last_update_block = COALESCE(last_update_block, 0) + 100",
            [],
        )
        .unwrap();
    }
    let mutated = natural_key_oracle(&arm.db, fixture, terminal);
    assert_eq!(
        mutated.tables,
        baseline.tables,
        "{}: the excluded stamps never reach a table content hash",
        fixture.id()
    );
    assert_eq!(
        mutated.market.last_update_block,
        Some(stamped + 100),
        "{}: the carried market stamp moves",
        fixture.id()
    );
    assert_ne!(mutated.market, baseline.market);
    assert_eq!(mutated.terminal, baseline.terminal);
}

// ── the forward arm's own mutation probes ─────────────────────────────────

/// The forward arm's stream comparison detects a DELTA mutation and attributes it
/// to the exact source position: the mutated delta's transaction, block, and
/// block-wide log index. The deltas compared here are the forward driver's own
/// landed observer stream, not a fixture stand-in.
#[test]
fn a_forward_arm_delta_mutation_is_detected_at_its_source_position() {
    let dir = TempDir::new().unwrap();
    let fixture = Fixture::Update;
    let arm = forward_one_chunk(dir.path(), fixture);
    assert_eq!(
        arm.landing.stream,
        committed_delta_stream(fixture),
        "{}: the unmutated forward stream is the committed one",
        fixture.id()
    );

    let deltas = arm.landing.deltas.clone();
    let target = deltas
        .iter()
        .position(|delta| matches!(delta.effect(), DeltaEffect::ScaledBalance { .. }))
        .expect("the span reduces a scaled-balance delta");
    let source = deltas[target].source();
    let DeltaEffect::ScaledBalance {
        subject,
        balance_delta,
        index,
    } = deltas[target].effect().clone()
    else {
        unreachable!("selected above");
    };
    let mut mutated = deltas.clone();
    mutated[target] = CanonicalDelta::new(
        source,
        deltas[target].generation(),
        DeltaEffect::ScaledBalance {
            subject,
            balance_delta: balance_delta + I256::try_from(1_i64).unwrap(),
            index,
        },
    );

    let mismatch = compare_streams(&deltas, &mutated)
        .expect_err("a forward stream with one mutated delta cannot agree");
    assert_eq!(
        mismatch.index, target,
        "the refusal names the delta's ordinal"
    );
    assert_eq!(
        mismatch.expected_source, mismatch.produced_source,
        "the mutation moved the effect, not the position"
    );
    assert!(
        mismatch
            .produced_source
            .contains(&hex_of(*source.tx().hash())),
        "the refusal names the mutated delta's transaction: {mismatch}"
    );
    assert!(
        mismatch
            .produced_source
            .contains(&format!("block {} ", source.tx().anchor().number())),
        "the refusal names the mutated delta's block: {mismatch}"
    );
    assert!(
        mismatch
            .produced_source
            .contains(&format!("log {}", source.index())),
        "the refusal names the mutated delta's log index: {mismatch}"
    );
}

/// The forward arm's natural-key landing detects a RELATIONAL mutation exactly as
/// the old pipeline's does: a discount column move touches the users family and
/// nothing else, while the row counts, the carried stamp, and the terminal anchor
/// stay put.
#[test]
fn a_forward_arm_relational_mutation_moves_its_natural_digest() {
    let dir = TempDir::new().unwrap();
    let fixture = Fixture::Update;
    let arm = forward_one_chunk(dir.path(), fixture);
    let baseline = arm.landing.oracle.clone();
    assert_eq!(
        baseline,
        NaturalKeyOracle::load(&oracle_path(fixture)),
        "{}: the probe's baseline is the committed oracle",
        fixture.id()
    );

    {
        let conn = arm.db.lock();
        let changed = conn
            .execute(
                "UPDATE aave_v3_users SET gho_discount = gho_discount + 1 \
                 WHERE id = (SELECT MIN(id) FROM aave_v3_users)",
                [],
            )
            .unwrap();
        assert_eq!(changed, 1, "the fixture settles at least one user");
    }
    let mutated = natural_key_oracle(&arm.db, fixture, arm.terminal);
    assert_eq!(
        moved_tables(&baseline, &mutated),
        vec!["aave_v3_users"],
        "{}: the discount column moves the users family and nothing else",
        fixture.id()
    );
    assert_eq!(mutated.market, baseline.market);
    assert_eq!(mutated.terminal, baseline.terminal);
    assert_ne!(mutated, baseline);
}

// ── the continuous block engine's parity with the forward chunk ───────────
//
// The continuous engine commits one block at a time through `ContinuousChunkTx`,
// where the catch-up commits a RANGE at a time through `CatchUpChunkTx`. Both
// resolve the same chain facts through the same chunk pipeline, so both must
// produce the same canonical delta encodings and settle the same relational
// rows. These arms prove exactly that, byte for byte: the forward arm commits
// the span in ranges, the continuous arm commits it block by block, and the two
// landings are compared directly — no golden stands between them.

use std::ops::RangeInclusive;

use alloy::network::Ethereum;
use alloy::providers::Provider;

use degenbot_aave::updater::{
    run_aave_catch_up, CatchUpSpec, CheckpointCadence, ContinuousBlockEngine, ContinuousEngineSpec,
    NoProgress,
};
use degenbot_core::runtime::get_runtime;
use degenbot_db::read_session::Observation;
use degenbot_db::sync::{
    Mode, ProjectionWriterGuard, ResumeVerdict, RunStart, StartingWriter, StartupObservation,
    StartupOutcome,
};
use degenbot_rpc::chain_evidence::resolve_anchor_at;
use degenbot_rpc::observation::AlloyObservationProvider;

const CONTINUOUS_CADENCE: u64 = 2;

/// The chunk ranges a `chunk_size`-wide forward run requests over `from..=to`.
fn chunk_ranges(from: u64, to: u64, chunk_size: u64) -> Vec<(u64, u64)> {
    let mut ranges = Vec::new();
    let mut start = from;
    while start <= to {
        let end = to.min(start + chunk_size - 1);
        ranges.push((start, end));
        start = end.saturating_add(1);
    }
    ranges
}

/// The committed capture re-sliced so a ONE-BLOCK request answers one block's
/// logs, plus the header every height the span and its baseline name.
fn per_block_capture(fixture: Fixture, from: u64, to: u64) -> Cassette {
    let ranges: Vec<(u64, u64)> = (from..=to).map(|number| (number, number)).collect();
    let (resliced, _synthesized) = resliced_cassette(fixture, &fixture.cassette(), &ranges);
    resliced
}

/// The capture with the two tag reads a continuous run's observation needs: the
/// finalized baseline the catch-up must reach, and a latest head above it.
fn with_head_pair(fixture: Fixture, cassette: &Cassette, finalized: u64, latest: u64) -> Cassette {
    let mut out = cassette.clone();
    for (tag, number) in [("finalized", finalized), ("latest", latest)] {
        let response = CassetteResponse::Success {
            result: tagged_block(fixture, number),
        };
        out.entries.insert(
            entry_key("eth_getBlockByNumber", &json!([tag, false])),
            CassetteEntry {
                digest: entry_digest(&response),
                response,
            },
        );
    }
    out
}

/// The anchor the arm's own ledger states for `number`: the fixture's fact, never a
/// synthesized value.
fn committed_anchor(cassette: &Cassette, number: u64) -> ChainAnchor {
    let provider = CassetteReplayTransport::new(cassette.clone()).as_alloy_provider();
    get_runtime()
        .block_on(resolve_anchor_at(&provider, number))
        .unwrap_or_else(|error| panic!("the arm's ledger serves block {number}: {error}"))
}

/// One fixture span driven through the forward capability in ranges of
/// `chunk_size` blocks.
struct ForwardSpan {
    report: ContinuousSyncReport,
    landing: Landing,
}

fn forward_several_chunks(dir: &Path, fixture: Fixture, chunk_size: u64) -> ForwardSpan {
    let (from, to) = fixture.span();
    let seed = {
        let (db, path) = fixture.prepare(dir, "forward-several-seed");
        drop(db);
        path
    };
    let (headers, _synthesized) = resliced_cassette(
        fixture,
        &fixture.cassette(),
        &chunk_ranges(from, to, chunk_size),
    );
    let cassette = with_tagged_ceiling(fixture, &headers, to);
    let (db, path) = forward_seed(&seed, dir, "forward-several");
    let _claimed = point_seed_forward(&db, &cassette, from - 1);
    let (result, chunks, _transport) = run_forward_span(&db, &cassette, to, chunk_size, None);
    let report = result
        .unwrap_or_else(|error| panic!("{}: the forward span commits: {error}", fixture.id()));
    let terminal = committed_anchor(&cassette, to);
    let landing = landing_of(&db, &chunks, fixture, terminal);
    drop(db);
    let _ = path;
    ForwardSpan { report, landing }
}

/// One continuous arm's substrate: a copy of the fixture's seed whose stored
/// forward cursor names the block before the span, and the ledger that states
/// one block at a time.
struct ContinuousArm {
    db: FixtureDb,
    path: PathBuf,
    /// The arm's own ledger, kept whole so a test can state the answers one
    /// attempt reads differently from the next.
    cassette: Cassette,
}

impl ContinuousArm {
    fn new(dir: &Path, fixture: Fixture, name: &str) -> Self {
        Self::with_entries(dir, fixture, name, Vec::new())
    }

    /// The arm over the capture extended with the answers the corpus does not
    /// carry (the verification reads a gate issues at its own anchor).
    fn with_entries(
        dir: &Path,
        fixture: Fixture,
        name: &str,
        entries: Vec<(String, CassetteEntry)>,
    ) -> Self {
        let (from, to) = fixture.span();
        let seed = {
            let (db, path) = fixture.prepare(dir, &format!("{name}-seed"));
            drop(db);
            path
        };
        let cassette = with_head_pair(
            fixture,
            &per_block_capture(fixture, from, to),
            from - 1,
            to + DEFAULT_REORG_HORIZON + 10,
        );
        let (db, path) = forward_seed(&seed, dir, name);
        let _claimed = point_seed_forward(&db, &cassette, from - 1);
        let mut cassette = cassette;
        cassette.entries.extend(entries);
        Self { db, path, cassette }
    }

    /// The arm's ledger with `entries` stated over it: one attempt's answers.
    fn ledger(&self, entries: Vec<(String, CassetteEntry)>) -> Cassette {
        let mut cassette = self.cassette.clone();
        cassette.entries.extend(entries);
        cassette
    }

    fn observation(&self) -> Observation {
        let provider = CassetteReplayTransport::new(self.cassette.clone()).as_alloy_provider();
        get_runtime()
            .block_on(Observation::acquire(&AlloyObservationProvider::new(
                provider,
            )))
            .expect("the arm's ledger states the head pair")
    }

    fn anchor(&self, number: u64) -> ChainAnchor {
        let provider = CassetteReplayTransport::new(self.cassette.clone()).as_alloy_provider();
        get_runtime()
            .block_on(resolve_anchor_at(&provider, number))
            .unwrap_or_else(|error| panic!("the arm's ledger serves block {number}: {error}"))
    }

    fn erased(&self) -> Arc<dyn Provider<Ethereum>> {
        self.provider_over(Vec::new())
    }

    /// The erased provider over the arm's ledger with `entries` stated over it.
    fn provider_over(&self, entries: Vec<(String, CassetteEntry)>) -> Arc<dyn Provider<Ethereum>> {
        CassetteReplayTransport::new(self.ledger(entries))
            .as_alloy_provider()
            .provider_arc()
    }

    /// Every stored position row's `(table, id, balance)`, ordered: the relational
    /// state a block's apply moves.
    fn position_snapshot(&self) -> Vec<(String, i64, String)> {
        let conn = self.db.lock();
        let mut rows = Vec::new();
        for table in ["aave_v3_collateral_positions", "aave_v3_debt_positions"] {
            let mut statement = conn
                .prepare(&format!("SELECT id, balance FROM {table} ORDER BY id"))
                .unwrap();
            let held: Vec<(i64, String)> = statement
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            for (id, balance) in held {
                rows.push((table.to_string(), id, balance));
            }
        }
        rows
    }

    /// The registry record's committed cursor for this market.
    fn registry_cursor(&self) -> Option<i64> {
        let key = ProjectionId::aave_market(&self.path, MARKET_ID)
            .unwrap()
            .key();
        self.db
            .lock()
            .query_row(
                "SELECT cursor FROM updater_run_registry WHERE projection_key = ?1",
                rusqlite::params![key],
                |row| row.get(0),
            )
            .ok()
            .flatten()
    }

    /// The stored continuous branch cursor's `(block_number, block_hash)` pair.
    fn branch_cursor(&self) -> Option<(i64, String)> {
        self.db
            .lock()
            .query_row(
                "SELECT block_number, block_hash FROM aave_v3_continuous_cursor \
                 WHERE market_id = ?1",
                rusqlite::params![MARKET_ID],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .ok()
    }

    /// The market's committed numeric stamp.
    fn stamp(&self) -> Option<i64> {
        self.db
            .lock()
            .query_row(
                "SELECT last_update_block FROM aave_v3_markets WHERE id = ?1",
                rusqlite::params![MARKET_ID],
                |row| row.get(0),
            )
            .unwrap()
    }

    /// The market's retained checkpoint heights, ascending.
    fn checkpoint_heights(&self) -> Vec<i64> {
        let conn = self.db.lock();
        let mut statement = conn
            .prepare(
                "SELECT block_number FROM aave_v3_continuous_checkpoints \
                 WHERE market_id = ?1 ORDER BY block_number",
            )
            .unwrap();
        statement
            .query_map(rusqlite::params![MARKET_ID], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    fn count(&self, table: &str, market_scoped: bool) -> i64 {
        let conn = self.db.lock();
        let sql = if market_scoped {
            format!("SELECT COUNT(*) FROM {table} WHERE market_id = ?1")
        } else {
            format!("SELECT COUNT(*) FROM {table}")
        };
        conn.query_row(&sql, rusqlite::params![MARKET_ID], |row| row.get(0))
            .unwrap()
    }
}

/// What one continuous session applied.
#[derive(Debug)]
struct Session {
    deltas: Vec<CanonicalDelta>,
    progress: Vec<AaveChunkProgress>,
    terminal: Option<ChainAnchor>,
}

/// One continuous session over an already-stated arm: the startup classification
/// the market's stored state admits, the journal-free catch-up to its baseline
/// when it needs one, and one block at a time through the engine. `between`
/// states facts between blocks, before the next block's transaction.
#[expect(clippy::result_large_err)]
fn continuous_session(
    arm: &ContinuousArm,
    fixture: Fixture,
    range: RangeInclusive<u64>,
    cadence: u64,
    verify: VerifyPolicy,
    between: impl FnMut(&rusqlite::Connection, u64),
) -> Result<Session, RunError> {
    continuous_session_over(arm, fixture, range, cadence, verify, arm.erased(), between)
}

#[expect(
    clippy::too_many_lines,
    clippy::panic_in_result_fn,
    clippy::needless_pass_by_value
)]
#[expect(clippy::result_large_err)]
fn continuous_session_over(
    arm: &ContinuousArm,
    fixture: Fixture,
    range: RangeInclusive<u64>,
    cadence: u64,
    verify: VerifyPolicy,
    provider: Arc<dyn Provider<Ethereum>>,
    mut between: impl FnMut(&rusqlite::Connection, u64),
) -> Result<Session, RunError> {
    let handle = AaveUpdaterDb::borrow_fixture(&arm.db);
    let sink = Arc::new(Collector::default());
    let registry = RunRegistry::new(&arm.path).unwrap();
    let projection = ProjectionId::aave_market(&arm.path, MARKET_ID).unwrap();
    let guard = ProjectionWriterGuard::acquire(&arm.path, &[projection]).unwrap();
    let starting = StartingWriter::acquire(
        &handle,
        &registry,
        guard,
        &RunStart {
            mode: Mode::Continuous,
            target_spec: Some("finalized".to_string()),
            family: Some("aave".to_string()),
            pending_action_resolved: false,
            now_ms: RUN_NOW_MS,
        },
    )
    .unwrap_or_else(|error| panic!("{}: the arm admits its run: {error}", fixture.id()));
    let observation = arm.observation();
    let baseline = fixture.span().0 - 1;
    let finalized = arm.anchor(baseline);
    let startup = StartupObservation::new(observation, finalized, ResumeVerdict::Canonical)
        .expect("the finalized anchor is the watermark's own block");
    let writer = match starting
        .start(startup, RUN_NOW_MS)
        .unwrap_or_else(|refusal| {
            panic!(
                "{}: the arm classifies its run: {}",
                fixture.id(),
                refusal.error()
            )
        }) {
        StartupOutcome::CatchUp(writer) => {
            run_aave_catch_up(
                &handle,
                writer,
                CatchUpSpec {
                    chunk_size: 1,
                    max_block_range: 10_000,
                    max_chunks: None,
                    verify: VerifyPolicy::default(),
                    cancel: Arc::new(AtomicBool::new(false)),
                    progress: Arc::new(NoProgress),
                    provider: Arc::clone(&provider),
                    now_ms: RUN_NOW_MS,
                    stop: None,
                },
            )
            .unwrap_or_else(|refusal| {
                panic!(
                    "{}: the arm reaches its baseline: {}",
                    fixture.id(),
                    refusal.error()
                )
            })
            .baseline()
            .expect("the arm reaches its baseline")
            .writer
        }
        StartupOutcome::Continuous(writer) => writer,
        StartupOutcome::Stopped(stop) => {
            panic!(
                "{}: the arm's stored state classifies: {stop:?}",
                fixture.id()
            )
        }
    };
    let mut engine = get_runtime()
        .block_on(ContinuousBlockEngine::new(
            &handle,
            writer,
            ContinuousEngineSpec {
                max_block_range: 10_000,
                verify,
                cadence: CheckpointCadence::every(cadence).expect("a nonzero cadence"),
                limits: degenbot_db::sync::EvidenceLimits::DEFAULT,
                progress: sink.clone(),
                provider: Arc::clone(&provider),
                now_ms: RUN_NOW_MS,
            },
        ))
        .unwrap_or_else(|error| panic!("{}: the arm opens its engine: {error}", fixture.id()));
    let mut deltas: Vec<CanonicalDelta> = Vec::new();
    let mut terminal = None;
    for number in range {
        between(&arm.db.lock(), number);
        let anchor = arm.anchor(number);
        let report = get_runtime()
            .block_on(engine.process_block(anchor, observation))
            .inspect_err(|_error| {
                let _ = (fixture.id(), number);
            })?
            .committed()
            .unwrap_or_else(|| {
                panic!(
                    "{}: the candidate block {number} commits inside the run's evidence policy",
                    fixture.id()
                )
            });
        deltas.extend(report.deltas);
        terminal = Some(anchor);
    }
    engine
        .finish(
            degenbot_db::sync::StopReason::AdministrativeStop,
            None,
            RUN_NOW_MS,
        )
        .unwrap_or_else(|error| {
            panic!(
                "{}: the arm records its terminal outcome: {error}",
                fixture.id()
            )
        });
    Ok(Session {
        deltas,
        progress: sink.take(),
        terminal,
    })
}

/// The clock every continuous arm states its registry writes against.
const RUN_NOW_MS: i64 = 1_000;

fn arm_span(fixture: Fixture) -> RangeInclusive<u64> {
    let (from, to) = fixture.span();
    from..=to
}

#[test]
fn the_continuous_engine_settles_the_same_deltas_and_relations_as_the_backfill() {
    for fixture in [Fixture::Update, Fixture::Config] {
        let dir = TempDir::new().unwrap();
        let forward = forward_several_chunks(dir.path(), fixture, 1);
        let arm = ContinuousArm::new(dir.path(), fixture, "continuous-several");
        let session = continuous_session(
            &arm,
            fixture,
            arm_span(fixture),
            CONTINUOUS_CADENCE,
            VerifyPolicy::default(),
            |_, _| {},
        )
        .unwrap_or_else(|error| panic!("{}: the continuous span commits: {error}", fixture.id()));

        assert!(
            forward.report.chunks_committed > 1,
            "{}: the forward arm commits the span in several chunks",
            fixture.id()
        );
        assert_eq!(
            session.progress.len(),
            usize::try_from(fixture.span().1 - fixture.span().0 + 1).unwrap(),
            "{}: the continuous arm commits one frame per block",
            fixture.id()
        );
        assert_eq!(
            session.deltas.len(),
            forward.landing.deltas.len(),
            "{}: the same chain facts reduce to the same deltas",
            fixture.id()
        );
        compare_streams(&forward.landing.deltas, &session.deltas)
            .unwrap_or_else(|mismatch| panic!("{}: {mismatch}", fixture.id()));

        let encoded: Vec<String> = session.deltas.iter().map(CanonicalDelta::encode).collect();
        assert_eq!(
            format!("{}.", encoded.join("\n")) + "\n",
            forward.landing.stream,
            "{}: the two capabilities encode one byte-identical delta stream",
            fixture.id()
        );

        let terminal = session
            .terminal
            .unwrap_or_else(|| panic!("{}: the arm commits its span", fixture.id()));
        let continuous_oracle = natural_key_oracle(&arm.db, fixture, terminal);
        assert_eq!(
            continuous_oracle,
            forward.landing.oracle,
            "{}: one natural-key relational landing, with the market stamp carried beside it",
            fixture.id()
        );
        assert_eq!(
            continuous_oracle.market.last_update_block,
            Some(i64::try_from(fixture.span().1).unwrap()),
            "{}: the continuous run advances the market stamp to the span end",
            fixture.id()
        );
        assert_eq!(
            arm.count("aave_v3_continuous_frames", true),
            i64::try_from(fixture.span().1 - fixture.span().0 + 1).unwrap(),
            "{}: one frame per block, empty blocks included",
            fixture.id()
        );
        let retained_checkpoints = arm.checkpoint_heights();
        assert!(
            (1..=2).contains(&retained_checkpoints.len()),
            "{}: the reaper retains the recovery base and at most one newer checkpoint, \
             found {retained_checkpoints:?}",
            fixture.id()
        );
        let newest_boundary = (fixture.span().0..=fixture.span().1)
            .rev()
            .find(|number| number % CONTINUOUS_CADENCE == 0);
        assert_eq!(
            retained_checkpoints.last().copied(),
            newest_boundary.and_then(|boundary| i64::try_from(boundary).ok()),
            "{}: the newest retained checkpoint is the last cadence boundary the span reached",
            fixture.id()
        );
    }
}

#[test]
fn the_continuous_engine_matches_the_one_chunk_backfill_on_a_single_block_span() {
    let fixture = Fixture::FirstMint;
    let dir = TempDir::new().unwrap();
    let forward = forward_several_chunks(dir.path(), fixture, 1);
    let arm = ContinuousArm::new(dir.path(), fixture, "continuous-one-block");
    let session = continuous_session(
        &arm,
        fixture,
        arm_span(fixture),
        1,
        VerifyPolicy::default(),
        |_, _| {},
    )
    .unwrap_or_else(|error| panic!("the single-block span commits: {error}"));

    assert_eq!(forward.report.chunks_committed, 1);
    assert_eq!(session.progress.len(), 1);
    compare_streams(&forward.landing.deltas, &session.deltas)
        .unwrap_or_else(|mismatch| panic!("{mismatch}"));
    let terminal = session.terminal.expect("the arm commits its block");
    assert_eq!(
        natural_key_oracle(&arm.db, fixture, terminal),
        forward.landing.oracle,
        "the single block lands the same relations through either capability"
    );

    // The block's checkpoint streams the rows the apply wrote, after the
    // zero-balance cleanup, at the block's own anchor.
    let (payload, height, hash) = {
        let conn = arm.db.lock();
        conn.query_row(
            "SELECT checkpoint_payload, block_number, block_hash \
             FROM aave_v3_continuous_checkpoints WHERE market_id = ?1 \
             ORDER BY block_number DESC LIMIT 1",
            rusqlite::params![MARKET_ID],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )
        .unwrap()
    };
    assert_eq!(height, i64::try_from(fixture.span().1).unwrap());
    assert_eq!(hash, hex_of(*terminal.hash()));
    let document: Value = serde_json::from_str(&payload).expect("a checkpoint payload is JSON");
    let tables = document["tables"]
        .as_array()
        .expect("a checkpoint payload carries its tables");
    for (name, count_sql) in [
        (
            "aave_v3_users",
            "SELECT COUNT(*) FROM aave_v3_users WHERE market_id = ?1",
        ),
        (
            "aave_v3_collateral_positions",
            "SELECT COUNT(*) FROM aave_v3_collateral_positions WHERE user_id IN \
             (SELECT id FROM aave_v3_users WHERE market_id = ?1)",
        ),
        (
            "aave_v3_debt_positions",
            "SELECT COUNT(*) FROM aave_v3_debt_positions WHERE user_id IN \
             (SELECT id FROM aave_v3_users WHERE market_id = ?1)",
        ),
    ] {
        let table = tables
            .iter()
            .find(|table| table["table"].as_str() == Some(name))
            .unwrap_or_else(|| panic!("the checkpoint covers {name}"));
        let captured = table["rows"]
            .as_array()
            .expect("a table states its rows")
            .len();
        let stored: i64 = arm
            .db
            .lock()
            .query_row(count_sql, rusqlite::params![MARKET_ID], |row| row.get(0))
            .unwrap();
        assert_eq!(
            i64::try_from(captured).unwrap(),
            stored,
            "the checkpoint at the block's anchor carried the market's {name} rows \
             after the apply and the zero-balance cleanup"
        );
    }
}

#[test]
fn a_reopened_continuous_run_lands_the_same_span() {
    let fixture = Fixture::Update;
    let (from, to) = fixture.span();
    let dir = TempDir::new().unwrap();

    let whole = ContinuousArm::new(dir.path(), fixture, "continuous-whole");
    let single = continuous_session(
        &whole,
        fixture,
        from..=to,
        CONTINUOUS_CADENCE,
        VerifyPolicy::default(),
        |_, _| {},
    )
    .unwrap_or_else(|error| panic!("the single-session span commits: {error}"));

    let split = ContinuousArm::new(dir.path(), fixture, "continuous-split");
    let mid = from + (to - from) / 2;
    let first = continuous_session(
        &split,
        fixture,
        from..=mid,
        CONTINUOUS_CADENCE,
        VerifyPolicy::default(),
        |_, _| {},
    )
    .unwrap_or_else(|error| panic!("the first session commits its half: {error}"));
    let second = continuous_session(
        &split,
        fixture,
        mid + 1..=to,
        CONTINUOUS_CADENCE,
        VerifyPolicy::default(),
        |_, _| {},
    )
    .unwrap_or_else(|error| panic!("the reopened session resumes the branch: {error}"));

    let mut deltas = first.deltas;
    deltas.extend(second.deltas);
    assert_eq!(
        deltas.len(),
        single.deltas.len(),
        "a reopened run applies the same deltas"
    );
    compare_streams(&single.deltas, &deltas)
        .unwrap_or_else(|mismatch| panic!("reopened: {mismatch}"));
    let terminal = second
        .terminal
        .expect("the reopened session commits its half");
    assert_eq!(
        natural_key_oracle(&split.db, fixture, terminal),
        natural_key_oracle(
            &whole.db,
            fixture,
            single
                .terminal
                .expect("the single session commits its span"),
        ),
        "a reopened run lands the same relations as one uninterrupted session"
    );
}

#[test]
fn a_coarser_forward_decomposition_lands_the_same_natural_relations() {
    for fixture in [Fixture::Update, Fixture::Config] {
        let dir = TempDir::new().unwrap();
        let coarse = forward_several_chunks(dir.path(), fixture, 2);
        assert!(
            coarse.report.chunks_committed > 1,
            "{}: the coarse arm commits several chunks",
            fixture.id()
        );
        let arm = ContinuousArm::new(dir.path(), fixture, "continuous-coarse");
        let session = continuous_session(
            &arm,
            fixture,
            arm_span(fixture),
            CONTINUOUS_CADENCE,
            VerifyPolicy::default(),
            |_, _| {},
        )
        .unwrap_or_else(|error| {
            panic!("{}: the block-by-block span commits: {error}", fixture.id())
        });
        let terminal = session
            .terminal
            .unwrap_or_else(|| panic!("{}: the arm commits its span", fixture.id()));
        assert_eq!(
            natural_key_oracle(&arm.db, fixture, terminal),
            coarse.landing.oracle,
            "{}: the natural-key relational landing is independent of the commit geometry",
            fixture.id()
        );
    }
}

#[test]
fn a_capture_failure_rolls_the_whole_block_back() {
    let fixture = Fixture::FirstMint;
    let (from, to) = fixture.span();
    let dir = TempDir::new().unwrap();

    let clean = ContinuousArm::new(dir.path(), fixture, "capture-clean");
    let clean_session = continuous_session(
        &clean,
        fixture,
        from..=to,
        1,
        VerifyPolicy::default(),
        |_, _| {},
    )
    .unwrap_or_else(|error| panic!("the clean block commits: {error}"));
    assert_eq!(
        clean_session
            .terminal
            .expect("the clean arm commits")
            .number(),
        to
    );
    let users_written = clean.count("aave_v3_users", true);
    assert!(users_written > 0, "the block creates a user row");

    let arm = ContinuousArm::new(dir.path(), fixture, "capture-failure");
    assert_eq!(arm.count("aave_v3_users", true), 0);
    let error = continuous_session(
        &arm,
        fixture,
        from..=to,
        1,
        VerifyPolicy::default(),
        |conn, number| {
            if number != to {
                return;
            }
            let changed = conn
                .execute(
                    "UPDATE aave_v3_markets SET active = 1.5 WHERE id = ?1",
                    rusqlite::params![MARKET_ID],
                )
                .unwrap();
            assert_eq!(changed, 1, "the arm states a cell the codec cannot encode");
        },
    )
    .expect_err("a checkpoint the codec cannot encode refuses the block");
    assert!(
        matches!(error, RunError::ContinuousCheckpoint(_)),
        "the refusal is the capture's own: {error}"
    );

    let balances = |arm: &ContinuousArm| -> Vec<String> {
        let conn = arm.db.lock();
        let mut stored = Vec::new();
        for sql in [
            "SELECT c.balance FROM aave_v3_collateral_positions c \
             JOIN aave_v3_users u ON u.id = c.user_id WHERE u.market_id = ?1",
            "SELECT d.balance FROM aave_v3_debt_positions d \
             JOIN aave_v3_users u ON u.id = d.user_id WHERE u.market_id = ?1",
        ] {
            let mut statement = conn.prepare(sql).unwrap();
            let rows: Vec<String> = statement
                .query_map(rusqlite::params![MARKET_ID], |row| row.get(0))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            stored.extend(rows);
        }
        stored
    };
    assert!(
        balances(&clean).iter().any(|balance| balance != "0"),
        "the block's own apply moves a balance"
    );
    assert!(
        balances(&arm).iter().all(|balance| balance == "0"),
        "the balances the refused block's apply wrote rolled back with its capture: {:?}",
        balances(&arm)
    );
    assert_eq!(arm.count("aave_v3_continuous_frames", true), 0);
    assert_eq!(arm.count("aave_v3_continuous_deltas", true), 0);
    assert_eq!(
        arm.count("aave_v3_continuous_checkpoints", true),
        1,
        "only the baseline's checkpoint is retained"
    );
    assert_eq!(arm.stamp(), Some(i64::try_from(from - 1).unwrap()));
    assert_eq!(
        arm.branch_cursor(),
        Some((
            i64::try_from(from - 1).unwrap(),
            hex_of(*arm.anchor(from - 1).hash())
        ))
    );
}

/// One stored position the touched gate compares, with the chain answers the
/// committed corpus does not carry for these spans.
struct TouchedRow {
    token: alloy::primitives::Address,
    user: alloy::primitives::Address,
    balance: String,
    last_index: String,
}

/// The market's stored positions, as the ledger's truth answers state them.
fn stored_positions(arm: &ContinuousArm) -> Vec<TouchedRow> {
    let conn = arm.db.lock();
    let mut rows = Vec::new();
    for (table, token_column) in [
        ("aave_v3_collateral_positions", "a_token_id"),
        ("aave_v3_debt_positions", "v_token_id"),
    ] {
        let mut statement = conn
            .prepare(&format!(
                "SELECT t.address, u.address, p.balance, p.last_index \
                 FROM {table} p \
                 JOIN aave_v3_users u ON u.id = p.user_id \
                 JOIN aave_v3_assets a ON a.id = p.asset_id \
                 JOIN erc20_tokens t ON t.id = a.{token_column} \
                 WHERE u.market_id = ?1"
            ))
            .unwrap();
        let held: Vec<(String, String, String, String)> = statement
            .query_map(rusqlite::params![MARKET_ID], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        for (token, user, balance, last_index) in held {
            rows.push(TouchedRow {
                token: token.parse().expect("a stored token address parses"),
                user: user.parse().expect("a stored user address parses"),
                balance,
                last_index,
            });
        }
    }
    rows
}

/// The market's users and every reserve leg's token, in the order the ledger
/// states them: the address pairs a touched gate can ask about.
fn market_legs(
    arm: &ContinuousArm,
) -> (
    Vec<alloy::primitives::Address>,
    Vec<(alloy::primitives::Address, String)>,
) {
    let conn = arm.db.lock();
    let mut users = Vec::new();
    let mut tokens = Vec::new();
    let mut statement = conn
        .prepare("SELECT address FROM aave_v3_users WHERE market_id = ?1 ORDER BY address")
        .unwrap();
    for address in statement
        .query_map(rusqlite::params![MARKET_ID], |row| row.get::<_, String>(0))
        .unwrap()
    {
        users.push(
            address
                .unwrap()
                .parse()
                .expect("a stored user address parses"),
        );
    }
    let mut statement = conn
        .prepare(
            "SELECT t.address, a.liquidity_index FROM aave_v3_assets a \
             JOIN erc20_tokens t ON t.id = a.a_token_id WHERE a.market_id = ?1 \
             UNION SELECT t.address, a.borrow_index FROM aave_v3_assets a \
             JOIN erc20_tokens t ON t.id = a.v_token_id WHERE a.market_id = ?1 \
             ORDER BY 1",
        )
        .unwrap();
    for address in statement
        .query_map(rusqlite::params![MARKET_ID], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .unwrap()
    {
        let (token, index) = address.unwrap();
        tokens.push((token.parse().expect("a stored token address parses"), index));
    }
    (users, tokens)
}

/// The verification answers one block's touched gate issues at its own anchor:
/// one word per `scaledBalanceOf`/`getPreviousIndex` call and one code answer per
/// token, all hash-pinned at `anchor`. A leg the market holds answers with its
/// stored word; a leg it no longer holds answers zero, which is the chain's own
/// reading for a position no delta leaves behind.
fn truth_entries(
    rows: &[TouchedRow],
    users: &[alloy::primitives::Address],
    tokens: &[(alloy::primitives::Address, String)],
    anchor: ChainAnchor,
    lie: Option<&str>,
) -> Vec<(String, CassetteEntry)> {
    let block_id = json!({
        "blockHash": hex_of(*anchor.hash()),
        "requireCanonical": true,
    });
    let word = |decimal: &str| -> String {
        format!(
            "0x{:064x}",
            alloy::primitives::U256::from_str_radix(decimal, 10)
                .expect("a stored balance or index is a decimal word")
        )
    };
    let mut entries = Vec::new();
    let zero = "0".to_string();
    for (token, reserve_index) in tokens {
        for user in users {
            let held = rows
                .iter()
                .find(|row| row.token == *token && row.user == *user);
            for (signature, value) in [
                (
                    "scaledBalanceOf(address)",
                    lie.unwrap_or_else(|| held.map_or(&zero, |row| &row.balance)),
                ),
                (
                    "getPreviousIndex(address)",
                    held.map_or(reserve_index, |row| &row.last_index),
                ),
            ] {
                let hashed = alloy::primitives::keccak256(signature.as_bytes());
                let data = format!(
                    "0x{}{:024x}{:040x}",
                    alloy::hex::encode(&hashed[..4]),
                    0,
                    alloy::primitives::U256::from_be_slice(user.as_slice())
                );
                let params = json!([
                    {
                        "data": data,
                        "to": alloy::hex::encode_prefixed(*token),
                    },
                    block_id.clone(),
                ]);
                let response = CassetteResponse::Success {
                    result: json!(word(value)),
                };
                entries.push((
                    entry_key("eth_call", &params),
                    CassetteEntry {
                        digest: entry_digest(&response),
                        response,
                    },
                ));
            }
        }
        let params = json!([alloy::hex::encode_prefixed(*token), block_id.clone()]);
        let response = CassetteResponse::Success {
            result: json!("0x60806040"),
        };
        entries.push((
            entry_key("eth_getCode", &params),
            CassetteEntry {
                digest: entry_digest(&response),
                response,
            },
        ));
    }
    entries
}

#[test]
#[expect(clippy::too_many_lines)]
fn a_continuous_block_refuses_and_keeps_its_branch_when_its_touched_rows_diverge() {
    let fixture = Fixture::Update;
    let (from, to) = fixture.span();
    let dir = TempDir::new().unwrap();

    let learned = ContinuousArm::new(dir.path(), fixture, "verify-learned");
    let learned_session = continuous_session(
        &learned,
        fixture,
        from..=to,
        CONTINUOUS_CADENCE,
        VerifyPolicy::default(),
        |_, _| {},
    )
    .unwrap_or_else(|error| panic!("the learned span commits: {error}"));
    let mut first_touch: Vec<(u64, alloy::primitives::Address)> = Vec::new();
    let mut repeated = None;
    for progress in &learned_session.progress {
        for user in &progress.touched_user_addresses {
            if first_touch.iter().any(|(_, earlier)| earlier == user) {
                repeated = Some(progress.chunk_end);
                break;
            }
        }
        if repeated.is_some() {
            break;
        }
        for user in &progress.touched_user_addresses {
            first_touch.push((progress.chunk_end, *user));
        }
    }
    let block = repeated.expect("a user the span touches twice has a stored row");
    let applied_before = learned_session
        .progress
        .iter()
        .filter(|progress| progress.chunk_end < block)
        .map(|progress| progress.events_applied)
        .sum::<usize>();
    let captured_before = learned_session
        .progress
        .iter()
        .filter(|progress| {
            progress.chunk_end < block && progress.chunk_end % CONTINUOUS_CADENCE == 0
        })
        .count();

    // The state the gate compares against: the rows the block's own apply
    // settles, read back from the market that ran through it.
    let truth = ContinuousArm::new(dir.path(), fixture, "verify-truth");
    continuous_session(
        &truth,
        fixture,
        from..=block,
        CONTINUOUS_CADENCE,
        VerifyPolicy::default(),
        |_, _| {},
    )
    .unwrap_or_else(|error| panic!("the truth arm commits its span: {error}"));
    let rows = stored_positions(&truth);
    assert!(!rows.is_empty(), "the market holds positions to compare");
    // Every position leg a touched gate can compare at this anchor: the pairs the
    // market holds (answers read back from the arm that ran through the block) and
    // the reserve legs it no longer holds, whose chain word is zero.
    let (users, tokens) = market_legs(&truth);
    let honest = truth_entries(&rows, &users, &tokens, truth.anchor(block), None);
    // The same legs, with one word the chain cannot state: the comparison the
    // gate runs is a real one, and this is a value the block's own apply will not
    // reproduce.
    let lying = truth_entries(
        &rows,
        &users,
        &tokens,
        truth.anchor(block),
        Some("1000000000000000000000000000"),
    );
    assert_ne!(honest, lying, "the lying ledger states different words");

    let arm = ContinuousArm::new(dir.path(), fixture, "verify-diverging");
    continuous_session(
        &arm,
        fixture,
        from..=block - 1,
        CONTINUOUS_CADENCE,
        VerifyPolicy::default(),
        |_, _| {},
    )
    .unwrap_or_else(|error| panic!("the divergent arm reaches the block: {error}"));
    let rows_before = arm.position_snapshot();
    let registry_before = arm.registry_cursor();
    let error = continuous_session_over(
        &arm,
        fixture,
        block..=block,
        CONTINUOUS_CADENCE,
        VerifyPolicy {
            verify_chunk: true,
            ..VerifyPolicy::default()
        },
        arm.provider_over(lying),
        |_, _| {},
    )
    .expect_err("a touched row the chain contradicts refuses the block");
    assert!(
        matches!(error, RunError::Verification { .. }),
        "the refusal is the touched gate's own divergence: {error}"
    );

    let refused_at = i64::try_from(block - 1).unwrap();
    assert_eq!(
        arm.branch_cursor(),
        Some((refused_at, hex_of(*arm.anchor(block - 1).hash()))),
        "the refused block leaves the branch where it was"
    );
    assert_eq!(arm.stamp(), Some(refused_at));
    assert_eq!(
        arm.count("aave_v3_continuous_frames", true),
        i64::try_from(block - from).unwrap(),
        "a refused block appends no frame"
    );
    assert_eq!(
        arm.count("aave_v3_continuous_deltas", true),
        i64::try_from(applied_before).unwrap(),
        "a refused block appends no delta"
    );
    assert_eq!(
        arm.count("aave_v3_continuous_checkpoints", true),
        i64::try_from(1 + captured_before).unwrap(),
        "a refused block captures no checkpoint"
    );

    let rows_after = arm.position_snapshot();
    for held in &rows_before {
        assert!(
            rows_after.contains(held),
            "the refused block rolled {held:?} back to its pre-block balance"
        );
    }
    for added in rows_after.iter().filter(|row| !rows_before.contains(row)) {
        assert_eq!(
            added.2, "0",
            "only an interned identity survives a refusal; no applied balance does: {added:?}"
        );
    }
    assert_eq!(
        arm.registry_cursor(),
        registry_before,
        "the run status the refused block would have mirrored did not move"
    );
    let retried = continuous_session_over(
        &arm,
        fixture,
        block..=block,
        CONTINUOUS_CADENCE,
        VerifyPolicy {
            verify_chunk: true,
            ..VerifyPolicy::default()
        },
        arm.provider_over(honest),
        |_, _| {},
    )
    .unwrap_or_else(|error| panic!("the corrected retry commits the same block: {error:?}"));
    assert_eq!(
        retried.terminal.expect("the retry commits").number(),
        block,
        "the retry extends the branch the refusal preserved"
    );
}
