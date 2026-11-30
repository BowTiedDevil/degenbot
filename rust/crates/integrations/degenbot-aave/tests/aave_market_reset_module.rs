//! The market-reset capability through its real interface: a seeded database
//! plus the cassette transport for the activation RPC, so
//! `reset_aave_market` runs purge + activate in ONE transaction under the
//! database's exclusive maintenance fence and reports the facts it read back.
//!
//! The fixtures mirror `aave_market_reset.rs`'s seeded market; the cassette
//! answers the activation RPC (the head block, `getMarketId()`, and the GHO
//! token metadata) the provider-injected transport makes replayable.

#![expect(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::time::Instant;

use degenbot_aave::updater::{MarketResetClear, MarketResetFacts, RunError};
use degenbot_aave::{reset_aave_market, ETHEREUM_AAVE_V3_BOOTSTRAP_BLOCK};
use degenbot_db::fixture::FixtureDb;
use degenbot_db::sync::{
    DeclaredClear, Mode, ProjectionId, ProjectionWriterGuard, RecordOrigin, RunOutcome,
    RunRegistry, RunStart, StopReason, SyncError, TerminalDisposition,
};
use degenbot_rpc::cassette::{
    entry_digest, entry_key, Cassette, CassetteEntry, CassetteProvenance, CassetteResponse,
    CassetteSpan,
};
use degenbot_rpc::cassette_replay::CassetteReplayTransport;
use degenbot_rpc::provider::AlloyProvider;
use rusqlite::params;
use tempfile::TempDir;

#[path = "common/fixture_db.rs"]
mod fixture_db;
use fixture_db::FixtureDatabase;

const CHAIN_ID: i64 = 1;
const MARKET_NAME: &str = "Aave Ethereum Market";
const POOL_ADDRESS_PROVIDER: &str = "0x2f39d218133AFaB8F2B819B1066c7E434Ad94E9e";
const GHO: &str = "0x40D16FC0246aD3160Ccc09B8D0D3A2cD28aE6C2f";
const POOL: &str = "0x87870Bca3F3fD6335C3F4ce8392D69350B4fA4E2";
const CONFIGURATOR: &str = "0x64b761D848206f447Fe2dd461b0c635Ec39EbB27";

/// The warm cursor the populated fixture carries before a reset.
const WARM_CURSOR: i64 = 26_130_445;

/// The head block the activation metadata reads pin.
const HEAD: u64 = 16_291_071;

/// The exact identity that head resolves to: the activation's ONE anchor, and
/// the block hash every activation read is pinned to.
const HEAD_HASH: &str = "0x00000000000000000000000000000000000000000000000000000000000000aa";
const HEAD_PARENT: &str = "0x00000000000000000000000000000000000000000000000000000000000000bb";

/// The code each activation target holds at that anchor.
const CODE: u64 = 0x6000;

/// The no-arg selectors the activation RPC issues.
const GET_MARKET_ID_SELECTOR: &str = "0x568ef470";
const NAME_SELECTOR: &str = "0x06fdde03";
const SYMBOL_SELECTOR: &str = "0x95d89b41";
const DECIMALS_SELECTOR: &str = "0x313ce567";

/// The `(chain_id, name, active, cursor)` shape one reset leaves.
fn market_row(db: &FixtureDatabase, market_id: i64) -> (String, bool, Option<i64>) {
    let conn = db.lock();
    conn.query_row(
        "SELECT name, active, last_update_block FROM aave_v3_markets WHERE id = ?1",
        params![market_id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )
    .unwrap()
}

/// A market with the substrate `aave activate` seeds plus everything an update
/// run populated: extra contract rows, a reserve, a user, both position kinds,
/// and a warm cursor. Mirrors `aave_market_reset.rs`'s `populated` fixture.
fn populated() -> (FixtureDatabase, i64) {
    let db = FixtureDatabase::create("populated.db");
    let market_id = {
        let conn = db.lock();
        conn.execute(
            "INSERT INTO aave_v3_markets (chain_id, name, active, last_update_block) \
             VALUES (?1, ?2, 1, ?3)",
            params![CHAIN_ID, MARKET_NAME, ETHEREUM_AAVE_V3_BOOTSTRAP_BLOCK],
        )
        .unwrap();
        let market_id = conn.last_insert_rowid();
        for (name, address) in [
            ("POOL_ADDRESS_PROVIDER", POOL_ADDRESS_PROVIDER),
            ("POOL", POOL),
            ("POOL_CONFIGURATOR", CONFIGURATOR),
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
        FixtureDb::get_or_create_erc20_token_on_conn(
            &conn,
            CHAIN_ID,
            GHO,
            Some("Gho Token"),
            Some("GHO"),
            Some(18),
        )
        .unwrap();
        FixtureDb::get_or_create_gho_token_on_conn(&conn, CHAIN_ID, GHO).unwrap();
        conn.execute(
            "UPDATE aave_gho_tokens SET v_token_id = ?1",
            params![v_token],
        )
        .unwrap();
        FixtureDb::set_market_last_update_block_on_conn(&conn, market_id, WARM_CURSOR).unwrap();
        market_id
    };
    (db, market_id)
}

/// Run the market's reset and report the facts the transaction read back.
fn reset(db: &FixtureDatabase, market_id: i64, provider: &AlloyProvider) -> MarketResetFacts {
    reset_aave_market(db.path(), market_id, POOL_ADDRESS_PROVIDER, GHO, provider)
        .unwrap()
        .facts
}

/// The acquisition request a market writer states: the backfill mode and the
/// target the operator asked for.
fn run_start(now_ms: i64) -> RunStart {
    RunStart {
        mode: Mode::Backfill,
        target_spec: Some("16291071".to_string()),
        family: Some("aave".to_string()),
        pending_action_resolved: false,
        now_ms,
    }
}

/// ABI-encode a dynamic `string` return: the 0x20 offset word, the byte-length
/// word, then the bytes right-padded to a 32-byte multiple.
fn abi_string(value: &str) -> String {
    let bytes = value.as_bytes();
    let len = bytes.len();
    let mut padded = bytes.to_vec();
    padded.resize(len + (32 - len % 32) % 32, 0);
    let mut out = format!("0x{:064x}{len:064x}", 32);
    for byte in &padded {
        write!(out, "{byte:02x}").unwrap();
    }
    out
}

/// The activation RPC over a cassette: the head block, `getMarketId()` naming
/// `market_name`, and the GHO token's `name()` / `symbol()` / `decimals()`.
fn activation_cassette(market_name: &str) -> CassetteReplayTransport {
    let mut entries = BTreeMap::new();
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

    // `eth_blockNumber` carries no params — the ledger key pairs the method
    // with `null`.
    add(
        "eth_blockNumber",
        serde_json::Value::Null,
        serde_json::json!(format!("0x{HEAD:x}")),
    );

    // The activation resolves ONE head anchor before it reads: the chain id, the
    // head's own header, and then every read pinned to that header's hash.
    add(
        "eth_chainId",
        serde_json::Value::Null,
        serde_json::json!("0x1"),
    );
    add(
        "eth_getBlockByNumber",
        serde_json::json!([format!("0x{HEAD:x}"), false]),
        serde_json::json!({
            "number": HEAD.to_string(),
            "hash": HEAD_HASH,
            "parentHash": HEAD_PARENT,
        }),
    );

    let pin = serde_json::json!({"blockHash": HEAD_HASH, "requireCanonical": true});

    // One code read per target: the metadata walk states a target's code
    // presence at the anchor before it calls it.
    for target in [POOL_ADDRESS_PROVIDER, GHO] {
        add(
            "eth_getCode",
            serde_json::json!([target.to_lowercase(), pin]),
            serde_json::json!(format!("{CODE:#x}")),
        );
    }

    add(
        "eth_call",
        serde_json::json!([
            {"data": GET_MARKET_ID_SELECTOR, "to": POOL_ADDRESS_PROVIDER.to_lowercase()},
            pin
        ]),
        serde_json::json!(abi_string(market_name)),
    );

    add(
        "eth_call",
        serde_json::json!([{"data": NAME_SELECTOR, "to": GHO.to_lowercase()}, pin]),
        serde_json::json!(abi_string("Gho Token")),
    );
    add(
        "eth_call",
        serde_json::json!([{"data": SYMBOL_SELECTOR, "to": GHO.to_lowercase()}, pin]),
        serde_json::json!(abi_string("GHO")),
    );
    add(
        "eth_call",
        serde_json::json!([{"data": DECIMALS_SELECTOR, "to": GHO.to_lowercase()}, pin]),
        serde_json::json!(format!("0x{:064x}", 18)),
    );

    CassetteReplayTransport::new(Cassette {
        schema: degenbot_rpc::cassette::CASSETTE_SCHEMA_V1.to_string(),
        chain_id: 1,
        provenance: CassetteProvenance {
            source: "test".to_string(),
            recorded_at: "1970-01-01T00:00:00Z".to_string(),
            span: CassetteSpan {
                from_block: HEAD,
                to_block: HEAD,
            },
        },
        entries,
    })
}

#[test]
fn reset_reports_read_back_facts_and_seeds_the_cold_boot_substrate() {
    let (db, market_id) = populated();

    // Precondition: the warm market the reset must clear.
    {
        let conn = db.lock();
        let users: i64 = conn
            .query_row("SELECT COUNT(*) FROM aave_v3_users", [], |r| r.get(0))
            .unwrap();
        assert_eq!(users, 1);
    }

    let transport = activation_cassette(MARKET_NAME);
    let provider = transport.as_alloy_provider();

    let reset =
        reset_aave_market(db.path(), market_id, POOL_ADDRESS_PROVIDER, GHO, &provider).unwrap();
    assert_eq!(
        reset.clear,
        MarketResetClear::NoRecord,
        "a market with no run record owes no acknowledgement, and none is fabricated"
    );
    let facts = reset.facts;

    let bootstrap = u64::try_from(ETHEREUM_AAVE_V3_BOOTSTRAP_BLOCK).unwrap();
    assert!(facts.market_activated);
    assert!(facts.contract_row_present);
    assert_eq!(facts.last_update_block, Some(bootstrap));

    // Each fact matches an independent read of the committed transaction.
    let (name, active, stamp) = market_row(&db, market_id);
    assert_eq!(name, MARKET_NAME);
    assert!(active);
    assert_eq!(stamp, Some(ETHEREUM_AAVE_V3_BOOTSTRAP_BLOCK));
    assert_eq!(facts.market_activated, active);
    assert_eq!(
        facts.last_update_block,
        stamp.map(|v| u64::try_from(v).unwrap())
    );

    let conn = db.lock();
    let ap_rows: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM aave_v3_contracts \
             WHERE market_id = ?1 AND name = 'POOL_ADDRESS_PROVIDER'",
            params![market_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(ap_rows, 1);
    assert_eq!(facts.contract_row_present, ap_rows == 1);

    // The purged rows are gone; the remaining contracts are re-resolved by the
    // next cold boot.
    let users: i64 = conn
        .query_row("SELECT COUNT(*) FROM aave_v3_users", [], |r| r.get(0))
        .unwrap();
    assert_eq!(users, 0);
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
}

/// The acknowledgement a `ResetRequired` record declares, written by the reset
/// that clears it: the record refuses the next acquisition until the reset, the
/// reset pins its acknowledgement to the record's own version, and the next
/// acquisition is admitted.
#[test]
fn a_reset_acknowledges_the_run_record_it_clears_and_admits_the_next_acquisition() {
    let (db, market_id) = populated();
    let path = db.path().to_path_buf();
    let projection = ProjectionId::aave_market(&path, market_id).unwrap();
    let registry = RunRegistry::new(&path).unwrap();

    let stopped = {
        let guard =
            ProjectionWriterGuard::acquire(&path, std::slice::from_ref(&projection)).unwrap();
        let mut conn = db.lock();
        let started = registry.start(&mut conn, &guard, run_start(1_000)).unwrap();
        registry
            .stop(
                &mut conn,
                &started,
                RunOutcome {
                    reason: StopReason::ResetRequired,
                    last_error: Some("the stored cursor requires a reset".to_string()),
                },
                2_000,
            )
            .unwrap()[0]
            .clone()
    };
    assert_eq!(
        stopped.disposition,
        TerminalDisposition::InterventionRequired
    );
    assert_eq!(stopped.stop_reason, Some(StopReason::ResetRequired));
    assert!(
        stopped.clear_ack.is_none(),
        "the run itself writes no acknowledgement"
    );

    // The wedge: this outcome's declared clear IS `aave reset`, so no other
    // clear acknowledges it, and the next acquisition refuses until the reset
    // lands.
    {
        let guard =
            ProjectionWriterGuard::acquire(&path, std::slice::from_ref(&projection)).unwrap();
        let mut conn = db.lock();
        match registry.start(&mut conn, &guard, run_start(3_000)) {
            Err(SyncError::ClearRequired {
                projection: refused,
                declared,
            }) => {
                assert_eq!(declared, DeclaredClear::AaveReset);
                assert_eq!(refused, projection.key());
            }
            other => panic!("an uncleared ResetRequired record must refuse, got {other:?}"),
        }
    }

    let transport = activation_cassette(MARKET_NAME);
    let provider = transport.as_alloy_provider();
    let reset = reset_aave_market(&path, market_id, POOL_ADDRESS_PROVIDER, GHO, &provider).unwrap();
    assert_eq!(
        reset.clear,
        MarketResetClear::Acknowledged {
            record_version: stopped.record_version + 1,
        }
    );

    let cleared = {
        let conn = db.lock();
        registry
            .load(&conn, &projection)
            .unwrap()
            .expect("the reset never deletes the record it clears")
    };
    let ack = cleared
        .clear_ack
        .as_ref()
        .expect("the reset writes the acknowledgement its record declares");
    assert_eq!(
        ack.record_version, cleared.record_version,
        "the acknowledgement pins the version the clear produced"
    );
    assert_eq!(
        ack.record_version,
        stopped.record_version + 1,
        "clearing a stopped record produces exactly one new version"
    );
    assert_eq!(ack.record_origin, RecordOrigin::RunOwned);
    assert_eq!(
        ack.predecessor_run_id,
        stopped.run_id.map(degenbot_db::RunId::get)
    );
    assert!(cleared.clear_satisfied());

    let admitted = {
        let guard =
            ProjectionWriterGuard::acquire(&path, std::slice::from_ref(&projection)).unwrap();
        let mut conn = db.lock();
        registry
            .start(&mut conn, &guard, run_start(4_000))
            .expect("the acknowledged record admits the next acquisition")
    };
    assert_eq!(
        admitted.records()[0].predecessor_run_id,
        stopped.run_id,
        "the admitted run inherits the cleared record's identity"
    );
}

/// A record blocked on another administrative clear is never silently
/// acknowledged: the reset purges the market, writes no `clear_ack`, and the
/// next acquisition still names the clear the record declares.
#[test]
fn a_reset_never_acknowledges_a_record_that_declares_another_clear() {
    let (db, market_id) = populated();
    let path = db.path().to_path_buf();
    let projection = ProjectionId::aave_market(&path, market_id).unwrap();
    let registry = RunRegistry::new(&path).unwrap();

    let stopped = {
        let guard =
            ProjectionWriterGuard::acquire(&path, std::slice::from_ref(&projection)).unwrap();
        let mut conn = db.lock();
        let started = registry.start(&mut conn, &guard, run_start(1_000)).unwrap();
        registry
            .stop(
                &mut conn,
                &started,
                RunOutcome {
                    reason: StopReason::FinalizedUnsupported,
                    last_error: None,
                },
                2_000,
            )
            .unwrap()[0]
            .clone()
    };
    assert_eq!(
        stopped.stop_reason.map(StopReason::declared_clear),
        Some(DeclaredClear::ClearUpdater),
        "this outcome's clear is another command"
    );

    let transport = activation_cassette(MARKET_NAME);
    let provider = transport.as_alloy_provider();
    let reset = reset_aave_market(&path, market_id, POOL_ADDRESS_PROVIDER, GHO, &provider).unwrap();
    assert_eq!(
        reset.clear,
        MarketResetClear::OtherClear {
            declared: DeclaredClear::ClearUpdater,
        }
    );

    let unchanged = {
        let conn = db.lock();
        registry.load(&conn, &projection).unwrap().unwrap()
    };
    assert_eq!(unchanged.record_version, stopped.record_version);
    assert!(
        unchanged.clear_ack.is_none(),
        "a reset writes no acknowledgement for another command's clear"
    );

    let refused = {
        let guard =
            ProjectionWriterGuard::acquire(&path, std::slice::from_ref(&projection)).unwrap();
        let mut conn = db.lock();
        registry.start(&mut conn, &guard, run_start(3_000))
    };
    match refused {
        Err(SyncError::ClearRequired { declared, .. }) => {
            assert_eq!(declared, DeclaredClear::ClearUpdater);
        }
        other => panic!("the record's own clear is still owed, got {other:?}"),
    }
}

#[test]
fn reset_completes_a_bare_inactive_market_and_reports_it() {
    // A pre-registered market is an INACTIVE, BARE row; the reset completes it
    // (the row flips active and gains the substrate), and the facts read that
    // completion back.
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("bare-market.db");
    let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
    let market_id = db.register_aave_market(CHAIN_ID, MARKET_NAME).unwrap().0;
    {
        let conn = db.lock();
        let active: bool = conn
            .query_row(
                "SELECT active FROM aave_v3_markets WHERE id = ?1",
                params![market_id],
                |r| r.get(0),
            )
            .unwrap();
        assert!(!active, "pre-registered rows seed inactive");
    }

    let transport = activation_cassette(MARKET_NAME);
    let provider = transport.as_alloy_provider();

    let facts = reset_aave_market(&path, market_id, POOL_ADDRESS_PROVIDER, GHO, &provider)
        .unwrap()
        .facts;

    assert!(facts.market_activated);
    assert!(facts.contract_row_present);
    assert_eq!(
        facts.last_update_block,
        Some(u64::try_from(ETHEREUM_AAVE_V3_BOOTSTRAP_BLOCK).unwrap())
    );
}

#[test]
fn reset_refuses_and_rolls_back_when_the_onchain_name_names_another_row() {
    let (db, market_id) = populated();
    let transport = activation_cassette("Some Other Market");
    let provider = transport.as_alloy_provider();

    // The reset's transaction is the one that must roll back: the refusal
    // happens before its commit, so the database keeps the warm market.
    let result = reset_aave_market(db.path(), market_id, POOL_ADDRESS_PROVIDER, GHO, &provider);

    assert!(matches!(result, Err(RunError::Db(_))), "got {result:?}");

    let conn = db.lock();
    let markets: i64 = conn
        .query_row("SELECT COUNT(*) FROM aave_v3_markets", [], |r| r.get(0))
        .unwrap();
    assert_eq!(
        markets, 1,
        "the refused re-seed must not insert a sibling row"
    );
    let users: i64 = conn
        .query_row("SELECT COUNT(*) FROM aave_v3_users", [], |r| r.get(0))
        .unwrap();
    assert_eq!(users, 1, "the purge rolled back with the refused re-seed");
    drop(conn);

    let (name, active, stamp) = market_row(&db, market_id);
    assert_eq!(name, MARKET_NAME);
    assert!(active);
    assert_eq!(
        stamp,
        Some(WARM_CURSOR),
        "the rollback restores the warm cursor"
    );
}

/// A reset owns the exclusive global maintenance fence, which conflicts with
/// every participant's shared hold: a run of this market refuses it, a read
/// participant refuses it, another maintenance operation refuses it, and a
/// completed reset releases it so a run or a maintenance operation proceeds.
#[test]
fn a_reset_excludes_participants_under_the_global_fence_and_releases_it() {
    use degenbot_db::maintenance::{MaintenanceGuard, ParticipantGuard};
    use degenbot_db::sync::{ProjectionId, ProjectionWriterGuard};
    use degenbot_db::DbError;

    let (db, market_id) = populated();
    let transport = activation_cassette(MARKET_NAME);
    let provider = transport.as_alloy_provider();
    let path = db.path();
    let projection = ProjectionId::aave_market(path, market_id).unwrap();

    // A run of this market holds the shared global participation first, and
    // the reset's exclusive hold conflicts with it.
    let run = ProjectionWriterGuard::acquire(path, std::slice::from_ref(&projection)).unwrap();
    let refused =
        reset_aave_market(path, market_id, POOL_ADDRESS_PROVIDER, GHO, &provider).unwrap_err();
    assert!(
        matches!(refused, RunError::Db(DbError::MaintenanceHeld { .. })),
        "got {refused:?}"
    );
    drop(run);
    assert_eq!(
        transport.served_snapshot().served,
        0,
        "a refused fence costs no chain read"
    );

    // A read participant holds the shared global participation, which the
    // reset's exclusive hold excludes.
    let participant = ParticipantGuard::acquire(path).unwrap();
    let refused =
        reset_aave_market(path, market_id, POOL_ADDRESS_PROVIDER, GHO, &provider).unwrap_err();
    assert!(
        matches!(refused, RunError::Db(DbError::MaintenanceHeld { .. })),
        "got {refused:?}"
    );
    drop(participant);

    // Another maintenance operation holds the exclusive global fence.
    let maintenance = MaintenanceGuard::acquire(path).unwrap();
    let refused =
        reset_aave_market(path, market_id, POOL_ADDRESS_PROVIDER, GHO, &provider).unwrap_err();
    assert!(
        matches!(refused, RunError::Db(DbError::MaintenanceHeld { .. })),
        "got {refused:?}"
    );
    drop(maintenance);
    assert_eq!(
        transport.served_snapshot().served,
        0,
        "a refused fence costs no chain read"
    );

    // The completed reset releases the hold: a run can take the shared
    // participation its writer guard needs, and maintenance can take the
    // exclusive one.
    reset_aave_market(path, market_id, POOL_ADDRESS_PROVIDER, GHO, &provider).unwrap();
    let run = ProjectionWriterGuard::acquire(path, std::slice::from_ref(&projection)).unwrap();
    drop(run);
    MaintenanceGuard::acquire(path).unwrap();
}

/// The per-relation census a reset moves, read back from the database itself so
/// the measured cost is the purge's own row count rather than a fixture claim.
fn node_counts(db: &FixtureDatabase) -> Vec<(String, i64)> {
    let conn = db.lock();
    [
        "aave_v3_markets",
        "aave_v3_contracts",
        "aave_v3_assets",
        "aave_v3_users",
        "aave_v3_collateral_positions",
        "aave_v3_debt_positions",
        "aave_gho_tokens",
    ]
    .iter()
    .map(|table| {
        let count: i64 = conn
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .unwrap();
        ((*table).to_string(), count)
    })
    .collect()
}

/// The two reset paths section 11.1 asks to cost: a migrated Unknown-origin market
/// (state that cannot be trusted, so no run may start) and a Forward cursor above
/// the finalized watermark (immediate continuous startup needs a reset). Both run
/// the same purge + cold-boot reseed, and both pay a full re-backfill from the
/// deployment block, so the rehearsal measures one arm against the other.
#[test]
#[expect(clippy::print_stderr)]
fn the_unknown_and_above_f0_resets_report_their_measured_cost() {
    let bootstrap = ETHEREUM_AAVE_V3_BOOTSTRAP_BLOCK;
    let re_backfill_span = u64::try_from(WARM_CURSOR - bootstrap).unwrap();

    for (arm, origin) in [("unknown", "unknown"), ("above_f0", "forward")] {
        let (db, market_id) = populated();
        {
            let conn = db.lock();
            if origin == "unknown" {
                conn.execute(
                    "UPDATE aave_v3_markets SET last_update_block = NULL, \
                     last_update_block_hash = NULL, cursor_origin = 'unknown' WHERE id = ?1",
                    params![market_id],
                )
                .unwrap();
            } else {
                conn.execute(
                    "UPDATE aave_v3_markets SET cursor_origin = 'forward', \
                     continuous_eligibility = 'continuous_reset_required', \
                     continuous_observed_finalized = ?2 WHERE id = ?1",
                    params![market_id, WARM_CURSOR - 5],
                )
                .unwrap();
            }
        }
        let before = node_counts(&db);

        let transport = activation_cassette(MARKET_NAME);
        let provider = transport.as_alloy_provider();
        let started = Instant::now();
        let facts = reset(&db, market_id, &provider);
        let elapsed = started.elapsed();
        let after = node_counts(&db);

        assert!(facts.market_activated && facts.contract_row_present);
        assert_eq!(
            facts.last_update_block,
            Some(u64::try_from(bootstrap).unwrap()),
            "{arm}: the reset leaves the usable cold-boot cursor"
        );
        assert_eq!(
            after
                .iter()
                .find(|(table, _)| table == "aave_v3_users")
                .map(|(_, count)| *count),
            Some(0),
            "{arm}: the purge removed the populated user graph"
        );
        assert_eq!(
            after
                .iter()
                .find(|(table, _)| table == "aave_v3_collateral_positions")
                .map(|(_, count)| *count),
            Some(0),
            "{arm}: the purge removed the collateral positions"
        );
        assert_eq!(
            before
                .iter()
                .find(|(table, _)| table == "aave_v3_users")
                .map(|(_, count)| *count),
            Some(1),
            "{arm}: the fixture really carried a populated graph"
        );

        eprintln!(
            "reset cost ({arm} origin): {elapsed:?} for purge + cold-boot reseed, re-backfill span {re_backfill_span} blocks from block {bootstrap}; rows before {before:?}, after {after:?}"
        );
    }
}

#[test]
fn reset_of_an_unknown_market_is_a_typed_failure_before_any_rpc() {
    let (db, _market_id) = populated();
    let transport = activation_cassette(MARKET_NAME);
    let provider = transport.as_alloy_provider();

    let err = reset_aave_market(db.path(), 999, POOL_ADDRESS_PROVIDER, GHO, &provider).unwrap_err();
    assert!(matches!(err, RunError::MarketNotFound(999)), "got {err:?}");

    assert_eq!(
        transport.served_snapshot().served,
        0,
        "a missing market fails before the metadata RPC"
    );
}
