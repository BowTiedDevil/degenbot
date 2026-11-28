//! The wave-4 upgrade-span replay gate: every window the recorder captured
//! (`generate_aave_upgrade_windows`, a `degenbot-fixture-tools` `[[bin]]` under the
//! `sql-ledger` lane) replays through the REAL `run_aave_backfill_on_db`
//! forward driver over the committed cassette BYTES and must reproduce BOTH
//! committed SQL goldens byte-for-byte, with the chunk-committed count and the
//! served round-trip count pinned as independent literals.
//!
//! The captures are live chain answers: each recorded `eth_call` is the
//! node's real answer at its pinned block, and each recorded `getLogs` is the
//! window's real log set. The replay re-issues the updater's exact RPC surface
//! over the seed manifest's harness DB; the statement-ledger + DB-dump goldens
//! pin the SQL trace and the end state.
//!
//! Per-window teeth (the risky-transition surfaces the plan names):
//!
//! `w4_aave_pre_upgrade_control` — the A/B control: no `Upgraded` in the span,
//! so every asset keeps its seeded revision and the spans carry no revision
//! RPC. The served surface is exactly the 12 getLogs passes (6 per chunk).
//!
//! `w4_aave_atoken_upgrade_in_chunk` — a single aToken `Upgraded` interior to
//! chunk 1. The recorded `ATOKEN_REVISION()` answer is the new implementation's
//! revision (2); the apply bumps one asset's `a_token_revision` and leaves the
//! rest. Mutating that answer flips the dump column for exactly that asset.
//!
//! `w4_aave_upgrade_plus_same_block_config` — 100 `Upgraded` plus a
//! `PoolUpdated` in one tx. The `POOL_REVISION()` read and the mass `Upgraded`
//! reads ride the per-chunk memo keyed by `(implementation, selector, block)`.
//!
//! `w4_aave_multi_upgrade_one_chunk` — 120 `Upgraded` + `PoolUpdated` +
//! `PoolConfiguratorUpdated` in one tx. Mutating ONE vToken answer moves
//! exactly that asset's `v_token_revision`.
//!
//! `w4_aave_gho_deprecation_at_chunk_boundary` — the GHO vToken rev 3->4
//! `Upgraded` lands AT chunk 1's boundary. Rev >= 4 fires the GHO-discount
//! deprecation: `aave_gho_tokens` clears `v_gho_discount_token` +
//! `v_gho_discount_rate_strategy` and the bulk `aave_v3_users` reset runs.
//! Flipping the recorded GHO answer to 3 must suppress the deprecation.
//!
//! `w4_aave_gho_deprecation_then_discount_read_in_chunk` — the SAME
//! deprecation upgrade INTERIOR to a 5,880-block chunk 1, with the chain's
//! first post-upgrade GHO vToken Mint (a borrow — the discount pre-pass's
//! trigger log) 5,867 blocks later IN THE SAME CHUNK. The per-tx revision
//! re-resolve reads the applied revision (4) and takes the deprecated-zero
//! path, so the cassette records NO discount RPC after the upgrade; serving
//! the pre-upgrade revision answer (3) instead sends the post-upgrade
//! pre-pass down the `getDiscountPercent` branch — an unrecorded call, so
//! the replay fails loud — while the unmutated cassette replays green.
#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stderr,
    clippy::panic
)]

use std::path::Path;

use degenbot_db::sql_ledger::{dump_tables_golden_json, ledger_golden_json, LedgerDb};
use degenbot_db::sync::StopReason;
use degenbot_db::DegenbotDb;
use degenbot_rpc::cassette::{entry_digest, verify_cassette_bytes, Cassette, CassetteResponse};
use degenbot_rpc::cassette_replay::{CassetteReplayTransport, ServedSnapshot};
use serde_json::Value;
use tempfile::TempDir;

mod common;
use common::forward::{self, ForwardRun};

/// The fixture's own identity domain: the block hashes a tag read or a cursor
/// header synthesized outside the recorded logs are derived from.
const FIXTURE: &str = "wave4";

/// The chain the recorder captured against.
const CHAIN_ID: i64 = 1;
/// The Aave V3 Ethereum bootstrap block (the seed's market stamp).
const BOOTSTRAP_BLOCK: i64 = 16_291_070;
/// The market name the seed stamps.
const MARKET_NAME: &str = "Aave Ethereum Market";
/// The `PoolAddressesProvider` row.
const POOL_ADDRESS_PROVIDER: &str = "0x2f39d218133AFaB8F2B819B1066c7E434Ad94E9e";
/// The chain's GHO token (the reserve whose underlying carries the FK link).
const GHO_TOKEN: &str = "0x40D16FC0246aD3160Ccc09B8D0D3A2cD28aE6C2f";
/// `getDiscountPercent(address)` — the discount pre-pass's rev-3-branch RPC.
/// The corpus must never carry one after the in-chunk deprecation: the
/// per-tx revision re-resolve reads the applied revision (4) and takes the
/// deprecated-zero path with no RPC.
const GET_DISCOUNT_PERCENT_SELECTOR: &str = "6c53272b";

/// The tables one Aave chunk apply touches, in the dump's fixed order.
const DUMP_TABLES: &[&str] = &[
    "aave_gho_tokens",
    "aave_v3_asset_configs",
    "aave_v3_assets",
    "aave_v3_checkpoint_generations",
    "aave_v3_checkpoint_positions",
    "aave_v3_collateral_positions",
    "aave_v3_contracts",
    "aave_v3_debt_positions",
    "aave_v3_emode_categories",
    "aave_v3_generations",
    "aave_v3_markets",
    "aave_v3_projection_checkpoints",
    "aave_v3_projection_cursors",
    "aave_v3_user_collateral_configs",
    "aave_v3_users",
    "erc20_tokens",
];

fn home() -> String {
    concat!(env!("CARGO_MANIFEST_DIR"), "/../../../../").to_string()
}

fn cassette_path(name: &str) -> String {
    format!("{}tests/fixtures/cassettes/wave4/{name}.json", home())
}

fn seed_path(name: &str) -> String {
    format!(
        "{}tests/fixtures/sql_goldens/wave4/{name}.seed.json",
        home()
    )
}

fn ledger_golden_path(name: &str) -> String {
    format!(
        "{}tests/fixtures/sql_goldens/wave4/{name}.statement-ledger.json",
        home()
    )
}

fn dump_golden_path(name: &str) -> String {
    format!(
        "{}tests/fixtures/sql_goldens/wave4/{name}.db-dump.json",
        home()
    )
}

/// Regenerate-and-diff (ADR-068 D4): with `REGENERATE_SQL_GOLDENS=1` the gate
/// WRITES the golden instead of comparing — the pipeline that writes the
/// artifact is the same one the gate runs, so a stale comparison is theater.
/// Re-record only with the drift evidence in the commit message.
fn regen_requested() -> bool {
    std::env::var("REGENERATE_SQL_GOLDENS").is_ok_and(|v| v != "0")
}

fn check_or_regen(name: &str, produced: &str, golden_path: &str) {
    if regen_requested() {
        std::fs::write(golden_path, produced).expect("write the regenerated golden");
        eprintln!("regenerated {name} at {golden_path}");
    } else {
        let committed = std::fs::read_to_string(golden_path)
            .unwrap_or_else(|e| panic!("the committed {name} golden must exist: {e}"));
        assert_eq!(
            produced, committed,
            "{name} drift: regenerate-and-diff must be byte-identical \
             (ADR-068 D4); if the chunk loop's SQL surface legitimately \
             changed, re-run with REGENERATE_SQL_GOLDENS=1"
        );
    }
}

/// The per-window independent literals: the committed cassette's served
/// round-trip count and the run's committed chunk count. A regression that
/// changes the RPC surface or the chunk boundaries fails these before the
/// byte-diff consults a golden.
///
/// `served` is the whole surface the forward run asks. Its recorded half is the
/// getLogs passes, the pinned `eth_calls`, the candidate acquisition every chunk
/// performs (ADR-105 D2: one header per candidate block, one complete receipt per
/// candidate transaction, and — in the wide window — one call trace per
/// liquidation transaction), and the terminal anchor's chain-id and header reads
/// (ADR-105 D1). Its forward half is the stored `Forward` claim's proof, the
/// authoritative latest/finalized pair the numeric target is judged against, and
/// one exact anchor at each of the two chunks' boundaries, and ONE run-scoped
/// chain binding: the driver proves the endpoint's chain after startup, so every
/// later lineage and evidence read — the wide window's 2,098 candidate heights
/// included — inherits that single observation. The recorded corpus carries no
/// such read: the legacy numeric driver resolved its terminal once and never
/// proved a cursor.
struct WindowExpectations {
    name: &'static str,
    chunks: usize,
    served: u64,
    get_logs: u64,
    eth_calls: u64,
    /// The `eth_chainId` observations: the stored claim's anchor proof plus the
    /// run-scoped binding, and NOT one per candidate height — the wide window's
    /// 2,098 candidate blocks are what this pin holds flat.
    chain_ids: u64,
    /// The call-trace acquisitions: one per transaction carrying a
    /// `LiquidationCall` (ADR-105 D2). Zero on every receipt-only window —
    /// tracing every transaction is not required, and a receipt-only window that
    /// paid for a trace would show it here.
    traces: u64,
}

const WINDOWS: &[WindowExpectations] = &[
    WindowExpectations {
        name: "w4_aave_pre_upgrade_control",
        chunks: 2,
        served: 27,
        get_logs: 12,
        eth_calls: 0,
        chain_ids: 2,
        traces: 0,
    },
    WindowExpectations {
        name: "w4_aave_atoken_upgrade_in_chunk",
        chunks: 2,
        served: 24,
        get_logs: 12,
        eth_calls: 1,
        chain_ids: 2,
        traces: 0,
    },
    WindowExpectations {
        name: "w4_aave_upgrade_plus_same_block_config",
        chunks: 2,
        served: 42,
        get_logs: 12,
        eth_calls: 5,
        chain_ids: 2,
        traces: 0,
    },
    WindowExpectations {
        name: "w4_aave_multi_upgrade_one_chunk",
        chunks: 2,
        served: 37,
        get_logs: 12,
        eth_calls: 6,
        chain_ids: 2,
        traces: 0,
    },
    WindowExpectations {
        name: "w4_aave_gho_deprecation_at_chunk_boundary",
        chunks: 2,
        served: 35,
        get_logs: 12,
        eth_calls: 7,
        chain_ids: 2,
        traces: 0,
    },
    WindowExpectations {
        name: "w4_aave_gho_deprecation_then_discount_read_in_chunk",
        chunks: 2,
        served: 5116,
        get_logs: 12,
        eth_calls: 7,
        chain_ids: 2,
        traces: 3,
    },
];

/// One window's seed manifest (the recorder's substrate + cursor).
struct SeedManifest {
    cursor: u64,
    chunk_size: u64,
    to_block: u64,
    pool: String,
    configurator: String,
    price_oracle: String,
    data_provider: String,
    pool_revision: i64,
    configurator_revision: i64,
    reserves: Vec<SeedReserve>,
}

struct SeedReserve {
    underlying: String,
    a_token: String,
    v_token: String,
}

fn read_seed(name: &str) -> SeedManifest {
    let bytes = std::fs::read(seed_path(name)).unwrap_or_else(|e| panic!("{name}: seed: {e}"));
    let v: Value =
        serde_json::from_slice(&bytes).unwrap_or_else(|e| panic!("{name}: seed parse: {e}"));
    let field = |k: &str| v.get(k).unwrap_or_else(|| panic!("{name}: seed field {k}"));
    let num_u = |k: &str| {
        field(k)
            .as_u64()
            .unwrap_or_else(|| panic!("{name}: {k} uint"))
    };
    let num_i = |k: &str| {
        field(k)
            .as_i64()
            .unwrap_or_else(|| panic!("{name}: {k} int"))
    };
    let as_str = |k: &str| {
        field(k)
            .as_str()
            .unwrap_or_else(|| panic!("{name}: {k} string"))
            .to_string()
    };
    let reserves = v
        .get("reserves")
        .and_then(Value::as_array)
        .unwrap_or_else(|| panic!("{name}: reserves array"))
        .iter()
        .map(|r| SeedReserve {
            underlying: r["underlying"].as_str().unwrap().to_string(),
            a_token: r["a_token"].as_str().unwrap().to_string(),
            v_token: r["v_token"].as_str().unwrap().to_string(),
        })
        .collect();
    SeedManifest {
        cursor: num_u("cursor"),
        chunk_size: num_u("chunk_size"),
        to_block: num_u("to_block"),
        pool: as_str("pool"),
        configurator: as_str("configurator"),
        price_oracle: as_str("price_oracle"),
        data_provider: as_str("data_provider"),
        pool_revision: num_i("pool_revision"),
        configurator_revision: num_i("configurator_revision"),
        reserves,
    }
}

/// Seed the harness DB the recorder's flow built, from the committed seed
/// manifest. Returns `(db path, market id)`.
fn seeded_db(dir: &Path, file_name: &str, seed: &SeedManifest) -> (std::path::PathBuf, i64) {
    let path = dir.join(file_name);
    let (db, _state) = DegenbotDb::open_for_writes(&path).unwrap();
    let market_id = {
        let conn = db.lock();
        conn.execute(
            "INSERT INTO aave_v3_markets (chain_id, name, active, last_update_block) \
             VALUES (?1, ?2, 1, ?3)",
            rusqlite::params![CHAIN_ID, MARKET_NAME, BOOTSTRAP_BLOCK],
        )
        .unwrap();
        let market_id = conn.last_insert_rowid();
        for (name, address, revision) in [
            ("POOL_ADDRESS_PROVIDER", POOL_ADDRESS_PROVIDER, None),
            ("POOL", seed.pool.as_str(), Some(seed.pool_revision)),
            (
                "POOL_CONFIGURATOR",
                seed.configurator.as_str(),
                Some(seed.configurator_revision),
            ),
            ("PRICE_ORACLE", seed.price_oracle.as_str(), None),
            ("POOL_DATA_PROVIDER", seed.data_provider.as_str(), None),
        ] {
            DegenbotDb::apply_contract_inserted_if_absent_on_conn(
                &conn, market_id, name, address, revision,
            )
            .unwrap();
        }
        DegenbotDb::set_market_last_update_block_on_conn(
            &conn,
            market_id,
            i64::try_from(seed.cursor).unwrap(),
        )
        .unwrap();
        for reserve in &seed.reserves {
            let underlying_id = DegenbotDb::get_or_create_erc20_token_on_conn(
                &conn,
                CHAIN_ID,
                &reserve.underlying,
                None,
                None,
                None,
            )
            .unwrap();
            let a_token_id = DegenbotDb::get_or_create_erc20_token_on_conn(
                &conn,
                CHAIN_ID,
                &reserve.a_token,
                None,
                None,
                None,
            )
            .unwrap();
            let v_token_id = DegenbotDb::get_or_create_erc20_token_on_conn(
                &conn,
                CHAIN_ID,
                &reserve.v_token,
                None,
                None,
                None,
            )
            .unwrap();
            let gho_link = if reserve.underlying == GHO_TOKEN {
                Some(
                    DegenbotDb::get_or_create_gho_token_on_conn(&conn, CHAIN_ID, GHO_TOKEN)
                        .unwrap(),
                )
            } else {
                None
            };
            DegenbotDb::apply_reserve_initialized_on_conn(
                &conn,
                market_id,
                underlying_id,
                a_token_id,
                1,
                v_token_id,
                1,
                None,
                gho_link,
            )
            .unwrap();
        }
        market_id
    };
    (path, market_id)
}

/// One replay's products.
struct ReplayRun {
    served: ServedSnapshot,
    db_path: std::path::PathBuf,
}

/// The seeded market pointed at the window's cursor block as a `Forward`
/// claim, over the ledger extended with the two chain facts a forward run reads
/// and the recording never carried: the claim's own header proof plus one exact
/// anchor per chunk boundary, and the authoritative latest/finalized pair.
fn forward_cassette(
    path: &Path,
    market_id: i64,
    cassette: &Cassette,
    seed: &SeedManifest,
) -> Cassette {
    let mut cassette = forward::with_block_chain(cassette, FIXTURE, seed.cursor + 1);
    let mut start = seed.cursor + 1;
    while start <= seed.to_block {
        let end = (start + seed.chunk_size - 1).min(seed.to_block);
        if end < seed.to_block {
            cassette = forward::with_block_chain(&cassette, FIXTURE, end + 1);
        }
        start = end + 1;
    }
    let cassette = forward::with_target_ceiling(&cassette, seed.to_block, FIXTURE);
    let (db, _state) = DegenbotDb::open_for_writes(path).unwrap();
    forward::point_market_forward(&db, market_id, &cassette, seed.cursor);
    cassette
}

/// Replay one window's committed cassette through the chunk loop over the
/// seeded harness DB + statement ledger, gate BOTH goldens byte-for-byte,
/// and return the serving snapshot + end-state handle.
fn replay_and_gate(name: &str, expect: &WindowExpectations) -> ReplayRun {
    let seed = read_seed(name);
    let bytes = degenbot_rpc::cassette::read_artifact(cassette_path(name))
        .unwrap_or_else(|e| panic!("{name}: committed cassette must exist: {e}"));
    verify_cassette_bytes(&bytes).unwrap_or_else(|e| panic!("{name}: drift gate RED: {e}"));
    let cassette = Cassette::from_json_bytes(&bytes).expect("a valid v1 cassette");

    let dir = TempDir::new().unwrap();
    let (db_path, market_id) = seeded_db(dir.path(), "golden.db", &seed);
    let cassette = forward_cassette(&db_path, market_id, &cassette, &seed);
    let transport = CassetteReplayTransport::new(cassette);

    let (ledger, _state) = LedgerDb::open_for_writes(&db_path).unwrap();
    let report = ForwardRun::to(CHAIN_ID, market_id, seed.to_block, seed.chunk_size)
        .run(ledger.db(), transport.as_alloy_provider().provider_arc())
        .unwrap_or_else(|e| panic!("{name}: the replayed span must commit cleanly: {e}"));
    assert_eq!(
        report.chunks_committed, expect.chunks,
        "{name}: the recorded span commits the pinned chunk count"
    );

    let records = ledger.records().expect("the capture session is armed");
    let ledger_json = ledger_golden_json(&records);
    check_or_regen(name, &ledger_json, &ledger_golden_path(name));

    let conn = ledger.db().lock();
    let dump_json = dump_tables_golden_json(&conn, DUMP_TABLES).expect("dump");
    drop(conn);
    check_or_regen(name, &dump_json, &dump_golden_path(name));

    forward::assert_forward_evidence(
        ledger.db(),
        &db_path,
        market_id,
        seed.to_block,
        &report
            .terminal
            .expect("a run that committed a chunk reports the anchor it committed"),
        StopReason::TargetComplete,
    );

    let db_path = dir.keep().join("golden.db");
    ReplayRun {
        served: transport.served_snapshot(),
        db_path,
    }
}

/// A probe replay through the statement ledger: no golden gates (the probe
/// mutates inputs on purpose), but the ledger trace IS captured so a probe
/// can compare its SQL shape against the committed golden.
fn replay_probe(name: &str, seed: &SeedManifest, cassette: &Cassette) -> ProbeRun {
    replay_probe_capture(name, seed, cassette)
        .unwrap_or_else(|(e, _)| panic!("{name}: the probe replay must commit cleanly: {e}"))
}

/// The capture variant: a probe whose MUTATION is expected to make the run
/// fail loud keeps the failure message AND the serving snapshot (the gap
/// between requests answered and ledger entries served is the unrecorded
/// call's fingerprint, independent of error-message formatting).
fn replay_probe_capture(
    name: &str,
    seed: &SeedManifest,
    cassette: &Cassette,
) -> Result<ProbeRun, (String, ServedSnapshot)> {
    let dir = TempDir::new().unwrap();
    let (db_path, market_id) = seeded_db(dir.path(), "probe.db", seed);
    let cassette = forward_cassette(&db_path, market_id, cassette, seed);
    let transport = CassetteReplayTransport::new(cassette);
    let (ledger, _state) = LedgerDb::open_for_writes(&db_path).unwrap();
    let run = ForwardRun::to(CHAIN_ID, market_id, seed.to_block, seed.chunk_size)
        .run(ledger.db(), transport.as_alloy_provider().provider_arc());
    match run {
        Ok(_) => {
            let records = ledger.records().expect("the capture session is armed");
            let ledger_json = ledger_golden_json(&records);
            let db_path = dir.keep().join("probe.db");
            Ok(ProbeRun {
                served: transport.served_snapshot(),
                db_path,
                ledger: ledger_json,
            })
        }
        Err(e) => Err((format!("{name}: {e}"), transport.served_snapshot())),
    }
}

/// A probe's products: the serving snapshot, the end-state handle, and the
/// statement-ledger trace (the SQL-shape discriminator).
struct ProbeRun {
    served: ServedSnapshot,
    db_path: std::path::PathBuf,
    ledger: String,
}

/// The count of statements whose SQL contains `needle` in a ledger golden.
fn ledger_statement_count(ledger_json: &str, needle: &str) -> usize {
    let v: Value = serde_json::from_str(ledger_json).unwrap();
    v["statements"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|s| s["sql"].as_str().unwrap_or("").contains(needle))
        .count()
}

fn scalar(db_path: &Path, sql: &str) -> i64 {
    let conn = rusqlite::Connection::open(db_path).unwrap();
    conn.query_row(sql, [], |row| row.get(0)).unwrap()
}

/// The mutated cassette: rewrite exactly ONE recorded `eth_call` answer and
/// re-sign it through the writer's own digest fn (so the drift gate stays
/// green while the served answer changes).
fn mutate_one_eth_call(cassette: &mut Cassette, key_marker: &str, new_word: u64) -> usize {
    let mut mutated = 0usize;
    for (key, entry) in &mut cassette.entries {
        if !key.contains("eth_call") || key.contains("eth_getLogs") || !key.contains(key_marker) {
            continue;
        }
        if let CassetteResponse::Success { result } = &mut entry.response {
            *result = Value::String(format!("0x{new_word:064x}"));
            entry.digest = entry_digest(&entry.response);
            mutated += 1;
        }
    }
    mutated
}

/// live-invariant gate (ADR-087 D2): watches the committed wave-4 cassette surfaces against live updater output; not tripwire precedent.
#[test]
#[expect(clippy::too_many_lines)]
fn wave4_upgrade_span_replays_to_the_committed_goldens() {
    // ── the committed surfaces (pinned before any replay) ────────────────
    for expect in WINDOWS {
        let bytes = degenbot_rpc::cassette::read_artifact(cassette_path(expect.name)).unwrap();
        verify_cassette_bytes(&bytes).unwrap_or_else(|e| panic!("{}: {e}", expect.name));
        let cassette = Cassette::from_json_bytes(&bytes).unwrap();
        let calls = cassette
            .entries
            .keys()
            .filter(|k| k.contains("eth_call") && !k.contains("eth_getLogs"))
            .count();
        let logs = cassette
            .entries
            .keys()
            .filter(|k| k.contains("eth_getLogs"))
            .count();
        assert_eq!(
            calls as u64, expect.eth_calls,
            "{}: committed eth_call surface drifted",
            expect.name
        );
        assert_eq!(
            logs as u64, expect.get_logs,
            "{}: committed getLogs surface drifted",
            expect.name
        );
    }

    // ── the drift-gated replays (one serialized pass) ────────────────────
    let mut gho_run = None;
    for expect in WINDOWS {
        let run = replay_and_gate(expect.name, expect);
        assert_eq!(
            run.served.served, expect.served,
            "{}: the served round-trip count is the pinned surface",
            expect.name
        );
        assert_eq!(
            run.served
                .per_method
                .get("eth_getLogs")
                .map_or(0, |m| m.served),
            expect.get_logs,
            "{}: the six getLogs passes per chunk",
            expect.name
        );
        assert_eq!(
            run.served
                .per_method
                .get("eth_call")
                .map_or(0, |m| m.served),
            expect.eth_calls,
            "{}: the pinned eth_call count",
            expect.name
        );
        assert_eq!(
            run.served
                .per_method
                .get("debug_traceTransaction")
                .map_or(0, |m| m.served),
            expect.traces,
            "{}: traces are acquired only for the transactions whose legs are named by a call",
            expect.name
        );
        assert_eq!(
            run.served
                .per_method
                .get("eth_chainId")
                .map_or(0, |m| m.served),
            expect.chain_ids,
            "{}: the run-scoped chain binding is paid once per run (the stored claim's \
             proof plus the binding), never once per candidate height",
            expect.name
        );
        if expect.name == "w4_aave_gho_deprecation_then_discount_read_in_chunk" {
            gho_run = Some(run);
        }
    }

    // ── the multi-chunk span's upgrade revisions land on the assets ──────
    //
    // Every leg the span upgrades carries the revision its event resolved: the
    // 48 aTokens and 47 of the 48 vTokens at revision 3, and the GHO vToken at
    // the deprecation revision 4. The generation lineage the legacy pipeline
    // journaled is not a forward chunk's evidence (ADR-111 D3/D4), so the
    // revision columns — not generation rows — are the forward run's observable.
    let gho_run = gho_run.expect("the GHO/discount window replayed");
    assert_eq!(
        scalar(
            &gho_run.db_path,
            "SELECT COUNT(*) FROM aave_v3_assets WHERE a_token_revision = 3"
        ),
        48,
        "every aToken the span upgrades carries its event's revision"
    );
    assert_eq!(
        scalar(
            &gho_run.db_path,
            "SELECT COUNT(*) FROM aave_v3_assets WHERE v_token_revision = 3"
        ),
        47,
        "every non-GHO vToken the span upgrades carries its event's revision"
    );
    assert_eq!(
        scalar(
            &gho_run.db_path,
            "SELECT COUNT(*) FROM aave_v3_assets WHERE v_token_revision = 4"
        ),
        1,
        "the GHO vToken lands at the deprecation revision"
    );
    assert_eq!(
        scalar(&gho_run.db_path, "SELECT COUNT(*) FROM aave_v3_generations"),
        0,
        "a forward chunk writes no generation lineage: the journaled pipeline's evidence \
         is not a completeness claim (ADR-111 D3/D4)"
    );

    // ── control: no Upgraded in the span, revisions unchanged ────────────
    let control = WINDOWS[0].name;
    let control_run = replay_and_gate(control, &WINDOWS[0]);
    assert_eq!(
        scalar(
            &control_run.db_path,
            "SELECT COUNT(*) FROM aave_v3_assets WHERE a_token_revision != 1 OR v_token_revision != 1"
        ),
        0,
        "control: no revision moved"
    );

    // ── W1: a single aToken upgrade; mutate the answer, one asset moves ──
    let w1 = WINDOWS[1].name;
    let w1_seed = read_seed(w1);
    let mut w1_cassette = Cassette::from_json_bytes(
        &degenbot_rpc::cassette::read_artifact(cassette_path(w1)).unwrap(),
    )
    .unwrap();
    let mutated = mutate_one_eth_call(
        &mut w1_cassette,
        "0x366ae337897223aea70e3ebe1862219386f20593",
        1,
    );
    assert_eq!(mutated, 1, "W1: exactly the one upgrade answer was mutated");
    let w1_probe = replay_probe(w1, &w1_seed, &w1_cassette);
    assert_eq!(
        w1_probe.served.served, WINDOWS[1].served,
        "W1 probe: the mutated answer is served from the same key (same round trips)"
    );
    assert_eq!(
        scalar(
            &w1_probe.db_path,
            "SELECT COUNT(*) FROM aave_v3_assets WHERE a_token_revision = 2"
        ),
        0,
        "W1 probe: the mutated answer (1) leaves no asset at revision 2 — the dump gate is LOUD"
    );

    // ── W4: mutate ONE of the 120 vToken answers -> exactly that asset ───
    let w4 = WINDOWS[3].name;
    let w4_seed = read_seed(w4);
    let mut w4_cassette = Cassette::from_json_bytes(
        &degenbot_rpc::cassette::read_artifact(cassette_path(w4)).unwrap(),
    )
    .unwrap();
    // The GHO vToken implementation at the W4 block (the recorded 6->5 answer).
    let w4_mutated = mutate_one_eth_call(
        &mut w4_cassette,
        "0xc4bea6ff17879e27f266909397e5e0ad3d301946",
        3,
    );
    assert_eq!(w4_mutated, 1, "W4: exactly one vToken answer was mutated");
    let w4_probe = replay_probe(w4, &w4_seed, &w4_cassette);
    assert_eq!(
        scalar(
            &w4_probe.db_path,
            "SELECT COUNT(*) FROM aave_v3_assets WHERE v_token_revision = 3"
        ),
        1,
        "W4 probe: exactly one asset carries the mutated revision"
    );
    assert_eq!(
        scalar(
            &w4_probe.db_path,
            "SELECT COUNT(*) FROM aave_v3_assets WHERE v_token_revision = 5"
        ),
        59,
        "W4 probe: the other 59 vToken-upgraded assets keep the recorded revision"
    );
    assert_ne!(
        w4_probe.ledger,
        std::fs::read_to_string(ledger_golden_path(w4)).unwrap(),
        "W4 probe: the single-asset mutation diverges from the committed ledger"
    );

    // ── W2: flip the GHO vToken answer below the deprecation revision ────
    let w2 = WINDOWS[4].name;
    let w2_seed = read_seed(w2);
    let w2_committed_ledger = std::fs::read_to_string(ledger_golden_path(w2)).unwrap();
    assert!(
        ledger_statement_count(&w2_committed_ledger, "v_gho_discount_token = NULL") > 0,
        "W2 committed: the GHO rev-4 upgrade runs the discount-deprecation clear"
    );
    let mut w2_cassette = Cassette::from_json_bytes(
        &degenbot_rpc::cassette::read_artifact(cassette_path(w2)).unwrap(),
    )
    .unwrap();
    // The GHO vToken impl at the W2 block (the recorded rev-4 answer):
    // flipping it to 3 must suppress the deprecation side effect.
    let w2_mutated = mutate_one_eth_call(
        &mut w2_cassette,
        "0x9b2b73f9ddd830f82d61520388ccf4fc048f9953",
        3,
    );
    assert_eq!(
        w2_mutated, 1,
        "W2: exactly the GHO vToken answer was mutated"
    );
    let w2_probe = replay_probe(w2, &w2_seed, &w2_cassette);
    assert_eq!(
        ledger_statement_count(&w2_probe.ledger, "v_gho_discount_token = NULL"),
        0,
        "W2 probe: a rev-3 GHO answer suppresses the deprecation clear"
    );
    assert_eq!(
        scalar(
            &w2_probe.db_path,
            "SELECT COUNT(*) FROM aave_v3_assets WHERE v_token_revision = 4"
        ),
        0,
        "W2 probe: the GHO asset's vToken revision moved off 4 — only that asset changed"
    );

    // ── the deprecation upgrade INTERIOR to a chunk, a GHO borrow after
    //    it in the same chunk (the per-tx revision re-resolve pin) ─────────
    let w6 = WINDOWS[5].name;
    let w6_bytes = degenbot_rpc::cassette::read_artifact(cassette_path(w6)).unwrap();
    // The committed corpus records the deprecated-zero path for the
    // post-upgrade borrow: NO getDiscountPercent call exists after the
    // in-chunk upgrade. Pin the absence, the deprecation clear in the
    // ledger, and the borrow's user row at gho_discount = 0.
    let w6_committed = Cassette::from_json_bytes(&w6_bytes).unwrap();
    assert_eq!(
        w6_committed
            .entries
            .keys()
            .filter(|k| k.contains(GET_DISCOUNT_PERCENT_SELECTOR))
            .count(),
        0,
        "W6 committed: no getDiscountPercent call after the in-chunk deprecation"
    );
    assert!(
        ledger_statement_count(
            &std::fs::read_to_string(ledger_golden_path(w6)).unwrap(),
            "v_gho_discount_token = NULL"
        ) > 0,
        "W6 committed: the interior GHO upgrade fires the deprecation clear"
    );
    let w6_green = replay_and_gate(w6, &WINDOWS[5]);
    assert_eq!(
        scalar(
            &w6_green.db_path,
            "SELECT COUNT(*) FROM aave_v3_users WHERE address = \
             '0x16b89Fe79fd4fbc3b53EDc58B481EE538BcFFD93' AND gho_discount = 0"
        ),
        1,
        "W6: the post-upgrade borrow's first-encounter user lands at the deprecated-zero discount"
    );
    // The stale-revision counterfactual: serving the PRE-upgrade revision
    // answer (3) for the post-upgrade tx — what a chunk-start revision
    // snapshot would serve — sends the discount pre-pass down the rev-3
    // branch: a getDiscountPercent(user) eth_call the corpus does not carry.
    // The replay must fail on the unrecorded call (the transport's fixture-gap
    // contract: a read the capture never served is missing evidence, not a
    // missing method) with a served/request gap as the fingerprint.
    let w6_seed = read_seed(w6);
    let mut w6_cassette = Cassette::from_json_bytes(&w6_bytes).unwrap();
    // The GHO vToken implementation at the window's block (the recorded rev-4
    // answer; an impl unique to the GHO vToken, so no other asset's memo
    // entry shares the mutation).
    let w6_mutated = mutate_one_eth_call(
        &mut w6_cassette,
        "0x9b2b73f9ddd830f82d61520388ccf4fc048f9953",
        3,
    );
    assert_eq!(
        w6_mutated, 1,
        "W6: exactly the GHO vToken revision answer was mutated"
    );
    let (w6_err, w6_served) = replay_probe_capture(w6, &w6_seed, &w6_cassette)
        .err()
        .unwrap_or_else(|| {
            panic!("W6: the stale-revision mutation must fail the replay on the unrecorded call")
        });
    assert!(
        w6_err.contains("cassette: fixture gap"),
        "W6: the failure is the unrecorded-call fixture-gap contract, got {w6_err}"
    );
    assert!(
        w6_served.requests > w6_served.served,
        "W6: the unrecorded getDiscountPercent call shows as a served/request gap"
    );
    // The unmutated cassette replays to BOTH committed goldens byte-for-byte.
    let w6_restored = replay_and_gate(w6, &WINDOWS[5]);
    assert_eq!(
        w6_restored.served.served, WINDOWS[5].served,
        "W6: the restored cassette serves exactly the pinned surface"
    );

    // ── the call-trace evidence a liquidation transaction needs ───────────
    // A liquidation's collateral leg is named by a CALL, so its receipt alone is
    // not evidence (ADR-105 D2). Deleting one recorded trace refuses the run at
    // acquisition — before the chunk's transaction opens — and the run stops
    // asking for anything else.
    let trace_key = w6_committed
        .entries
        .keys()
        .find(|key| key.contains("debug_traceTransaction"))
        .expect("the wide window records one trace per liquidation transaction")
        .clone();
    let mut missing_trace = Cassette::from_json_bytes(&w6_bytes).unwrap();
    missing_trace.entries.remove(&trace_key);
    let (missing_err, missing_served) = replay_probe_capture(w6, &w6_seed, &missing_trace)
        .err()
        .unwrap_or_else(|| panic!("W6: a liquidation with no trace cannot be parsed receipt-only"));
    assert!(
        missing_err.contains("transaction evidence")
            && missing_err.contains("debug_traceTransaction"),
        "W6: the refusal is the evidence class, at the trace read, got {missing_err}"
    );
    assert!(
        missing_served
            .per_method
            .get("debug_traceTransaction")
            .map_or(0, |m| m.served)
            > 0,
        "W6: the liquidation's trace was requested, and the corpus lacks it"
    );

    // A node that cannot serve the tracer is a capability statement, not a
    // transient fault: the same refusal class, named as unsupported (ADR-105
    // D11), never retried into working.
    let mut unsupported_trace = Cassette::from_json_bytes(&w6_bytes).unwrap();
    let entry = unsupported_trace
        .entries
        .get_mut(&trace_key)
        .expect("the trace entry is present");
    let response = CassetteResponse::Failure {
        error: serde_json::json!({
            "code": -32601,
            "message": "the method debug_traceTransaction does not exist/is not available",
        }),
    };
    entry.digest = entry_digest(&response);
    entry.response = response;
    let (unsupported_err, _) = replay_probe_capture(w6, &w6_seed, &unsupported_trace)
        .err()
        .unwrap_or_else(|| panic!("W6: a tracer-less endpoint cannot serve a liquidation"));
    assert!(
        unsupported_err.contains("is not served by this endpoint"),
        "W6: the refusal names the endpoint's missing trace capability, got {unsupported_err}"
    );
}
