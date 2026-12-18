//! argv -> `Command` round-trip tests (ADR-051 D2).
//!
//! Every command in the tree is parsed from argv and mapped to the
//! constructor-parsed `Command` cli-core owns; the assertions are the mapping
//! contract, not the rendering.

use std::collections::BTreeMap;
use std::path::PathBuf;

use clap::Parser as _;
use degenbot_cli::argv::{console_surfaces, resolve_with_env, Cli};
use degenbot_cli::progress::Surfaces;
use degenbot_cli_core::{
    AaveCommand, CliError, Command, ConfigCommand, DatabaseCommand, ExchangeCommand, FleetCommand,
    PathCommand, PathDirection, PoolCommand, PoolFamily, PosturePatchEntry, PosturePatchValue,
    StrategyCommand, StrategyFacet, DEFAULT_CHECKPOINT_CADENCE, DEFAULT_CHUNK_SIZE,
    DEFAULT_MAX_BLOCK_RANGE, DEFAULT_MAX_EVIDENCE_BYTES, DEFAULT_MAX_UNFINALIZED_BLOCKS,
    DEFAULT_VERIFY_ALL_INTERVAL,
};
use degenbot_config::{MapEnv, NodeTransport};

#[expect(
    clippy::expect_used,
    reason = "test fixture: a malformed argv must fail the test loudly"
)]
fn parse(args: &[&str]) -> Cli {
    Cli::try_parse_from(args).expect("argv parses")
}

fn empty_env() -> MapEnv {
    MapEnv::new(BTreeMap::new())
}

#[expect(
    clippy::expect_used,
    reason = "test fixture: a malformed argv must fail the test loudly"
)]
fn resolve(args: &[&str]) -> Command {
    let cli = parse(args);
    resolve_with_env(&cli, &empty_env()).expect("argv resolves")
}

#[test]
#[expect(clippy::too_many_lines)]
fn database_arms_round_trip() {
    assert_eq!(
        resolve(&["degenbot", "database", "backup"]),
        Command::Database(DatabaseCommand::Backup)
    );
    assert_eq!(
        resolve(&["degenbot", "database", "reset", "--force"]),
        Command::Database(DatabaseCommand::Reset { force: true })
    );
    assert_eq!(
        resolve(&["degenbot", "database", "reset"]),
        Command::Database(DatabaseCommand::Reset { force: false })
    );
    assert_eq!(
        resolve(&["degenbot", "database", "upgrade", "--force"]),
        Command::Database(DatabaseCommand::Upgrade { force: true })
    );
    assert_eq!(
        resolve(&["degenbot", "database", "compact"]),
        Command::Database(DatabaseCommand::Compact)
    );
    assert_eq!(
        resolve(&["degenbot", "database", "cutover", "--dry-run", "--force"]),
        Command::Database(DatabaseCommand::Cutover {
            dry_run: true,
            force: true
        })
    );
    assert_eq!(
        resolve(&["degenbot", "database", "heal"]),
        Command::Database(DatabaseCommand::Heal {
            dry_run: false,
            force: false
        })
    );
    assert_eq!(
        resolve(&["degenbot", "database", "inspect"]),
        Command::Database(DatabaseCommand::Inspect)
    );
    assert_eq!(
        resolve(&["degenbot", "database", "status"]),
        Command::Database(DatabaseCommand::Status { json: false })
    );
    assert_eq!(
        resolve(&["degenbot", "database", "status", "--json"]),
        Command::Database(DatabaseCommand::Status { json: true })
    );
    assert_eq!(
        resolve(&[
            "degenbot",
            "database",
            "restore",
            "--source",
            "/tmp/backup.db",
            "--destination",
            "/tmp/degenbot.db",
            "--expect-sha256",
            "abc",
            "--expect-schema-version",
            "23",
            "--row-probe",
            "{\"sql\":\"SELECT 1\",\"expected\":1}",
            "--previous-binary",
            "/tmp/previous-degenbot",
            "--force",
            "--json",
        ]),
        Command::Database(DatabaseCommand::Restore {
            source: Some(PathBuf::from("/tmp/backup.db")),
            destination: Some(PathBuf::from("/tmp/degenbot.db")),
            expect_sha256: Some("abc".to_string()),
            expect_schema_version: Some(23),
            row_probes: vec!["{\"sql\":\"SELECT 1\",\"expected\":1}".to_string()],
            previous_binary: Some(PathBuf::from("/tmp/previous-degenbot")),
            force: true,
            json: true,
        })
    );
    assert_eq!(
        resolve(&[
            "degenbot",
            "database",
            "restore",
            "--recover",
            "/tmp/degenbot.db"
        ]),
        Command::Database(DatabaseCommand::Recover {
            destination: PathBuf::from("/tmp/degenbot.db"),
            json: false,
        })
    );
    assert_eq!(
        resolve(&[
            "degenbot",
            "database",
            "restore",
            "--recover",
            "/tmp/degenbot.db",
            "--json"
        ]),
        Command::Database(DatabaseCommand::Recover {
            destination: PathBuf::from("/tmp/degenbot.db"),
            json: true,
        })
    );
    let cli = parse(&[
        "degenbot",
        "database",
        "restore",
        "--recover",
        "/tmp/degenbot.db",
        "--source",
        "/tmp/backup.db",
    ]);
    assert!(matches!(
        resolve_with_env(&cli, &empty_env()),
        Err(CliError::InvalidArgument(message)) if message.contains("recovery-only")
    ));
    assert_eq!(
        resolve(&[
            "degenbot",
            "database",
            "clear-updater",
            "--projection",
            "aave-market:1"
        ]),
        Command::Database(DatabaseCommand::ClearUpdater {
            projection: "aave-market:1".to_string(),
            reason: None,
        })
    );
    assert_eq!(
        resolve(&[
            "degenbot",
            "database",
            "clear-updater",
            "--projection",
            "pool-exchange:8453:7",
            "--reason",
            "stopped the old process",
        ]),
        Command::Database(DatabaseCommand::ClearUpdater {
            projection: "pool-exchange:8453:7".to_string(),
            reason: Some("stopped the old process".to_string()),
        })
    );
}

#[test]
fn exchange_arms_round_trip() {
    assert_eq!(
        resolve(&[
            "degenbot",
            "exchange",
            "activate",
            "--chain",
            "base",
            "--name",
            "aerodrome_v2"
        ]),
        Command::Exchange(ExchangeCommand::Activate {
            chain: "base".to_string(),
            name: "aerodrome_v2".to_string(),
        })
    );
    assert_eq!(
        resolve(&[
            "degenbot",
            "exchange",
            "deactivate",
            "--chain",
            "8453",
            "--name",
            "uniswap_v4"
        ]),
        Command::Exchange(ExchangeCommand::Deactivate {
            chain: "8453".to_string(),
            name: "uniswap_v4".to_string(),
        })
    );
    assert_eq!(
        resolve(&["degenbot", "exchange", "list"]),
        Command::Exchange(ExchangeCommand::List { chain: None })
    );
    assert_eq!(
        resolve(&["degenbot", "exchange", "list", "--chain", "ethereum"]),
        Command::Exchange(ExchangeCommand::List {
            chain: Some("ethereum".to_string()),
        })
    );
}

#[test]
#[expect(clippy::manual_let_else)]
fn pool_update_defaults_and_follow_spelling() {
    assert_eq!(
        resolve(&["degenbot", "pool", "update"]),
        Command::Pool(PoolCommand::Update {
            follow: false,
            to_block: None,
        })
    );
    assert_eq!(
        resolve(&["degenbot", "pool", "update", "--to-block", "1000"]),
        Command::Pool(PoolCommand::Update {
            follow: false,
            to_block: Some("1000".to_string()),
        })
    );
    assert_eq!(
        resolve(&["degenbot", "pool", "update", "--follow"]),
        Command::Pool(PoolCommand::Update {
            follow: true,
            to_block: None,
        })
    );
    let conflict = Cli::try_parse_from([
        "degenbot",
        "pool",
        "update",
        "--follow",
        "--to-block",
        "1000",
    ]);
    assert!(
        conflict.is_err(),
        "--follow and --to-block are mutually exclusive"
    );
    let error = match conflict {
        Err(error) => error,
        Ok(_) => return,
    };
    assert_eq!(error.exit_code(), 2, "ambiguous follow target exits 2");
}

#[test]
fn pool_update_chain_id_is_explicit_cli_only() {
    let mut map = BTreeMap::new();
    map.insert("DEGENBOT_DEFAULT_CHAIN_ID".to_string(), "1".to_string());
    let env = MapEnv::new(map);
    let cli = parse(&["degenbot", "pool", "update"]);
    let ctx = degenbot_cli::argv::context(&cli, &env);
    assert!(!ctx.has_explicit_chain_id());
    assert!(matches!(ctx.chain_id(), Ok(resolved) if resolved.value == 1));

    let cli = parse(&["degenbot", "pool", "update", "--chain-id", "8453"]);
    let ctx = degenbot_cli::argv::context(&cli, &env);
    assert!(ctx.has_explicit_chain_id());
    assert!(matches!(ctx.chain_id(), Ok(resolved) if resolved.value == 8453));
}

#[test]
fn pool_reset_names_exactly_one_exchange() {
    assert_eq!(
        resolve(&[
            "degenbot",
            "pool",
            "reset",
            "--chain",
            "base",
            "--name",
            "uniswap_v3"
        ]),
        Command::Pool(PoolCommand::Reset {
            chain: "base".to_string(),
            name: "uniswap_v3".to_string(),
            dry_run: false,
        })
    );
    assert_eq!(
        resolve(&["degenbot", "pool", "status", "--chain", "base"]),
        Command::Pool(PoolCommand::Status {
            chain: "base".to_string(),
            name: None,
            json: false,
        })
    );
    assert_eq!(
        resolve(&[
            "degenbot",
            "pool",
            "status",
            "--chain",
            "8453",
            "--name",
            "uniswap_v3",
            "--json"
        ]),
        Command::Pool(PoolCommand::Status {
            chain: "8453".to_string(),
            name: Some("uniswap_v3".to_string()),
            json: true,
        })
    );
    assert!(
        Cli::try_parse_from(["degenbot", "pool", "status"]).is_err(),
        "pool status requires --chain"
    );
    assert_eq!(
        resolve(&[
            "degenbot",
            "pool",
            "reset",
            "--chain",
            "8453",
            "--name",
            "uniswap_v3",
            "--dry-run"
        ]),
        Command::Pool(PoolCommand::Reset {
            chain: "8453".to_string(),
            name: "uniswap_v3".to_string(),
            dry_run: true,
        })
    );
    // There is no all-exchanges form and no defaulted selector: both halves of
    // the exchange identity are required at the boundary.
    assert!(
        Cli::try_parse_from(["degenbot", "pool", "reset", "--name", "uniswap_v3"]).is_err(),
        "the chain selector is required"
    );
    assert!(
        Cli::try_parse_from(["degenbot", "pool", "reset", "--chain", "base"]).is_err(),
        "the exchange name is required"
    );
}

#[test]
#[expect(clippy::too_many_lines)]
fn pool_adopt_legacy_round_trips_and_refuses_invalid_source_combinations() {
    let anchor_hash = "0xcf0db8f1b2c7a8825007f16b39ba001040268d2c941ed8d5f39e2c6c281b1dcb";
    assert_eq!(
        resolve(&[
            "degenbot",
            "pool",
            "adopt-legacy",
            "--chain",
            "1",
            "--name",
            "uniswap_v4",
            "--anchor-block",
            "10000",
            "--anchor-hash",
            anchor_hash,
            "--rpc-url",
            "http://127.0.0.1:8545",
            "--dry-run"
        ]),
        Command::Pool(PoolCommand::AdoptLegacy {
            chain: "1".to_string(),
            name: "uniswap_v4".to_string(),
            legacy_db: None,
            anchor_block: Some(10_000),
            anchor_hash: Some(anchor_hash.to_string()),
            rpc_url: Some("http://127.0.0.1:8545".to_string()),
            resnapshot_unresolved: false,
            dry_run: true,
            force: false,
        })
    );
    assert_eq!(
        resolve(&[
            "degenbot",
            "pool",
            "adopt-legacy",
            "--chain",
            "ethereum",
            "--name",
            "uniswap_v4",
            "--legacy-db",
            "/tmp/backup.db",
            "--rpc-url",
            "http://x",
            "--force"
        ]),
        Command::Pool(PoolCommand::AdoptLegacy {
            chain: "ethereum".to_string(),
            name: "uniswap_v4".to_string(),
            legacy_db: Some(std::path::PathBuf::from("/tmp/backup.db")),
            anchor_block: None,
            anchor_hash: None,
            rpc_url: Some("http://x".to_string()),
            resnapshot_unresolved: false,
            dry_run: false,
            force: true,
        })
    );
    assert_eq!(
        resolve(&[
            "degenbot",
            "pool",
            "adopt-legacy",
            "--chain",
            "1",
            "--name",
            "uniswap_v4",
            "--resnapshot-unresolved",
            "--dry-run"
        ]),
        Command::Pool(PoolCommand::AdoptLegacy {
            chain: "1".to_string(),
            name: "uniswap_v4".to_string(),
            legacy_db: None,
            anchor_block: None,
            anchor_hash: None,
            rpc_url: None,
            resnapshot_unresolved: true,
            dry_run: true,
            force: false,
        })
    );
    for args in [
        vec![
            "degenbot",
            "pool",
            "adopt-legacy",
            "--chain",
            "1",
            "--name",
            "uniswap_v4",
            "--legacy-db",
            "/tmp/backup.db",
            "--anchor-block",
            "1",
            "--anchor-hash",
            anchor_hash,
            "--rpc-url",
            "http://x",
        ],
        vec![
            "degenbot",
            "pool",
            "adopt-legacy",
            "--chain",
            "1",
            "--name",
            "uniswap_v4",
            "--anchor-block",
            "1",
            "--rpc-url",
            "http://x",
        ],
        vec![
            "degenbot",
            "pool",
            "adopt-legacy",
            "--chain",
            "1",
            "--name",
            "uniswap_v4",
            "--anchor-hash",
            anchor_hash,
            "--rpc-url",
            "http://x",
        ],
        vec![
            "degenbot",
            "pool",
            "adopt-legacy",
            "--chain",
            "1",
            "--name",
            "uniswap_v4",
            "--anchor-block",
            "1",
            "--anchor-hash",
            anchor_hash,
            "--rpc-url",
            "http://x",
            "--resnapshot-unresolved",
        ],
        vec![
            "degenbot",
            "pool",
            "adopt-legacy",
            "--chain",
            "1",
            "--name",
            "uniswap_v4",
            "--dry-run",
        ],
        vec![
            "degenbot",
            "pool",
            "adopt-legacy",
            "--name",
            "uniswap_v4",
            "--rpc-url",
            "http://x",
        ],
        vec![
            "degenbot",
            "pool",
            "adopt-legacy",
            "--chain",
            "1",
            "--rpc-url",
            "http://x",
        ],
        vec![
            "degenbot",
            "pool",
            "adopt-legacy",
            "--chain",
            "1",
            "--name",
            "uniswap_v4",
            "--legacy-db",
            "/tmp/backup.db",
            "--rpc-url",
            "http://x",
            "--resnapshot-unresolved",
        ],
    ] {
        let refused = Cli::try_parse_from(args.clone());
        assert!(
            refused.is_err(),
            "invalid adopt-legacy argv must be refused: {args:?}"
        );
        let Err(error) = refused else { return };
        assert_eq!(
            error.exit_code(),
            2,
            "argv usage refusal must exit 2 for {args:?}"
        );
    }
}

#[test]
#[expect(
    clippy::expect_used,
    reason = "test fixture: the refusal must fail the test loudly"
)]
fn pool_update_refuses_retired_sync_surface_and_flags() {
    // Hard cutover: the retired chunk-loop, verification, cadence, and pool-sync
    // spellings are unknown argv at the boundary (clap exit 2), never accepted as
    // inert defaults.
    assert!(
        Cli::try_parse_from(["degenbot", "pool", "sync"]).is_err(),
        "pool sync must not parse"
    );
    for flag in [
        "--chunk",
        "--max-block-range",
        "--checkpoint-cadence",
        "--verify-all",
        "--no-verify-all",
        "--verify-all-interval",
        "--verify-chunk",
        "--no-verify-chunk",
    ] {
        let refused = Cli::try_parse_from(["degenbot", "pool", "update", flag]);
        assert!(
            refused.is_err(),
            "flag {flag} must be refused, not silently accepted"
        );
        assert_eq!(
            refused.expect_err("checked above").exit_code(),
            2,
            "flag {flag} must exit 2"
        );
    }
    // The aave updater keeps its own per-chunk policy (out of this lane's scope).
    assert!(
        Cli::try_parse_from(["degenbot", "aave", "update", "--no-verify-chunk"]).is_ok(),
        "the aave arm keeps its per-chunk verify flag"
    );
}

#[test]
fn pool_verify_round_trips() {
    assert_eq!(
        resolve(&[
            "degenbot",
            "pool",
            "verify",
            "--rpc-url",
            "http://localhost:8545",
            "--chain",
            "1",
            "--block",
            "123",
            "--pool",
            "0xabc",
            "--family",
            "v3"
        ]),
        Command::Pool(PoolCommand::Verify {
            rpc_url: "http://localhost:8545".to_string(),
            chain_id: 1,
            block_number: 123,
            pool: "0xabc".to_string(),
            family: PoolFamily::V3,
            pool_manager: None,
        })
    );
    assert_eq!(
        resolve(&[
            "degenbot",
            "pool",
            "verify",
            "--rpc-url",
            "http://x",
            "--chain",
            "8453",
            "--block",
            "1",
            "--pool",
            "0xid",
            "--family",
            "v4",
            "--pool-manager",
            "0xman"
        ]),
        Command::Pool(PoolCommand::Verify {
            rpc_url: "http://x".to_string(),
            chain_id: 8453,
            block_number: 1,
            pool: "0xid".to_string(),
            family: PoolFamily::V4,
            pool_manager: Some("0xman".to_string()),
        })
    );
}

/// The `aave verify` arm's clap face: the shipped market default, and the
/// operator's own block when they name one (ADR-111 D13/Q31).
#[test]
fn aave_verify_round_trips() {
    assert_eq!(
        resolve(&["degenbot", "aave", "verify"]),
        Command::Aave(AaveCommand::Verify {
            chain_id: 1,
            market_name: "Aave Ethereum Market".to_string(),
            block_number: None,
        })
    );
    assert_eq!(
        resolve(&[
            "degenbot",
            "aave",
            "verify",
            "--block",
            "21000000",
            "--chain-id",
            "1"
        ]),
        Command::Aave(AaveCommand::Verify {
            chain_id: 1,
            market_name: "Aave Ethereum Market".to_string(),
            block_number: Some(21_000_000),
        })
    );
}

#[test]
fn aave_arms_round_trip() {
    assert_eq!(
        resolve(&["degenbot", "aave", "activate"]),
        Command::Aave(AaveCommand::Activate { chain_id: 1 })
    );
    assert_eq!(
        resolve(&["degenbot", "aave", "deactivate"]),
        Command::Aave(AaveCommand::Deactivate {
            chain_id: 1,
            market_name: "Aave Ethereum Market".to_string(),
        })
    );
    assert_eq!(
        resolve(&[
            "degenbot",
            "aave",
            "update",
            "--one-chunk",
            "--dry-run",
            "--no-verify-chunk"
        ]),
        Command::Aave(AaveCommand::Update {
            chain_id: 1,
            market_name: None,
            chunk_size: DEFAULT_CHUNK_SIZE,
            max_block_range: DEFAULT_MAX_BLOCK_RANGE,
            to_block: None,
            verify_chunk: false,
            verify_all: false,
            verify_all_interval: DEFAULT_VERIFY_ALL_INTERVAL,
            stop_after_one_chunk: true,
            dry_run: true,
            enable_backup: false,
        })
    );
    // `--max-block-range` is the per-request RPC clamp, independent of
    // `--chunk`; a bare run keeps the default clamp with the default gates.
    assert_eq!(
        resolve(&["degenbot", "aave", "update", "--max-block-range", "500"]),
        Command::Aave(AaveCommand::Update {
            chain_id: 1,
            market_name: None,
            chunk_size: DEFAULT_CHUNK_SIZE,
            max_block_range: 500,
            to_block: None,
            verify_chunk: true,
            verify_all: false,
            verify_all_interval: DEFAULT_VERIFY_ALL_INTERVAL,
            stop_after_one_chunk: false,
            dry_run: false,
            enable_backup: false,
        })
    );
    assert_eq!(
        resolve(&["degenbot", "aave", "reset", "--dry-run"]),
        Command::Aave(AaveCommand::Reset {
            chain_id: 1,
            market_name: Some("Aave Ethereum Market".to_string()),
            dry_run: true,
        })
    );
    assert_eq!(
        resolve(&[
            "degenbot",
            "aave",
            "reset",
            "--name",
            "Other Market",
            "--chain-id",
            "8453"
        ]),
        Command::Aave(AaveCommand::Reset {
            chain_id: 8453,
            market_name: Some("Other Market".to_string()),
            dry_run: false,
        })
    );
    assert_eq!(
        resolve(&[
            "degenbot",
            "aave",
            "position",
            "show",
            "0xABC",
            "--chain-id",
            "8453"
        ]),
        Command::Aave(AaveCommand::PositionShow {
            address: "0xABC".to_string(),
            market: "Aave Ethereum Market".to_string(),
            chain_id: 8453,
        })
    );
}

#[test]
fn aave_sync_round_trips() {
    assert_eq!(
        resolve(&["degenbot", "aave", "sync"]),
        Command::Aave(AaveCommand::Sync {
            chain_id: 1,
            market_name: None,
            chunk_size: DEFAULT_CHUNK_SIZE,
            max_block_range: DEFAULT_MAX_BLOCK_RANGE,
            checkpoint_cadence: DEFAULT_CHECKPOINT_CADENCE,
            max_unfinalized_blocks: DEFAULT_MAX_UNFINALIZED_BLOCKS,
            max_evidence_bytes: DEFAULT_MAX_EVIDENCE_BYTES,
            verify_chunk: true,
            verify_all: false,
            verify_all_interval: DEFAULT_VERIFY_ALL_INTERVAL,
        })
    );
    assert_eq!(
        resolve(&[
            "degenbot",
            "aave",
            "sync",
            "--chain-id",
            "8453",
            "--name",
            "Other Market",
            "--chunk",
            "5",
            "--max-block-range",
            "100",
            "--checkpoint-cadence",
            "3",
            "--max-unfinalized-blocks",
            "64",
            "--max-evidence-bytes",
            "1048576",
            "--no-verify-chunk",
            "--verify-all",
            "--verify-all-interval",
            "7",
        ]),
        Command::Aave(AaveCommand::Sync {
            chain_id: 8453,
            market_name: Some("Other Market".to_string()),
            chunk_size: 5,
            max_block_range: 100,
            checkpoint_cadence: 3,
            max_unfinalized_blocks: 64,
            max_evidence_bytes: 1_048_576,
            verify_chunk: false,
            verify_all: true,
            verify_all_interval: 7,
        })
    );
}

#[test]
fn aave_sync_silent_detaches_the_console_surfaces() {
    assert_eq!(
        console_surfaces(&parse(&["degenbot", "aave", "sync"])),
        Surfaces::Status
    );
    assert_eq!(
        console_surfaces(&parse(&["degenbot", "aave", "sync", "--silent"])),
        Surfaces::Silent
    );
    assert_eq!(
        console_surfaces(&parse(&["degenbot", "aave", "update"])),
        Surfaces::Status
    );
    assert_eq!(
        console_surfaces(&parse(&["degenbot", "aave", "update", "--silent"])),
        Surfaces::Silent,
        "both policies of the one engine render the same way"
    );
}

#[test]
fn pool_update_silent_detaches_the_console_surfaces() {
    assert_eq!(
        console_surfaces(&parse(&["degenbot", "pool", "update"])),
        Surfaces::Status
    );
    assert_eq!(
        console_surfaces(&parse(&["degenbot", "pool", "update", "--silent"])),
        Surfaces::Silent
    );
    assert_eq!(
        resolve(&["degenbot", "pool", "update", "--silent"]),
        Command::Pool(PoolCommand::Update {
            follow: false,
            to_block: None,
        }),
        "--silent is a façade surface flag, not a command-model input"
    );
}

#[test]
fn aave_activate_honors_a_malformed_chain_layer() {
    let cli = parse(&["degenbot", "aave", "activate", "--chain-id", "not-a-number"]);
    assert!(matches!(
        resolve_with_env(&cli, &empty_env()),
        Err(CliError::Config(_))
    ));
}

#[test]
fn fleet_posture_round_trips() {
    assert_eq!(
        resolve(&[
            "degenbot",
            "fleet",
            "posture",
            "show",
            "--socket",
            "/tmp/op.sock"
        ]),
        Command::Fleet(FleetCommand::PostureShow {
            socket: Some("/tmp/op.sock".to_string()),
        })
    );
    assert_eq!(
        resolve(&[
            "degenbot",
            "fleet",
            "posture",
            "set",
            "--cordon-enter-events",
            "2",
            "--cordon-duty-percent",
            "12.5",
            "--cordon-sim-intake-floor",
            "null"
        ]),
        Command::Fleet(FleetCommand::PostureSet {
            socket: None,
            patch: vec![
                PosturePatchEntry::int("cordon_enter_events", 2),
                PosturePatchEntry::float("cordon_duty_percent", 12.5),
                PosturePatchEntry::new("cordon_sim_intake_floor", PosturePatchValue::Null),
            ],
        })
    );
}

#[test]
fn path_arms_round_trip() {
    assert_eq!(
        resolve(&[
            "degenbot",
            "path",
            "add",
            "--hop",
            "V3:0xabc",
            "--hop",
            "V4:0xdef:0x1234",
            "--direction",
            "zfo",
            "--socket",
            "/tmp/op.sock"
        ]),
        Command::Path(PathCommand::Add {
            socket: Some("/tmp/op.sock".to_string()),
            hops: vec!["V3:0xabc".to_string(), "V4:0xdef:0x1234".to_string()],
            direction: Some(PathDirection::Zfo),
        })
    );
    assert_eq!(
        resolve(&["degenbot", "path", "discover", "--bound", "5"]),
        Command::Path(PathCommand::Discover {
            socket: None,
            bound: Some(5),
        })
    );
}

#[test]
fn strategy_arms_round_trip() {
    assert_eq!(
        resolve(&["degenbot", "strategy", "list"]),
        Command::Strategy(StrategyCommand::List)
    );
    assert_eq!(
        resolve(&["degenbot", "strategy", "show", "mevblocker_backrun"]),
        Command::Strategy(StrategyCommand::Show {
            facet: StrategyFacet::MevblockerBackrun,
        })
    );
    assert_eq!(
        resolve(&["degenbot", "strategy", "show", "txpool_backrun"]),
        Command::Strategy(StrategyCommand::Show {
            facet: StrategyFacet::TxpoolBackrun,
        })
    );
    assert_eq!(
        resolve(&["degenbot", "strategy", "set", "settlement", "enabled", "1"]),
        Command::Strategy(StrategyCommand::Set {
            facet: StrategyFacet::Settlement,
            key: "enabled".to_string(),
            value: "1".to_string(),
        })
    );
}

#[test]
fn root_help_lists_every_group() {
    let help = <Cli as clap::CommandFactory>::command()
        .render_help()
        .to_string();
    for group in [
        "database", "exchange", "pool", "aave", "fleet", "path", "strategy", "config",
    ] {
        assert!(help.contains(group), "missing {group} in:\n{help}");
    }
    for flag in ["--database", "--chain-id", "--node", "--version"] {
        assert!(help.contains(flag), "missing {flag} in:\n{help}");
    }
    // ADR-062 D6 is a hard cutover: the retired per-transport spellings are
    // gone from the tree, with no alias left behind.
    for retired in ["--node-http", "--node-ws"] {
        assert!(
            !help.contains(retired),
            "the retired {retired} must not survive in:\n{help}"
        );
    }
}

#[test]
fn one_repeatable_node_flag_classifies_each_occurrence() {
    let cli = parse(&[
        "degenbot",
        "--node",
        "http://127.0.0.1:8545",
        "--node",
        "wss://eth.example.com/ws",
        "--node",
        "/tmp/anvil.ipc",
    ]);
    let transports: Vec<NodeTransport> = cli.node.iter().map(|node| node.transport).collect();
    assert_eq!(
        transports,
        vec![NodeTransport::Http, NodeTransport::Ws, NodeTransport::Ipc]
    );
    let env = empty_env();
    let ctx = degenbot_cli::argv::context(&cli, &env);
    assert_eq!(
        ctx.node_overrides().http.as_deref(),
        Some("http://127.0.0.1:8545")
    );
    assert_eq!(
        ctx.node_overrides().ws.as_deref(),
        Some("wss://eth.example.com/ws")
    );
    assert_eq!(ctx.node_overrides().ipc.as_deref(), Some("/tmp/anvil.ipc"));
}

#[test]
fn a_node_value_no_transport_serves_is_a_usage_error() {
    for bad in ["ftp://x", "localhost:8545", ""] {
        let (code, rendered) = match Cli::try_parse_from(["degenbot", "--node", bad]) {
            Ok(_) => (0, String::new()),
            Err(error) => (error.exit_code(), error.render().to_string()),
        };
        assert_eq!(code, 2, "rendered: {rendered:?}");
        for form in ["wss://", "http://", "ipc://"] {
            assert!(
                rendered.contains(form),
                "the refusal names the {form} form: {rendered:?}"
            );
        }
    }
}

#[test]
fn config_arms_round_trip() {
    assert_eq!(
        resolve(&["degenbot", "config", "show"]),
        Command::Config(ConfigCommand::Show { resolved: false })
    );
    assert_eq!(
        resolve(&["degenbot", "config", "show", "--resolved"]),
        Command::Config(ConfigCommand::Show { resolved: true })
    );
    assert_eq!(
        resolve(&["degenbot", "config", "path"]),
        Command::Config(ConfigCommand::Path)
    );
}

#[expect(
    clippy::expect_used,
    reason = "test fixture: a missing group must fail the test loudly"
)]
#[test]
fn group_help_renders_the_leaf_commands() {
    let command = <Cli as clap::CommandFactory>::command();
    for (group, leaves) in [
        (
            "database",
            vec![
                "backup", "reset", "upgrade", "compact", "cutover", "heal", "inspect",
            ],
        ),
        ("exchange", vec!["activate", "deactivate"]),
        ("pool", vec!["update", "reset", "verify"]),
        (
            "aave",
            vec!["activate", "deactivate", "update", "sync", "position"],
        ),
        ("config", vec!["show", "path"]),
        ("fleet", vec!["posture"]),
        ("path", vec!["add", "discover"]),
        (
            "strategy",
            vec!["list", "show", "activate", "deactivate", "set", "default"],
        ),
    ] {
        let sub = command.find_subcommand(group).expect("group present");
        let help = sub.clone().render_help().to_string();
        for leaf in leaves {
            assert!(
                help.contains(leaf),
                "missing {leaf} in {group} help:\n{help}"
            );
        }
    }
}

#[test]
fn version_reports_the_workspace_version() {
    let rendered = match Cli::try_parse_from(["degenbot", "--version"]) {
        Ok(_) => String::new(),
        Err(error) => error.to_string(),
    };
    assert!(
        rendered.contains(env!("CARGO_PKG_VERSION")),
        "version line: {rendered:?}"
    );
}

#[test]
fn unknown_root_subcommand_exits_two_with_usage() {
    let (code, rendered) = match Cli::try_parse_from(["degenbot", "definitely-not-a-command"]) {
        Ok(_) => (0, String::new()),
        Err(error) => (error.exit_code(), error.render().to_string()),
    };
    assert_eq!(code, 2, "rendered: {rendered:?}");
    assert!(rendered.contains("Usage"), "rendered: {rendered:?}");
}

#[test]
fn missing_subcommand_is_a_typed_refusal() {
    let parsed = Cli::try_parse_from(["degenbot", "--database", "/tmp/degenbot.db"]);
    assert!(parsed.is_ok(), "the global-only form parses: {parsed:?}");
    let Ok(cli) = parsed else { return };
    assert!(matches!(
        resolve_with_env(&cli, &empty_env()),
        Err(CliError::InvalidArgument(_))
    ));
}

#[test]
fn run_args_pins_the_console_exit_codes() {
    // clap owns --help/--version (exit 0) and usage diagnostics (exit 2);
    // the facade returns the code rather than exiting the process, so both
    // entry surfaces share one contract.
    assert_eq!(degenbot_cli::run_args(&["--help".to_string()]), 0);
    assert_eq!(degenbot_cli::run_args(&["--version".to_string()]), 0);
    assert_eq!(
        degenbot_cli::run_args(&["definitely-not-a-command".to_string()]),
        2
    );
}

#[cfg(unix)]
#[test]
fn run_args_tolerates_non_utf8_argv() {
    // The binary parses `std::env::args_os()`, so argv bytes outside UTF-8
    // reach the composition root intact; clap's UnknownArgument usage code
    // is the correct refusal, never a panic.
    use std::os::unix::ffi::OsStringExt as _;
    let invalid = std::ffi::OsString::from_vec(vec![0xff, 0xfe]);
    assert_eq!(degenbot_cli::run_args(&[invalid]), 2);
}
