//! Record the wave-5 Aave config-dispatch span cassettes against the live
//! chain, or run the drift gate.
//!
//! These spans pin the six formerly-fenced config-dispatch events
//! (`ProxyCreated`, `AddressSet`, `PoolUpdated`, `PoolConfiguratorUpdated`,
//! `PoolDataProviderUpdated`) with golden coverage. Each window drives the
//! REAL multi-chunk forward backfill (`run_aave_backfill_on_db`, the supported
//! entry point the console and the `PyO3` seam call) over the recording
//! transport (`degenbot_rpc::cassette::RecordingTransport`), so the cassette
//! carries exactly the RPC surface an offline replay re-issues, plus the chain
//! facts the forward driver reads itself: the seeded `Forward` claim's header
//! proof, one exact anchor per chunk boundary, the ONE run-scoped chain binding,
//! and the authoritative latest/finalized pair (ADR-111 D2/D4). The two ceiling
//! TAGS are served by
//! `degenbot_fixture_tools::forward::pinned_block_tags` as the node's real
//! headers at the window's own ceiling, so the recorded observation is a chain
//! fact and deterministic across both passes. The warm-boot substrate comes from
//! the chain's current reserve set (`resolve_aave_substrate` reads the Pool's
//! `getReservesList()`), not from a window's sparse Pool logs.
//!
//! Per window: seed a throwaway harness DB, run the forward backfill over the
//! recorder, flush the cassette's canonical bytes; then replay those bytes
//! through the statement-ledger wrapper to emit the per-chunk statement
//! ledger + final canonical DB dump. Every window is recorded TWICE and the
//! two passes must be byte-identical (cassette, ledger, dump).
//!
//! The substrate resolution block defaults to the window cursor so a
//! contract-migration event's update-by-old-address path finds the
//! pre-window row; a window may pin a later block when the cursor predates
//! the contract set (the bootstrap window).
//!
//! # Home
//!
//! This program lives in `degenbot-fixture-tools` (`src/bin/<name>/main.rs`), not in the
//! facade's `examples/`: it is fixture tooling, not a consumer starting point (the epic's
//! taxonomy). Nothing about the recording is changed by that move — the windows (including
//! each window's independent substrate-resolution block), the real forward
//! backfill runs (`run_aave_backfill_on_db`),
//! the recorder writer, the statement-ledger replay, the two-pass determinism gate, the
//! chain id / block pins / addresses / provenance string, and the argv surface all travel
//! with the source. What changed is the invocation and the *path anchor*: the old source
//! resolved the corpus as `CARGO_MANIFEST_DIR/../../../..`, which names a different
//! directory from `rust/tools/fixture-tools`, so the homes are now resolved once
//! (`degenbot_fixture_tools::paths`) from the repository root's own markers.
//!
//! Usage:
//!
//!     cargo run --locked --manifest-path rust/Cargo.toml \
//!         -p degenbot-fixture-tools --features sql-ledger \
//!         --bin generate_aave_config_windows [-- --check] [--node <uri>]
//!
//! The `sql-ledger` lane feature is REQUIRED (the `[[bin]]` entry's required-features —
//! without it the `degenbot_db::sql_ledger` import fails E0432). Default mode (re)writes
//! `tests/fixtures/cassettes/wave5/` + `tests/fixtures/sql_goldens/wave5/`.
//!
//! `--check <cassette_home> <golden_home>` regenerates and exits 1 on drift, writing
//! nothing. The two positional homes are accepted and ignored exactly as they were before
//! the move (the program derives them from the resolver); `--fixtures-home <dir>` is the
//! argument that DOES move them, which is how the drift gate's red path is demonstrated
//! against a copy without touching the committed corpus. `--node <uri>` overrides the
//! default endpoint.
#![expect(
    clippy::print_stdout,
    clippy::print_stderr,
    clippy::too_many_lines,
    clippy::expect_used,
    clippy::panic
)]

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use alloy::primitives::Address;
use degenbot_aave::updater::aave_fetch::resolve_aave_substrate;
use degenbot_aave::updater::{run_aave_backfill_on_db, BackfillSpec, NoProgress, VerifyPolicy};
use degenbot_db::sql_ledger::LedgerDb;
use degenbot_db::DegenbotDb;
use degenbot_fixture_tools::{forward, ledger, paths};
use degenbot_rpc::block_target::BlockTargetRequest;
use degenbot_rpc::cassette::{
    rfc3339_utc, write_artifact, Cassette, CassetteProvenance, CassetteSpan, RecordingTransport,
};
use degenbot_rpc::cassette_replay::CassetteReplayTransport;
use degenbot_rpc::provider::AlloyProvider;
use tempfile::TempDir;

/// The default recording endpoint (overridden by `--node` or the configured
/// node resolution `DEGENBOT_RPC_HTTP_CHAINID_1`).
const DEFAULT_NODE: &str = "http://localhost:8545/";

/// The chain every window records (mainnet).
const CHAIN_ID: i64 = 1;

/// The provenance source string written into every cassette: the identity of the
/// archive node the captures were recorded against, fixed so regeneration of the
/// committed bytes is byte-identical.
const PROVENANCE_SOURCE: &str = "reth/v2.11.0-b9abbcc/x86_64-unknown-linux-gnu";

/// The market name the seed stamps (the on-chain `getMarketId()` return).
const MARKET_NAME: &str = "Aave Ethereum Market";

/// The Aave V3 Ethereum bootstrap block (the market row's seed stamp).
const BOOTSTRAP_BLOCK: i64 = 16_291_070;

/// The clock every run's registry writes are stated against: the same fixed
/// instant the replay suites gate the committed statement-ledger goldens with, so
/// a recorded run and its replayed twin state one clock.
const RUN_NOW_MS: i64 = 1_000;

/// The `PoolAddressesProvider` (the substrate resolver's entry point).
const POOL_ADDRESS_PROVIDER: &str = "0x2f39d218133AFaB8F2B819B1066c7E434Ad94E9e";

/// The chain's GHO token (the reserve whose underlying it is carries the
/// GHO-vToken FK link).
const GHO_TOKEN: &str = "0x40D16FC0246aD3160Ccc09B8D0D3A2cD28aE6C2f";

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

/// One recording window: the market cursor, the loop chunk size, the run's
/// inclusive end block, and the optional substrate-resolution block.
struct Window {
    name: &'static str,
    /// The seeded `last_update_block`; the run starts at `cursor + 1`.
    cursor: u64,
    chunk_size: u64,
    to_block: u64,
    /// The block the warm-boot substrate resolves at; `None` means the cursor.
    substrate_at: Option<u64>,
}

/// The three wave-5 config-dispatch windows.
const WINDOWS: &[Window] = &[
    // The `PoolDataProviderUpdated` shape: the transaction at block 20,398,674
    // rotates the Pool implementation, the configurator implementation, and
    // the data provider. The cursor pins the substrate resolution one block
    // before the event, so the data-provider update-by-old-address path finds
    // the pre-window row.
    Window {
        name: "w5_aave_pool_data_provider_updated",
        cursor: 20_398_668,
        chunk_size: 13,
        to_block: 20_398_680,
        substrate_at: None,
    },
    // The `AddressSet` shape: the block 20,977,092 transaction rotates the
    // Pool implementation (a `PoolUpdated`) and registers a fresh
    // `AddressSet` id (`MOCK_STABLE_DEBT`) — an insert (`old == 0`). No
    // mainnet rotation (`old != 0`) exists to pin (see the span map).
    Window {
        name: "w5_aave_address_set_registration",
        cursor: 20_977_086,
        chunk_size: 11,
        to_block: 20_977_096,
        substrate_at: None,
    },
    // The `ProxyCreated` shape: the bootstrap deployment emitted the two
    // resolvable proxy creations (the `POOL` and `POOL_CONFIGURATOR` proxies)
    // plus their paired `PoolUpdated`/`PoolConfiguratorUpdated` at blocks
    // 16,291,127 and 16,291,130. The cursor pins the run to start just before
    // them; the focused window ends at 16,291,135. The reset integration
    // replay separately covers the unrelated incentives-controller
    // `ProxyCreated` at 16,291,136 and its no-op dispatch.
    //
    // The substrate resolves 74 blocks later: at the cursor the Pool /
    // configurator / data-provider proxies do not all exist yet, so the
    // resolver's getter calls would return empty. The later block carries the
    // same proxy addresses and a well-formed reserve set.
    Window {
        name: "w5_aave_bootstrap_proxy_created",
        cursor: 16_291_126,
        chunk_size: 10,
        to_block: 16_291_135,
        substrate_at: Some(16_291_200),
    },
];

/// One window's generation products.
struct WindowArtifacts {
    name: &'static str,
    requests: usize,
    cassette: Vec<u8>,
    ledger: String,
    dump: String,
    /// The seed manifest: the substrate + cursor the offline replay seeds
    /// from.
    seed: String,
}

/// Seed the harness DB the forward run bootstraps from: the market row (at the
/// bootstrap stamp), the `POOL_ADDRESS_PROVIDER` row, the warm-boot contract
/// rows with their chain-resolved revisions, the `Forward` cursor triple
/// (`cursor` and the exact hash the capture records for it, which the run proves
/// before it compares any target), and the resolved reserve set (each reserve's
/// erc20 rows + `aave_v3_assets` row). The GHO reserve carries the GHO-vToken FK
/// link. Returns `(db path, market id)`.
fn seed_db(
    dir: &Path,
    file_name: &str,
    substrate: &degenbot_aave::updater::aave_fetch::AaveSubstrate,
    cursor: u64,
    cursor_hash: &str,
) -> (PathBuf, i64) {
    let path = dir.join(file_name);
    let (db, _state) = DegenbotDb::open_for_writes(&path).expect("seed db opens");
    let gho: Address = GHO_TOKEN.parse().expect("GHO literal");
    let market_id = {
        let conn = db.lock();
        conn.execute(
            "INSERT INTO aave_v3_markets (chain_id, name, active, last_update_block) \
             VALUES (?1, ?2, 1, ?3)",
            rusqlite::params![CHAIN_ID, MARKET_NAME, BOOTSTRAP_BLOCK],
        )
        .expect("market row inserts");
        let market_id = conn.last_insert_rowid();
        DegenbotDb::apply_contract_inserted_if_absent_on_conn(
            &conn,
            market_id,
            "POOL_ADDRESS_PROVIDER",
            POOL_ADDRESS_PROVIDER,
            None,
        )
        .expect("AP row inserts");
        for (name, address, revision) in [
            ("POOL", substrate.pool, Some(substrate.pool_revision)),
            (
                "POOL_CONFIGURATOR",
                substrate.configurator,
                Some(substrate.configurator_revision),
            ),
            ("PRICE_ORACLE", substrate.price_oracle, None),
            ("POOL_DATA_PROVIDER", substrate.data_provider, None),
        ] {
            DegenbotDb::apply_contract_inserted_if_absent_on_conn(
                &conn,
                market_id,
                name,
                &address.to_checksum(None),
                revision.map(|r| i64::try_from(r).expect("revision fits i64")),
            )
            .expect("contract row inserts");
        }
        forward::set_forward_cursor(&conn, market_id, cursor, cursor_hash)
            .expect("the Forward cursor triple stamps");
        for reserve in &substrate.reserves {
            let underlying_id = DegenbotDb::get_or_create_erc20_token_on_conn(
                &conn,
                CHAIN_ID,
                &reserve.underlying.to_checksum(None),
                None,
                None,
                None,
            )
            .expect("underlying row inserts");
            let a_token_id = DegenbotDb::get_or_create_erc20_token_on_conn(
                &conn,
                CHAIN_ID,
                &reserve.a_token.to_checksum(None),
                None,
                None,
                None,
            )
            .expect("aToken row inserts");
            let v_token_id = DegenbotDb::get_or_create_erc20_token_on_conn(
                &conn,
                CHAIN_ID,
                &reserve.v_token.to_checksum(None),
                None,
                None,
                None,
            )
            .expect("vToken row inserts");
            let gho_link = if reserve.underlying == gho {
                Some(
                    DegenbotDb::get_or_create_gho_token_on_conn(
                        &conn,
                        CHAIN_ID,
                        &gho.to_checksum(None),
                    )
                    .expect("gho row inserts"),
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
            .expect("asset row inserts");
        }
        market_id
    };
    (path, market_id)
}

/// The window's forward run: the RAW NUMERIC target (exact, so the advisory
/// preview reads no tag), its own text so a repeated request is recognized, the
/// window's chunk width, and the run's fixed clock. The provider is the ERASED
/// provider the target API resolves over — the recording transport's in the
/// capture pass, the replay transport's in the golden pass.
fn backfill_spec(
    market_id: i64,
    window: &Window,
    provider: Arc<dyn alloy::providers::Provider<alloy::network::Ethereum>>,
) -> BackfillSpec {
    let target_text = window.to_block.to_string();
    BackfillSpec {
        chain_id: CHAIN_ID,
        market_id,
        target: BlockTargetRequest::parse(Some(target_text.as_str()))
            .expect("a numeric target parses exactly"),
        target_text: Some(target_text),
        chunk_size: window.chunk_size,
        max_block_range: 10_000,
        max_chunks: None,
        verify: VerifyPolicy::default(),
        cancel: Arc::new(AtomicBool::new(false)),
        progress: Arc::new(NoProgress),
        provider,
        now_ms: RUN_NOW_MS,
    }
}

/// The recording pass: resolve the substrate and the cursor anchor over a side
/// channel, seed, run the REAL forward backfill over the recording transport,
/// flush the canonical cassette bytes, then replay those bytes through the ledger
/// for the goldens.
fn record_window(node_uri: &str, window: &Window) -> WindowArtifacts {
    let ap: Address = POOL_ADDRESS_PROVIDER.parse().expect("AP literal");
    let runtime = degenbot_core::runtime::get_runtime();
    let substrate_block = window.substrate_at.unwrap_or(window.cursor);
    let (substrate, cursor_anchor) = runtime.block_on(async {
        let side = AlloyProvider::new(node_uri, 3)
            .await
            .expect("side-channel provider");
        let cursor = degenbot_rpc::chain_evidence::resolve_anchor_at(&side, window.cursor)
            .await
            .expect("the cursor block resolves to an exact anchor");
        let substrate_anchor =
            degenbot_rpc::chain_evidence::resolve_anchor_at(&side, substrate_block)
                .await
                .expect("the substrate block resolves to an exact anchor");
        let substrate = resolve_aave_substrate(
            &degenbot_rpc::chain_evidence::BlockReads::at(&side, substrate_anchor),
            ap,
        )
        .await
        .expect("substrate resolution");
        (substrate, cursor)
    });
    let cursor_hash = cursor_anchor.hash().to_string();

    // The recording seam: the live endpoint behind the pinned ceiling tags, so the
    // ledger records the two tag reads the forward driver's authoritative ceiling
    // check makes, answered with the node's real headers at this window's ceiling.
    let (finalized, latest) = forward::capture_ceiling(window.to_block);
    let recorder = RecordingTransport::new(
        forward::PinnedBlockTags::new(
            runtime
                .block_on(forward::connect_transport(node_uri))
                .expect("recording transport"),
            finalized,
            latest,
        )
        .boxed(),
    );
    let dir = TempDir::new().expect("temp dir");
    let (db_path, market_id) = seed_db(
        dir.path(),
        "record.db",
        &substrate,
        window.cursor,
        &cursor_hash,
    );
    let report = {
        let (db, _state) = DegenbotDb::open_for_writes(&db_path).expect("record db opens");
        run_aave_backfill_on_db(
            &db,
            backfill_spec(
                market_id,
                window,
                recorder.as_alloy_provider().provider_arc(),
            ),
        )
    }
    .unwrap_or_else(|e| panic!("{}: recording run must commit cleanly: {e}", window.name));
    println!(
        "  {}: {} events, {} chunks",
        window.name, report.total_events_applied, report.chunks_committed
    );
    let requests = recorder.recorded_len();
    let cassette = recorder.cassette(
        u64::try_from(CHAIN_ID).expect("chain id fits u64"),
        CassetteProvenance {
            source: PROVENANCE_SOURCE.to_string(),
            recorded_at: rfc3339_utc(0),
            span: CassetteSpan {
                from_block: window.cursor + 1,
                to_block: window.to_block,
            },
        },
    );
    let cassette_bytes = cassette.canonical_bytes().expect("canonical bytes");

    let parsed = Cassette::from_json_bytes(&cassette_bytes).expect("reparse");
    let replay = CassetteReplayTransport::new(parsed).as_alloy_provider();
    let dir2 = TempDir::new().expect("golden temp dir");
    let (db2, market_id2) = seed_db(
        dir2.path(),
        "golden.db",
        &substrate,
        window.cursor,
        &cursor_hash,
    );
    let (ledger, _state) = LedgerDb::open_for_writes(&db2).expect("ledger opens");
    run_aave_backfill_on_db(
        ledger.db(),
        backfill_spec(market_id2, window, replay.provider_arc()),
    )
    .unwrap_or_else(|e| panic!("{}: golden replay must commit cleanly: {e}", window.name));
    let (ledger_json, dump_json) = ledger::goldens(&ledger, DUMP_TABLES).expect("goldens");

    WindowArtifacts {
        name: window.name,
        requests,
        cassette: cassette_bytes,
        ledger: ledger_json,
        dump: dump_json,
        seed: seed_manifest(&substrate, window, substrate_block),
    }
}

/// Serialize the seed manifest: the substrate and the window's cursor/chunk/to
/// params. The offline replay reads it to rebuild the harness DB.
fn seed_manifest(
    substrate: &degenbot_aave::updater::aave_fetch::AaveSubstrate,
    window: &Window,
    substrate_block: u64,
) -> String {
    let reserves: Vec<serde_json::Value> = substrate
        .reserves
        .iter()
        .map(|r| {
            serde_json::json!({
                "underlying": r.underlying.to_checksum(None),
                "a_token": r.a_token.to_checksum(None),
                "v_token": r.v_token.to_checksum(None),
            })
        })
        .collect();
    let value = serde_json::json!({
        "name": window.name,
        "cursor": window.cursor,
        "chunk_size": window.chunk_size,
        "to_block": window.to_block,
        "substrate_block": substrate_block,
        "pool": substrate.pool.to_checksum(None),
        "configurator": substrate.configurator.to_checksum(None),
        "price_oracle": substrate.price_oracle.to_checksum(None),
        "data_provider": substrate.data_provider.to_checksum(None),
        "pool_revision": substrate.pool_revision,
        "configurator_revision": substrate.configurator_revision,
        "reserves": reserves,
    });
    let mut bytes = serde_json::to_vec_pretty(&value).expect("seed manifest serializes");
    bytes.push(b'\n');
    String::from_utf8(bytes).expect("seed manifest is utf8")
}

fn generate_all(node_uri: &str) -> Vec<WindowArtifacts> {
    WINDOWS.iter().map(|w| record_window(node_uri, w)).collect()
}

fn main() -> std::process::ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let check = args.iter().any(|a| a == "--check");
    // The corpus home is resolved ONCE, and before the recording: a bad anchor must fail
    // before two full live passes rather than after them.
    let home = match paths::fixtures_home_from_args(&args) {
        Ok(home) => home,
        Err(err) => {
            eprintln!("ARGUMENT ERROR: {err}");
            return std::process::ExitCode::FAILURE;
        }
    };
    let node_uri = args.iter().position(|a| a == "--node").map_or_else(
        || {
            std::env::var("DEGENBOT_RPC_HTTP_CHAINID_1")
                .unwrap_or_else(|_| DEFAULT_NODE.to_string())
        },
        |i| args[i + 1].clone(),
    );
    println!("wave-5 aave config-dispatch span recorder (node {node_uri})");

    println!("pass 1 ...");
    let pass1 = generate_all(&node_uri);
    println!("pass 2 (determinism gate) ...");
    let pass2 = generate_all(&node_uri);
    for (a, b) in pass1.iter().zip(&pass2) {
        assert_eq!(a.name, b.name);
        assert_eq!(
            a.cassette, b.cassette,
            "{}: cassette not byte-identical across passes",
            a.name
        );
        assert_eq!(
            a.ledger, b.ledger,
            "{}: statement ledger not byte-identical",
            a.name
        );
        assert_eq!(a.dump, b.dump, "{}: db dump not byte-identical", a.name);
    }
    println!("determinism: two passes byte-identical across all windows");
    for a in &pass1 {
        println!(
            "  {}\n    cassette {} bytes, {} requests\n    ledger {} bytes\n    dump {} bytes",
            a.name,
            a.cassette.len(),
            a.requests,
            a.ledger.len(),
            a.dump.len(),
        );
    }

    let cassette_home = home.join("cassettes/wave5");
    let golden_home = home.join("sql_goldens/wave5");
    if check {
        let mut drifted = 0usize;
        for a in &pass1 {
            let cassette_check = [(
                cassette_home.join(format!("{}.json", a.name)),
                a.cassette.as_slice(),
            )];
            drifted += paths::report_cassette_drift(&cassette_check);
            let checks = [
                (
                    golden_home.join(format!("{}.statement-ledger.json", a.name)),
                    a.ledger.as_bytes(),
                ),
                (
                    golden_home.join(format!("{}.db-dump.json", a.name)),
                    a.dump.as_bytes(),
                ),
                (
                    golden_home.join(format!("{}.seed.json", a.name)),
                    a.seed.as_bytes(),
                ),
            ];
            drifted += paths::report_drift(&checks);
        }
        if drifted == 0 {
            println!("--check: all committed wave-5 artifacts byte-identical");
            std::process::ExitCode::SUCCESS
        } else {
            eprintln!("--check: {drifted} artifact(s) drifted");
            std::process::ExitCode::FAILURE
        }
    } else {
        std::fs::create_dir_all(&cassette_home).expect("create cassette home");
        std::fs::create_dir_all(&golden_home).expect("create golden home");
        for a in &pass1 {
            write_artifact(cassette_home.join(format!("{}.json", a.name)), &a.cassette)
                .expect("write cassette");
            std::fs::write(
                golden_home.join(format!("{}.statement-ledger.json", a.name)),
                &a.ledger,
            )
            .expect("write ledger golden");
            std::fs::write(
                golden_home.join(format!("{}.db-dump.json", a.name)),
                &a.dump,
            )
            .expect("write dump golden");
            std::fs::write(golden_home.join(format!("{}.seed.json", a.name)), &a.seed)
                .expect("write seed manifest");
        }
        println!(
            "wrote {} window(s) under {} + {}",
            pass1.len(),
            cassette_home.display(),
            golden_home.display()
        );
        std::process::ExitCode::SUCCESS
    }
}
