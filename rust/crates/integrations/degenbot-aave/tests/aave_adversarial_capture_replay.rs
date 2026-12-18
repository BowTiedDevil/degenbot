//! The aave-side adversarial capture replay gate: every capture the
//! node-free generator manufactured
//! (`generate_aave_adversarial_captures` — a `degenbot-fixture-tools` binary at
//! `rust/tools/fixture-tools/src/bin/generate_aave_adversarial_captures/main.rs`
//! by the fixture-tools migration, run by `just check-aave-captures`; it was the
//! facade's `--example` before that, and this suite's fixtures are the same bytes
//! either way) replays through the REAL `run_aave_sync` forward
//! driver over the committed cassette BYTES and must reproduce BOTH committed
//! SQL goldens byte-for-byte — the same drift gate the live-recorded corpus and
//! the EVM-oracle captures run under.
//!
//! The captures are execution products of the scripted actor contracts
//! (`degenbot_simulation::capture::actor` — real `LOG` opcodes, real call
//! frames, real served `eth_call` returns on the fixture EVM). The replay
//! re-issues the updater's exact RPC surface over the seeded harness DB; the
//! statement-ledger + DB-dump goldens pin the SQL trace and the end state.
//!
//! Per-scenario teeth (the adversarial contracts the capture program pins):
//!
//! `w3_aave_cross_tx_fact_dependence` — the `ChunkSubstrate` overlay case:
//! the recorded RPC surface is the rt-gate shape (6 getLogs passes +
//! exactly ONE `getDiscountPercent` `eth_call`, pinned at tx N's block 1001);
//! tx N+1's pre-pass reads the user row tx N's apply created IN-CHUNK. 7
//! served round trips, never 9: a committed-DB fact phase re-issues or drops
//! the call, and both shapes go loud here — the re-issued 1002 call has no
//! recorded entry (fixture gap), the dropped 1001 call shows in the serving
//! counts (the overlay probe).
//!
//! `w3_aave_upgraded_boundary_revision_memo` — the two same-impl
//! `DEBT_TOKEN_REVISION()` probes are TWO recorded entries, one per block
//! tag (the `RevisionMemo` block lane); mutating the recorded post-upgrade
//! answer flows into the applied revision and the dump gate goes LOUD — the
//! stale pre-upgrade memo value is never served (the boundary probe).
//!
//! `w3_aave_emode_zero_oracle_source` — the zero-is-a-value encoding
//! decision on `aave_v3_emode_categories.price_source`: one configurator tx
//! emits two `EModeCategoryAdded` logs, one naming a real oracle and one the
//! zero address. The column stores the EIP-55 checksum of each answer, so the
//! zero oracle is the zero-address VALUE and never NULL (the by-value pins
//! below are the teeth; dump byte-identity alone would not state which answer
//! produced the row).
//!
//! `w3_aave_discount_revival_fixture` — the named counterfactual: the
//! fixture chain's vToken revision is 1 (< the deprecation revision 4) so
//! the option-(a) fact-run shape stays executable; the provenance
//! label is machine-gated here, and seeding the deprecation revision
//! collapses the RPC shape (the revival probe).
//!
//! `w3_aave_price_source_resolution` — the reserve arm's
//! `ReserveInitialized` -> `getSourceOfAsset` resolution, through the corpus at
//! last: five scripted actors and the two proxies' EIP-1967 slots stated in the
//! published state make the chunk read `eth_getStorageAt` (both slots per
//! reserve) and ONE oracle answer per reserve. Reserve A stores the EIP-55
//! checksum of a real source address; reserve B stores the ZERO-ADDRESS VALUE
//! (never NULL) because the oracle answered the zero word. A cold-boot
//! `AssetSourceUpdated` for B, earlier in the chunk than B's initialization,
//! states its positioned effect (one ledger `UPDATE ... SET price_source = ?`,
//! one row) and B's later resolution then replaces the value it stated — the
//! observed half of the `COALESCE`; its preservation branch is unreachable
//! here (the arm always states a value) and stays in-crate.

#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stderr,
    clippy::panic
)]

use std::path::Path;

use degenbot_aave::updater::config_dispatch::ConfigDispatchError;
use degenbot_aave::updater::run::RunError;
use degenbot_aave::updater::ContinuousSyncError;
use degenbot_aave::updater::RevisionChange;
use degenbot_db::fixture::FixtureDb;
use degenbot_db::sql_ledger::{dump_tables_golden_json, ledger_golden_json, LedgerDb};
use degenbot_db::sync::StopReason;
use degenbot_rpc::cassette::{entry_digest, verify_cassette_bytes, Cassette, CassetteResponse};
use degenbot_rpc::cassette_replay::{CassetteReplayTransport, ServedSnapshot};
use serde_json::Value;
use tempfile::TempDir;

mod common;
use common::forward::{self, ForwardRun};

/// The committed adversarial captures (machine-emitted, drift-gated).
fn cassette_path(name: &str) -> String {
    format!(
        concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../../tests/fixtures/cassettes/aave_adversarial/{name}.json"
        ),
        name = name
    )
}

fn ledger_golden_path(name: &str) -> String {
    format!(
        concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../../tests/fixtures/sql_goldens/aave_adversarial/{name}.statement-ledger.json"
        ),
        name = name
    )
}

fn dump_golden_path(name: &str) -> String {
    format!(
        concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../../tests/fixtures/sql_goldens/aave_adversarial/{name}.db-dump.json"
        ),
        name = name
    )
}

/// The pinned span (the generator's `DEPLOY_BLOCK`..`SPAN_TO`; the frames
/// land at 1001/1002 on top of the deploy block).
const SPAN_FROM: u64 = 1000;
const SPAN_TO: u64 = 1002;

/// Independent literals: each scenario's whole served surface under the forward
/// driver — the recorded chunk surface (six getLogs passes, the scenario's
/// `eth_call`s, the headers the candidate-transaction evidence acquires
/// (ADR-105 D2), and the terminal anchor's chain-id and header reads (ADR-105 D1))
/// plus the forward resolution every run pays for: the stored `Forward` claim's
/// proof, the authoritative latest/finalized pair the numeric target is judged
/// against, one exact anchor at each chunk boundary, and ONE run-scoped chain
/// binding — the driver proves the endpoint's chain after startup, and every later
/// lineage and evidence read inherits that observation. The recorded corpus
/// carries no such read: the legacy numeric driver resolved its terminal once and
/// never proved a cursor.
///
/// The totals are per scenario because each scenario's recorded log set resolves
/// its own evidence heights. The scenarios carry no `LiquidationCall`, so none
/// asks for a call trace.
const S1_EXPECTED_RPC_ROUND_TRIPS: u64 = 22;
/// Scenario 4's whole surface: FIVE getLogs passes (address-provider,
/// configurator, pool, oracle, discount-config — no scaled-token pass, the
/// market seeds no reserve), the forward driver's own facts (the `Forward`
/// claim's header proof, one exact anchor per chunk boundary, the run-scoped
/// chain binding, the latest/finalized pair), and ONE transaction receipt for
/// the configurator frame. No `eth_call`: the dispatch is sync.
const S4_EXPECTED_RPC_ROUND_TRIPS: u64 = 19;
/// Scenario 5's whole surface: six getLogs passes, the forward driver's own
/// facts, one receipt per candidate transaction, FIVE `eth_call` answers (one
/// `getSourceOfAsset` per reserve plus the metadata burst per reserve and the
/// memo-hit revision batch, both through Multicall3), and FOUR
/// `eth_getStorageAt` reads (both proxies of both reserves).
const S5_EXPECTED_RPC_ROUND_TRIPS: u64 = 30;
const S2_EXPECTED_RPC_ROUND_TRIPS: u64 = 23;
const S3_EXPECTED_RPC_ROUND_TRIPS: u64 = 22;

/// The pinned chain literals (the generator's `ACTOR_PINS` + free literals;
/// a frame-sequence change fails these loudly at generation time). Each
/// scenario deploys on a fresh driver, so the k-th CREATE lands at the same
/// (sender, nonce) address across scenarios. The EIP-55 checksummed forms
/// feed the DB seed (the substrate parses strictly); the recorded ledger
/// keys carry alloy's lowercase serialization, so the key comparisons use
/// the lowercase forms.
const POOL_ACTOR: &str = "0xBd770416a3345F91E4B34576cb804a576fa48EB1";
const SECOND_DEPLOY_ACTOR: &str = "0x5a443704dd4B594B382c22a083e2BD3090A6feF3";
const THIRD_DEPLOY_ACTOR: &str = "0x47e9Fbef8C83A1714F1951F142132E6e90F5fa5D";
const POOL_ACTOR_LOWER: &str = "0xbd770416a3345f91e4b34576cb804a576fa48eb1";
const SECOND_DEPLOY_ACTOR_LOWER: &str = "0x5a443704dd4b594b382c22a083e2bd3090a6fef3";
const S1_USER: &str = "0xa1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1";
/// The same address in the substrate's stored (EIP-55) form — the pre-seed
/// insert and the row pin use it; a checksum-algorithm change fails these
/// pins loudly (the probe's rt gate then reads 7, not 6).
const S1_USER_CHECKSUMMED: &str = "0xA1A1a1a1A1A1A1A1A1a1a1a1a1a1A1A1a1A1a1a1";
const W3_GHO: &str = "0x4040404040404040404040404040404040404040";
const W3_ATOKEN: &str = "0x4141414141414141414141414141414141414141";
const W3_ADDRESS_PROVIDER: &str = "0x7070707070707070707070707070707070707070";
const W3_CONFIGURATOR: &str = "0x7272727272727272727272727272727272727272";
const W3_PRICE_ORACLE: &str = "0x7474747474747474747474747474747474747474";
const W3_S2_POOL: &str = "0x5050505050505050505050505050505050505050";
const W3_S2_UNDERLYING_1: &str = "0x5151515151515151515151515151515151515151";
const W3_S2_ATOKEN_1: &str = "0x5252525252525252525252525252525252525252";
const W3_S2_UNDERLYING_2: &str = "0x5353535353535353535353535353535353535353";
const W3_S2_ATOKEN_2: &str = "0x5454545454545454545454545454545454545454";
/// The scenario-4 pool row (no pool logs; its getLogs pass serves nothing).
const W3_S4_POOL: &str = "0x5656565656565656565656565656565656565656";
/// The scenario-4 non-zero category oracle, in the substrate's stored (EIP-55)
/// form — the pin a checksum-algorithm change fails. It is NOT the emitted
/// literal: the stored column is the checksum, which is why this pin states
/// the checksumming step itself.
const W3_S4_ORACLE_CHECKSUMMED: &str = "0xABaBaBaBABabABabAbAbABAbABabababaBaBABaB";
/// The zero address's checksummed form: what the zero-oracle category stores.
/// Not NULL — the zero answer is a VALUE.
const ZERO_ADDRESS_CHECKSUMMED: &str = "0x0000000000000000000000000000000000000000";
/// The scenario-5 pool row (no pool logs; its getLogs pass serves nothing).
const W3_S5_POOL: &str = "0x5757575757575757575757575757575757575757";
/// Scenario 5's deployed oracle (the 4th CREATE on a fresh driver): the contract
/// the reserve arm's `getSourceOfAsset` reads target and one getLogs pass
/// filters on.
const S5_ORACLE_ACTOR: &str = "0x8Be503bcdEd90ED42Eff31f56199399B2b0154CA";
const S5_ORACLE_ACTOR_LOWER: &str = "0x8be503bcded90ed42eff31f56199399b2b0154ca";
/// Scenario 5's deployed configurator (the 5th CREATE): the emitter the
/// reserve-init log pass filters on.
const S5_CONFIGURATOR_ACTOR: &str = "0x47c5e40890bcE4a473A49D7501808b9633F29782";
/// The Multicall3 address the metadata and revision batches dispatch to (alloy
/// serializes addresses lowercased, so the recorded-key comparisons do too).
const MULTICALL3_ADDRESS_LOWER: &str = "0xca11bde05977b3631167028862be2a173976ca11";
/// Reserve A's stored `price_source`: the EIP-55 checksum of the oracle's
/// non-zero answer — NOT the emitted literal's casing, so this pin states the
/// checksumming step itself.
const W3_S5_SOURCE_CHECKSUMMED: &str = "0xCdCDCdCdcdcdcdCdcDcDCdcDcDCdCdcdCdcDCDcD";
/// The `AssetSourceUpdated` writer's statement: one row, stated at the event's
/// own position (the cold-boot evidence that must not be a silent drop).
const ASSET_SOURCE_UPDATED_STATEMENT: &str =
    "UPDATE aave_v3_assets SET price_source = ? WHERE id = ?";
/// The reserve-initialized writer's statement: the COALESCE-update both
/// initializations restate.
const RESERVE_INITIALIZED_STATEMENT: &str = "UPDATE aave_v3_assets SET a_token_id = ?, a_token_revision = ?, v_token_id = ?, v_token_revision = ?, price_source = COALESCE(?, price_source) WHERE id = ?";

/// The seeded aToken/vToken revision (era-accurate for the discount-era
/// fixture chain; the revival probe seeds the deprecation revision instead).
const SEED_TOKEN_REVISION: i64 = 1;
/// The deprecation revision (the revival probe's premise-killer), read from the
/// revision policy rather than restated.
fn gho_discount_deprecation_revision() -> i64 {
    i64::from(RevisionChange::GhoDiscountRetirement.introduced_at())
}
/// The seeded `POOL`/`POOL_CONFIGURATOR` revisions (the generator's seed shape).
const SEED_POOL_REVISION: i64 = 11;
const SEED_CONFIGURATOR_REVISION: i64 = 8;
/// The Aave V3 Ethereum bootstrap block (the seed's market stamp).
const AAVE_BOOTSTRAP_BLOCK: i64 = 16_291_070;

/// The tables one Aave chunk apply touches (the dump's fixed order).
const DUMP_TABLES: &[&str] = &[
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
];

/// One reserve asset's seed row set.
struct ReserveSeed {
    underlying: &'static str,
    a_token: &'static str,
    v_token: String,
    gho_link: bool,
}

/// Regenerate-and-diff (ADR-068 D4): with `REGENERATE_SQL_GOLDENS=1` the gate
/// writes the golden instead of comparing — the pipeline that writes the
/// artifact is the same one the gate runs, so a stale comparison is theater.
fn regen_requested() -> bool {
    std::env::var("REGENERATE_SQL_GOLDENS").is_ok_and(|v| v != "0")
}

fn check_or_regen(name: &str, kind: &str, produced: &str, golden_path: &str) {
    if regen_requested() {
        std::fs::write(golden_path, produced).expect("write the regenerated golden");
        eprintln!("regenerated {name} {kind} at {golden_path}");
    } else {
        let committed = std::fs::read_to_string(golden_path)
            .unwrap_or_else(|e| panic!("{name}: committed {kind} golden must exist: {e}"));
        assert_eq!(
            produced, committed,
            "{name}: {kind} drift — regenerate with REGENERATE_SQL_GOLDENS=1 only if the \
             chunk loop's SQL surface legitimately changed"
        );
    }
}

/// The scenario under replay: the seeded pool + reserve assets.
enum ScenarioSeed {
    /// `w3_aave_cross_tx_fact_dependence`.
    S1,
    /// `w3_aave_upgraded_boundary_revision_memo`.
    S2,
    /// `w3_aave_discount_revival_fixture`.
    S3,
    /// `w3_aave_emode_zero_oracle_source`.
    S4,
    /// `w3_aave_price_source_resolution`.
    S5,
}

impl ScenarioSeed {
    fn pool(&self) -> &'static str {
        match self {
            Self::S1 | Self::S3 => POOL_ACTOR,
            Self::S2 => W3_S2_POOL,
            Self::S4 => W3_S4_POOL,
            Self::S5 => W3_S5_POOL,
        }
    }

    /// The seeded `POOL_CONFIGURATOR` row: the emitter the reserve-init log
    /// pass filters on. Scenario 4's configurator is the deployed actor that
    /// emits the `EModeCategoryAdded` logs, so it is that scenario's FIRST
    /// CREATE — the coordinate every scenario's first deploy lands at.
    fn configurator(&self) -> &'static str {
        match self {
            Self::S1 | Self::S2 | Self::S3 => W3_CONFIGURATOR,
            Self::S4 => POOL_ACTOR,
            Self::S5 => S5_CONFIGURATOR_ACTOR,
        }
    }

    /// The seeded `PRICE_ORACLE` row: the contract the reserve arm's
    /// `getSourceOfAsset` read targets. Scenario 5 deploys its own (one oracle
    /// answering per reserve); the rest share the fixture literal.
    fn oracle(&self) -> &'static str {
        match self {
            Self::S1 | Self::S2 | Self::S3 | Self::S4 => W3_PRICE_ORACLE,
            Self::S5 => S5_ORACLE_ACTOR,
        }
    }

    fn reserves(&self) -> Vec<ReserveSeed> {
        match self {
            Self::S4 | Self::S5 => Vec::new(),
            Self::S1 | Self::S3 => vec![ReserveSeed {
                underlying: W3_GHO,
                a_token: W3_ATOKEN,
                v_token: SECOND_DEPLOY_ACTOR.to_string(),
                gho_link: true,
            }],
            Self::S2 => vec![
                ReserveSeed {
                    underlying: W3_S2_UNDERLYING_1,
                    a_token: W3_S2_ATOKEN_1,
                    v_token: SECOND_DEPLOY_ACTOR.to_string(),
                    gho_link: false,
                },
                ReserveSeed {
                    underlying: W3_S2_UNDERLYING_2,
                    a_token: W3_S2_ATOKEN_2,
                    v_token: THIRD_DEPLOY_ACTOR.to_string(),
                    gho_link: false,
                },
            ],
        }
    }
}

/// Seed the harness DB the generator's recording flow builds (the
/// `aave_config_cassette_replay` seeding shape): the market row at the
/// bootstrap block, the warm-boot contract rows with their revisions, the
/// span cursor, and the reserve assets. Returns `(db path, market id)`.
fn seeded_db(
    dir: &Path,
    file_name: &str,
    seed: &ScenarioSeed,
    reserves: &[ReserveSeed],
    span_from: u64,
    token_revision: i64,
) -> (std::path::PathBuf, i64) {
    let path = dir.join(file_name);
    let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
    let market_id = {
        let conn = db.lock();
        conn.execute(
            "INSERT INTO aave_v3_markets (chain_id, name, active, last_update_block) \
             VALUES (?1, ?2, 1, ?3)",
            rusqlite::params![1i64, "Aave Ethereum Market", AAVE_BOOTSTRAP_BLOCK],
        )
        .unwrap();
        let market_id = conn.last_insert_rowid();
        for (name, address, revision) in [
            ("POOL_ADDRESS_PROVIDER", W3_ADDRESS_PROVIDER, None),
            ("POOL", seed.pool(), Some(SEED_POOL_REVISION)),
            (
                "POOL_CONFIGURATOR",
                seed.configurator(),
                Some(SEED_CONFIGURATOR_REVISION),
            ),
            ("PRICE_ORACLE", seed.oracle(), None),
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
        for reserve in reserves {
            let (underlying_name, underlying_symbol, underlying_decimals) = if reserve.gho_link {
                (Some("Gho Token"), Some("GHO"), Some(18))
            } else {
                (None, None, None)
            };
            let underlying_id = FixtureDb::get_or_create_erc20_token_on_conn(
                &conn,
                1,
                reserve.underlying,
                underlying_name,
                underlying_symbol,
                underlying_decimals,
            )
            .unwrap();
            let a_token_id = FixtureDb::get_or_create_erc20_token_on_conn(
                &conn,
                1,
                reserve.a_token,
                None,
                None,
                None,
            )
            .unwrap();
            let v_token_id = FixtureDb::get_or_create_erc20_token_on_conn(
                &conn,
                1,
                &reserve.v_token,
                None,
                None,
                None,
            )
            .unwrap();
            let gho_link = if reserve.gho_link {
                Some(
                    FixtureDb::get_or_create_gho_token_on_conn(&conn, 1, reserve.underlying)
                        .unwrap(),
                )
            } else {
                None
            };
            FixtureDb::apply_reserve_initialized_on_conn(
                &conn,
                market_id,
                underlying_id,
                a_token_id,
                token_revision,
                v_token_id,
                token_revision,
                None,
                gho_link,
            )
            .unwrap();
        }
        market_id
    };
    (path, market_id)
}

/// One replay's products: the serving snapshot (the rt gate reads it) and
/// the KEPT replayed DB path (the end-state pins read it; the temp dir is
/// `keep()`ed — the EVM-oracle suite's persistence shape for post-run reads).
struct ReplayRun {
    served: ServedSnapshot,
    db_path: std::path::PathBuf,
}

/// The seeded market pointed at the capture's pre-span block as a `Forward`
/// claim, proved against the header the capture records for it. The recording
/// states every chain fact the forward driver reads — the claim's own header
/// proof, the chunk boundary anchors, the run-scoped chain binding, and the
/// authoritative latest/finalized pair — so the replay states none of them.
fn forward_cassette(path: &Path, market_id: i64, cassette: &Cassette) -> Cassette {
    let (db, _state) = FixtureDb::open_for_writes(path).unwrap();
    forward::point_market_forward(&db, market_id, cassette, SPAN_FROM - 1);
    cassette.clone()
}

/// Replay one scenario's committed cassette through the chunk loop over the
/// seeded harness DB + statement ledger, gate BOTH goldens byte-for-byte,
/// and return the serving snapshot + end-state handle.
fn replay_and_gate(name: &str, seed: &ScenarioSeed) -> ReplayRun {
    let bytes = degenbot_rpc::cassette::read_artifact(cassette_path(name))
        .unwrap_or_else(|e| panic!("{name}: committed cassette must exist: {e}"));
    verify_cassette_bytes(&bytes).unwrap_or_else(|e| panic!("{name}: drift gate RED: {e}"));
    let cassette = Cassette::from_json_bytes(&bytes).expect("a valid v1 cassette");

    let dir = TempDir::new().unwrap();
    let (db_path, market_id) = seeded_db(
        dir.path(),
        "golden.db",
        seed,
        &seed.reserves(),
        SPAN_FROM,
        SEED_TOKEN_REVISION,
    );
    let cassette = forward_cassette(&db_path, market_id, &cassette);
    let transport = CassetteReplayTransport::new(cassette);

    let (ledger, _state) = LedgerDb::open_for_writes(&db_path).unwrap();
    let report = ForwardRun::to(1, market_id, SPAN_TO, SPAN_TO - SPAN_FROM + 1)
        .run(ledger.db(), transport.as_alloy_provider().provider_arc())
        .unwrap_or_else(|e| panic!("{name}: the replayed chunk must commit cleanly: {e}"));
    assert_eq!(
        report.chunks_committed, 1,
        "{name}: the whole recorded span is one chunk"
    );

    let records = ledger.records().expect("the capture session is armed");
    check_or_regen(
        name,
        "statement-ledger",
        &ledger_golden_json(&records),
        &ledger_golden_path(name),
    );

    let conn = ledger.db().lock();
    let dump_json = dump_tables_golden_json(&conn, DUMP_TABLES).expect("dump the touched tables");
    drop(conn);
    check_or_regen(name, "DB-dump", &dump_json, &dump_golden_path(name));

    forward::assert_forward_evidence(
        ledger.db(),
        &db_path,
        market_id,
        SPAN_TO,
        StopReason::TargetComplete,
        forward::CursorOrigin::Continuous,
    );

    let db_path = dir.keep().join("golden.db");
    ReplayRun {
        served: transport.served_snapshot(),
        db_path,
    }
}

/// A probe replay: no golden gates (the probe mutates the inputs on
/// purpose). `pre_seed_user` inserts a committed `aave_v3_users` row BEFORE
/// the run — the committed-DB fact-phase view; `token_revision` overrides
/// the seeded asset revision (the revival probe's premise killer);
/// `replace_cassette` swaps the parsed cassette wholesale (the boundary
/// probe's mutated answer).
fn replay_probe(
    name: &str,
    seed: &ScenarioSeed,
    token_revision: i64,
    pre_seed_user: Option<&str>,
    replace_cassette: Option<Cassette>,
) -> ReplayRun {
    let bytes = degenbot_rpc::cassette::read_artifact(cassette_path(name))
        .unwrap_or_else(|e| panic!("{name}: committed cassette must exist: {e}"));
    verify_cassette_bytes(&bytes).unwrap_or_else(|e| panic!("{name}: drift gate RED: {e}"));
    let parsed = Cassette::from_json_bytes(&bytes).expect("a valid v1 cassette");

    let dir = TempDir::new().unwrap();
    let (db_path, market_id) = seeded_db(
        dir.path(),
        "probe.db",
        seed,
        &seed.reserves(),
        SPAN_FROM,
        token_revision,
    );
    if let Some(user) = pre_seed_user {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        let stored = if user == S1_USER {
            S1_USER_CHECKSUMMED
        } else {
            user
        };
        conn.execute(
            "INSERT INTO aave_v3_users (market_id, address, e_mode, gho_discount, \
             isolation_mode_debt) VALUES (?1, ?2, 0, 0, '0')",
            rusqlite::params![market_id, stored],
        )
        .unwrap();
    }
    let cassette = forward_cassette(&db_path, market_id, &replace_cassette.unwrap_or(parsed));
    let transport = CassetteReplayTransport::new(cassette);
    let (db, _state) = FixtureDb::open_for_writes(&db_path).unwrap();
    ForwardRun::to(1, market_id, SPAN_TO, SPAN_TO - SPAN_FROM + 1)
        .run(&db, transport.as_alloy_provider().provider_arc())
        .unwrap_or_else(|e| panic!("{name}: the probe replay must commit cleanly: {e}"));
    let db_path = dir.keep().join("probe.db");
    ReplayRun {
        served: transport.served_snapshot(),
        db_path,
    }
}

/// A probe replay that EXPECTS a refusal: the same seed, a cassette whose
/// recorded answer the probe mutated. A refused chunk produces no goldens, so a
/// dispatch refusal cannot be a committed artifact — this is where its shape is
/// proven.
fn replay_expecting_refusal(
    name: &str,
    seed: &ScenarioSeed,
    replace: &Cassette,
) -> ContinuousSyncError {
    let dir = TempDir::new().unwrap();
    let (db_path, market_id) = seeded_db(
        dir.path(),
        "refusal.db",
        seed,
        &seed.reserves(),
        SPAN_FROM,
        SEED_TOKEN_REVISION,
    );
    let cassette = forward_cassette(&db_path, market_id, replace);
    let transport = CassetteReplayTransport::new(cassette);
    let (db, _state) = FixtureDb::open_for_writes(&db_path).unwrap();
    match ForwardRun::to(1, market_id, SPAN_TO, SPAN_TO - SPAN_FROM + 1)
        .run(&db, transport.as_alloy_provider().provider_arc())
    {
        Ok(report) => panic!(
            "{name}: the mutated cassette must refuse the chunk, it committed {} chunk(s)",
            report.chunks_committed
        ),
        Err(err) => err,
    }
}

/// The `eth_call` entries the snapshot served (0 when the run issued no
/// `eth_call` at all — `per_method` only records requested methods).
fn served_eth_calls(served: &ServedSnapshot) -> u64 {
    served.per_method.get("eth_call").map_or(0, |m| m.served)
}

fn row_count(db_path: &Path, table: &str) -> i64 {
    let conn = rusqlite::Connection::open(db_path).unwrap();
    conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
        row.get(0)
    })
    .unwrap()
}

fn scalar(db_path: &Path, sql: &str) -> i64 {
    let conn = rusqlite::Connection::open(db_path).unwrap();
    conn.query_row(sql, [], |row| row.get(0)).unwrap()
}

/// The single user row's `(address, gho_discount)` — the row the ops parser
/// created. The address is stored EIP-55-checksummed (the substrate's
/// canonical form; the dump golden normalizes), so the pin lowercases.
fn emode_price_source(db_path: &Path, category_id: i64) -> Option<String> {
    let conn = rusqlite::Connection::open(db_path).unwrap();
    conn.query_row(
        "SELECT price_source FROM aave_v3_emode_categories WHERE category_id = ?1",
        rusqlite::params![category_id],
        |row| row.get(0),
    )
    .unwrap()
}

/// A reserve asset's stored `price_source`, joined through the underlying token
/// row (the substrate stores addresses EIP-55-checksummed, so the literal must
/// be its checksummed form).
fn asset_price_source(db_path: &Path, underlying: &str) -> Option<String> {
    let conn = rusqlite::Connection::open(db_path).unwrap();
    conn.query_row(
        "SELECT a.price_source FROM aave_v3_assets a \
         JOIN erc20_tokens t ON t.id = a.underlying_asset_id WHERE t.address = ?1",
        rusqlite::params![underlying],
        |row| row.get(0),
    )
    .unwrap()
}

/// The committed statement ledger's `rows_changed` for every statement whose SQL
/// text is `sql` — in execution order, so the sequence is the position evidence.
fn ledger_statements(name: &str, sql: &str) -> Vec<i64> {
    let text = std::fs::read_to_string(ledger_golden_path(name)).unwrap();
    let doc: Value = serde_json::from_str(&text).unwrap();
    doc["statements"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|statement| statement["sql"].as_str() == Some(sql))
        .map(|statement| statement["rows_changed"].as_i64().unwrap())
        .collect()
}

fn user_row(db_path: &Path) -> (String, i64) {
    let conn = rusqlite::Connection::open(db_path).unwrap();
    conn.query_row(
        "SELECT address, gho_discount FROM aave_v3_users",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .unwrap()
}

/// The committed cassette's `eth_call` entries as `(block height, to)` pairs —
/// the recorded-RPC-shape greps (the `aave_config` suite's committed
/// discipline).
///
/// Every read is hash-pinned (`{blockHash, requireCanonical}`), so the height is
/// resolved through the capture's own recorded headers: the pin must name the
/// block that header states, which is a stronger claim than a height tag.
/// The capture's own header evidence as `block hash -> height`: the map every
/// hash-pinned read is resolved through. A `latest`/`finalized` answer is the
/// capture's ceiling observation, not a height of its span, so it never labels a
/// read: the height a pin names is the height the capture resolved BY NUMBER.
fn heights_by_hash(cassette: &Cassette) -> std::collections::BTreeMap<String, String> {
    cassette
        .entries
        .iter()
        .filter_map(|(key, entry)| {
            let arr: Vec<Value> = serde_json::from_str(key).ok()?;
            if arr.first()?.as_str()? != "eth_getBlockByNumber" {
                return None;
            }
            let number = arr.get(1)?.as_array()?.first()?.as_str()?.to_string();
            number.parse::<u64>().ok()?;
            let CassetteResponse::Success { result } = &entry.response else {
                return None;
            };
            let hash = result.get("hash")?.as_str()?.to_string();
            Some((hash, number))
        })
        .collect()
}

fn recorded_eth_calls(cassette: &Cassette) -> Vec<(String, String)> {
    let heights_by_hash = heights_by_hash(cassette);
    let mut calls: Vec<(String, String)> = cassette
        .entries
        .keys()
        .filter(|k| k.contains("eth_call") && !k.contains("eth_getLogs"))
        .map(|k| {
            let arr: Vec<Value> = serde_json::from_str(k).unwrap();
            let params = arr[1].as_array().expect("eth_call params are an array");
            let block = match params.get(1) {
                Some(Value::String(tag)) => tag.clone(),
                Some(Value::Object(pin)) => pin
                    .get("blockHash")
                    .and_then(Value::as_str)
                    .and_then(|hash| heights_by_hash.get(hash).cloned())
                    .unwrap_or_else(|| "?".to_string()),
                _ => "?".to_string(),
            };
            let to = params
                .first()
                .and_then(|tx| tx.get("to"))
                .and_then(Value::as_str)
                .unwrap_or("?")
                .to_string();
            (block, to)
        })
        .collect();
    // The ledger's key order is an artifact of the pin's hash, so the recorded
    // surface is compared as the sorted set of shapes it is.
    calls.sort();
    calls
}

/// The committed corpus's expected recorded-RPC shapes, pinned verbatim.
fn expected_eth_calls() -> Vec<(String, Vec<(String, String)>)> {
    vec![
        (
            "w3_aave_cross_tx_fact_dependence".to_string(),
            vec![("1001".to_string(), SECOND_DEPLOY_ACTOR_LOWER.to_string())],
        ),
        (
            "w3_aave_upgraded_boundary_revision_memo".to_string(),
            vec![
                ("1001".to_string(), POOL_ACTOR_LOWER.to_string()),
                ("1002".to_string(), POOL_ACTOR_LOWER.to_string()),
            ],
        ),
        (
            "w3_aave_discount_revival_fixture".to_string(),
            vec![("1001".to_string(), SECOND_DEPLOY_ACTOR_LOWER.to_string())],
        ),
        // The sync dispatch issues no `eth_call` at all: the encoding decision
        // is stated from the event's own payload words.
        ("w3_aave_emode_zero_oracle_source".to_string(), Vec::new()),
        // Two `getSourceOfAsset(address)` reads (one per reserve) plus the three
        // Multicall3 envelopes (each reserve's metadata burst, then the
        // memo-hit revision pair).
        (
            "w3_aave_price_source_resolution".to_string(),
            vec![
                ("1001".to_string(), S5_ORACLE_ACTOR_LOWER.to_string()),
                ("1001".to_string(), S5_ORACLE_ACTOR_LOWER.to_string()),
                ("1001".to_string(), MULTICALL3_ADDRESS_LOWER.to_string()),
                ("1001".to_string(), MULTICALL3_ADDRESS_LOWER.to_string()),
                ("1001".to_string(), MULTICALL3_ADDRESS_LOWER.to_string()),
            ],
        ),
    ]
}

/// ONE serialized test: the statement-ledger session is a process-global
/// slot (only one `LedgerDb` may be armed at a time), so the scenario
/// replays — and the per-scenario probes — run in sequence here. The length
/// is the serialization's price: five drift-gated replays + four negative
/// probes in one ordered pass.
#[test]
#[expect(clippy::too_many_lines)]
fn aave_adversarial_captures_replay_to_the_committed_goldens() {
    // ── the committed recorded-RPC shapes (pinned before any replay) ─────
    let expected = expected_eth_calls();
    for (name, calls) in &expected {
        let bytes = degenbot_rpc::cassette::read_artifact(cassette_path(name)).unwrap();
        let cassette = Cassette::from_json_bytes(&bytes).unwrap();
        assert_eq!(
            &recorded_eth_calls(&cassette),
            calls,
            "{name}: the committed eth_call surface drifted"
        );
    }

    // ── scenario 1: the cross-tx fact dependence (the overlay case) ──────
    let s1_name = "w3_aave_cross_tx_fact_dependence";
    let s1 = replay_and_gate(s1_name, &ScenarioSeed::S1);
    assert_eq!(
        s1.served.served, S1_EXPECTED_RPC_ROUND_TRIPS,
        "s1: the QR7QVT rt-gate shape — 6 getLogs + exactly ONE discount call"
    );
    assert_eq!(
        s1.served.per_method["eth_getLogs"].served, 6,
        "s1: the six getLogs passes"
    );
    assert_eq!(
        s1.served.per_method["eth_call"].served, 1,
        "s1: the single getDiscountPercent call — tx N+1's pre-pass read the \
         in-chunk row (path #1), no second RPC"
    );
    assert_eq!(
        row_count(&s1.db_path, "aave_v3_users"),
        1,
        "s1: the ops parser created the user row in tx N (the overlay fact)"
    );
    let (s1_row_address, s1_row_discount) = user_row(&s1.db_path);
    assert_eq!(
        s1_row_address, S1_USER_CHECKSUMMED,
        "s1: the created user is the scenario's pinned repeat-burn address \
         (the substrate's stored EIP-55 form)"
    );
    assert_eq!(
        s1_row_discount, 0,
        "s1: the user row is readable from the chunk's own applies (the \
         discount column the pre-pass's path-#1 read consumes)"
    );

    // ── scenario 2: the mid-chunk `Upgraded` boundary (the memo contract) ─
    let s2_name = "w3_aave_upgraded_boundary_revision_memo";
    let s2 = replay_and_gate(s2_name, &ScenarioSeed::S2);
    assert_eq!(
        s2.served.served, S2_EXPECTED_RPC_ROUND_TRIPS,
        "s2: 6 getLogs + TWO same-impl revision probes (one per block tag)"
    );
    assert_eq!(
        s2.served.per_method["eth_call"].served, 2,
        "s2: the memo's block lane kept the post-upgrade probe a real RPC"
    );
    assert_eq!(
        scalar(
            &s2.db_path,
            "SELECT COUNT(*) FROM aave_v3_assets WHERE v_token_revision = 2"
        ),
        2,
        "s2: both `Upgraded` applies wrote the implementation's revision"
    );

    // ── scenario 3: the discount-revival counterfactual (the fixture) ────
    let s3_name = "w3_aave_discount_revival_fixture";
    let s3 = replay_and_gate(s3_name, &ScenarioSeed::S3);
    assert_eq!(
        s3.served.served, S3_EXPECTED_RPC_ROUND_TRIPS,
        "s3: the QR7QVT option-(a) fact-run shape — 6 getLogs + one discount call"
    );
    assert_eq!(
        row_count(&s3.db_path, "aave_v3_debt_positions"),
        1,
        "s3: the borrow created the GHO debt position"
    );
    // The FIXTURE label (not live behavior) is machine-gated off the
    // committed provenance.
    let s3_bytes = degenbot_rpc::cassette::read_artifact(cassette_path(s3_name)).unwrap();
    let s3_cassette = Cassette::from_json_bytes(&s3_bytes).unwrap();
    let source = &s3_cassette.provenance.source;
    assert!(
        source.contains("DISCOUNT-REVIVAL FIXTURE") && source.contains("NOT live behavior"),
        "s3: the provenance must label the capture as the revival FIXTURE: {source}"
    );

    // ── scenario 4: the zero-oracle encoding decision ────────────────────
    // The dispatch is fully sync, so the recorded surface is the log passes and
    // the forward driver's own chain facts — no eth_call at all. The two
    // categories state the decision: a real oracle stores its EIP-55 checksum,
    // the zero oracle stores the ZERO-ADDRESS checksum, never NULL.
    let s4_name = "w3_aave_emode_zero_oracle_source";
    let s4 = replay_and_gate(s4_name, &ScenarioSeed::S4);
    assert_eq!(
        s4.served.served, S4_EXPECTED_RPC_ROUND_TRIPS,
        "s4: the sync config dispatch's whole recorded surface"
    );
    assert_eq!(
        served_eth_calls(&s4.served),
        0,
        "s4: no eth_call — the encoding decision is stated from the event's payload \
         words, not a resolution read"
    );
    assert_eq!(
        row_count(&s4.db_path, "aave_v3_emode_categories"),
        2,
        "s4: both categories landed"
    );
    assert_eq!(
        emode_price_source(&s4.db_path, 2).as_deref(),
        Some(ZERO_ADDRESS_CHECKSUMMED),
        "s4: a zero-oracle EModeCategoryAdded stores the ZERO-ADDRESS VALUE — the \
         same AddressAnswer::price_source encoding the reserve arm states for a zero \
         getSourceOfAsset answer — and never NULL"
    );
    assert_eq!(
        emode_price_source(&s4.db_path, 1).as_deref(),
        Some(W3_S4_ORACLE_CHECKSUMMED),
        "s4: a real oracle stores its EIP-55 checksum (the pin is not the emitted \
         literal)"
    );
    assert_eq!(
        scalar(
            &s4.db_path,
            "SELECT COUNT(*) FROM aave_v3_emode_categories WHERE price_source IS NULL"
        ),
        0,
        "s4: no e-mode row carries a NULL price source"
    );

    // ── scenario 5: the reserve arm's price-source resolution ────────────
    // The corpus now reads what only in-crate tests read before: both proxies'
    // EIP-1967 slots (`eth_getStorageAt`) and ONE `getSourceOfAsset` answer per
    // reserve. The by-value pins are the point — dump byte-identity alone would
    // not say which answer produced a row.
    let s5_name = "w3_aave_price_source_resolution";
    let s5 = replay_and_gate(s5_name, &ScenarioSeed::S5);
    assert_eq!(
        s5.served.served, S5_EXPECTED_RPC_ROUND_TRIPS,
        "s5: the reserve-fact acquisition + dispatch surface"
    );
    assert_eq!(
        s5.served.per_method["eth_getStorageAt"].served, 4,
        "s5: both proxies of both reserves resolve their implementation slot"
    );
    assert_eq!(
        s5.served.per_method["eth_call"].served, 5,
        "s5: two getSourceOfAsset reads + two metadata bursts + one memo-hit \
         revision batch"
    );
    assert_eq!(
        asset_price_source(&s5.db_path, SECOND_DEPLOY_ACTOR).as_deref(),
        Some(W3_S5_SOURCE_CHECKSUMMED),
        "s5: reserve A stores the EIP-55 checksum of the oracle's non-zero answer"
    );
    assert_eq!(
        asset_price_source(&s5.db_path, THIRD_DEPLOY_ACTOR).as_deref(),
        Some(ZERO_ADDRESS_CHECKSUMMED),
        "s5: reserve B's zero answer is the ZERO-ADDRESS VALUE — never NULL (the same \
         AddressAnswer::price_source encoding the e-mode arm states)"
    );
    assert_eq!(
        scalar(
            &s5.db_path,
            "SELECT COUNT(*) FROM aave_v3_assets WHERE price_source IS NULL"
        ),
        0,
        "s5: no resolved reserve carries a NULL price source"
    );
    assert_eq!(
        ledger_statements(s5_name, ASSET_SOURCE_UPDATED_STATEMENT),
        vec![1],
        "s5: the cold-boot AssetSourceUpdated states its positioned effect — ONE row \
         updated at its own logIndex, never a silent drop"
    );
    assert_eq!(
        ledger_statements(s5_name, RESERVE_INITIALIZED_STATEMENT).len(),
        2,
        "s5: both initializations restate the column through the COALESCE update"
    );

    // ── probe 5 (s5 negative): a malformed getSourceOfAsset answer ───────
    // The zero-vs-absent decision has an error arm: an answer that is not a
    // canonical address word refuses the chunk with the typed AddressDecode
    // naming the read and the oracle — never a silent zero source. A refused run
    // cannot be a generator artifact (both passes must commit), so the shape is
    // proven here by mutation.
    let s5_bytes = degenbot_rpc::cassette::read_artifact(cassette_path(s5_name)).unwrap();
    let mut mutated = Cassette::from_json_bytes(&s5_bytes).unwrap();
    let mut mutated_source_reads = 0usize;
    for (key, entry) in &mut mutated.entries {
        if !key.contains("eth_call") || key.contains("eth_getLogs") {
            continue;
        }
        let arr: Vec<Value> = serde_json::from_str(key).expect("a recorded request key");
        let Some(call) = arr[1].as_array().and_then(|params| params.first()) else {
            continue;
        };
        let data = call.get("data").and_then(Value::as_str).unwrap_or_default();
        if !data.starts_with("0x92bf2be0") || !data.ends_with(&SECOND_DEPLOY_ACTOR_LOWER[2..]) {
            continue;
        }
        if let CassetteResponse::Success { result } = &mut entry.response {
            *result = Value::String("0x0000000000000000".to_string());
            entry.digest = entry_digest(&entry.response);
            mutated_source_reads += 1;
        }
    }
    assert_eq!(
        mutated_source_reads, 1,
        "exactly reserve A's getSourceOfAsset answer was mutated"
    );
    match replay_expecting_refusal(s5_name, &ScenarioSeed::S5, &mutated) {
        ContinuousSyncError::Run {
            error: RunError::ConfigDispatch(ConfigDispatchError::AddressDecode { read, target, .. }),
            ..
        } => {
            assert_eq!(
                read, "getSourceOfAsset(address)",
                "the refusal names the read it decoded"
            );
            assert_eq!(
                target, S5_ORACLE_ACTOR,
                "the refusal names the oracle that answered"
            );
        }
        other => {
            panic!("a short getSourceOfAsset answer must refuse with AddressDecode, got {other}")
        }
    }

    // ── probe 1 (s1 negative): the committed-DB fact-phase shape ─────────
    // Pre-seed the user row — the view a fact phase consulting the COMMITTED
    // DB would hold (the row the chunk's apply has NOT written yet). The
    // discount pre-pass takes the DB-cache path at tx N, the recorded
    // getDiscountPercent call goes UNSERVED, and the rt gate reads one less
    // than the committed shape.
    let s1_probe = replay_probe(
        s1_name,
        &ScenarioSeed::S1,
        SEED_TOKEN_REVISION,
        Some(S1_USER),
        None,
    );
    assert_eq!(
        s1_probe.served.served,
        S1_EXPECTED_RPC_ROUND_TRIPS - 1,
        "s1 probe: with the user pre-seeded (the committed-DB view) the recorded \
         discount call drops — the rt gate is RED under this mutation"
    );
    assert_eq!(
        served_eth_calls(&s1_probe.served),
        0,
        "s1 probe: no discount RPC issued — the fact source moved off the \
         chunk's own applies and the gate sees it"
    );

    // ── probe 2 (s2 negative): the mutated post-upgrade revision answer ──
    // Mutate the block-1002 recorded answer 2 -> 7 and re-sign through the
    // writer's own digest fn: the replay must serve the MUTATED value (the
    // memo's block lane never serves the stale pre-upgrade memo across the
    // block key), and the end state diverges from the committed golden —
    // the loud failure the boundary probe demonstrates.
    let s2_bytes = degenbot_rpc::cassette::read_artifact(cassette_path(s2_name)).unwrap();
    let mut mutated = Cassette::from_json_bytes(&s2_bytes).unwrap();
    // The block-1002 pin is the hash its own recorded header states.
    let pinned_1002 = heights_by_hash(&mutated)
        .into_iter()
        .find(|(_, number)| number == "1002")
        .map(|(hash, _)| hash.to_lowercase())
        .expect("the capture records block 1002's header");
    let mut mutated_entries = 0usize;
    for (key, entry) in &mut mutated.entries {
        if !key.contains("eth_call") || key.contains("eth_getLogs") {
            continue;
        }
        let arr: Vec<Value> = serde_json::from_str(key).expect("a recorded request key");
        let pin = arr[1]
            .as_array()
            .and_then(|params| params.get(1))
            .and_then(Value::as_object)
            .and_then(|pin| pin.get("blockHash"))
            .and_then(Value::as_str)
            .map(str::to_lowercase);
        if pin.as_deref() != Some(pinned_1002.as_str()) {
            continue;
        }
        if let CassetteResponse::Success { result } = &mut entry.response {
            assert_eq!(
                result.as_str(),
                Some("0x0000000000000000000000000000000000000000000000000000000000000002"),
                "the block-1002 recorded revision answer must be the pinned word 2"
            );
            *result = Value::String(format!("0x{:064x}", 7u64));
            entry.digest = entry_digest(&entry.response);
            mutated_entries += 1;
        }
    }
    assert_eq!(
        mutated_entries, 1,
        "exactly the block-1002 entry was mutated"
    );
    let s2_probe = replay_probe(
        s2_name,
        &ScenarioSeed::S2,
        SEED_TOKEN_REVISION,
        None,
        Some(mutated),
    );
    assert_eq!(
        scalar(
            &s2_probe.db_path,
            "SELECT COUNT(*) FROM aave_v3_assets WHERE v_token_revision = 7"
        ),
        1,
        "s2 probe: the block-1002 asset carries the MUTATED revision — the \
         stale pre-upgrade memo value (2) was not served across the boundary"
    );
    let dumped = dump_tables_golden_json(
        &rusqlite::Connection::open(&s2_probe.db_path).unwrap(),
        DUMP_TABLES,
    )
    .unwrap();
    let committed_dump = std::fs::read_to_string(dump_golden_path(s2_name)).unwrap();
    assert_ne!(
        dumped, committed_dump,
        "s2 probe: the mutated post-upgrade answer diverges from the committed \
         golden — the dump gate is LOUD under this mutation (the demonstrated red)"
    );

    // ── probe 3 (s3 negative): the deprecation premise is load-bearing ───
    // Seed the asset revision AT the deprecation value: the pre-pass takes
    // the V4+ snapshot path, so the recorded discount call goes unserved. The
    // parent-anchor header reads its pre-block seed no longer owes were already
    // dropped by the no-discount-token path, so only the discount call drops
    // from the scenario's served surface — the fixture's premise (revision < 4)
    // is what keeps the option-(a) shape executable.
    let s3_probe = replay_probe(
        s3_name,
        &ScenarioSeed::S3,
        gho_discount_deprecation_revision(),
        None,
        None,
    );
    assert_eq!(
        s3_probe.served.served,
        S3_EXPECTED_RPC_ROUND_TRIPS - 1,
        "s3 probe: at the deprecation revision the recorded discount call drops"
    );
    assert_eq!(
        served_eth_calls(&s3_probe.served),
        0,
        "s3 probe: the V4+ snapshot path issues no discount RPC"
    );
}
