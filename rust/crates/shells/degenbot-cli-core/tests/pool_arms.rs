//! Integration tests for the `pool` command arms.
#![expect(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::Path;

use alloy::primitives::Address;
use degenbot_cli_core::{
    ensure_supported_registrations, run, run_with_cancel, CancelHandle, CliContext, CliError,
    Command, CommandReport, ExitCode, PoolCommand, PoolFamily, PoolReport, PromptPlan, Prompter,
};
use degenbot_config::MapEnv;
use degenbot_db::fixture::FixtureDb;
use degenbot_db::ops;
use degenbot_db::sync::{
    DiagnosticWrite, Mode, PreviewGuard, ProjectionId, ProjectionWriterGuard, RunOutcome,
    RunRegistry, RunStart, StatusUpdate, StopReason,
};
use degenbot_db::PoolResetClearOutcome;
use tempfile::TempDir;

struct NoPrompt {
    calls: RefCell<usize>,
}

impl NoPrompt {
    fn new() -> Self {
        Self {
            calls: RefCell::new(0),
        }
    }
}

impl Prompter for NoPrompt {
    fn confirm(&self, _message: &str, _default: bool) -> bool {
        *self.calls.borrow_mut() += 1;
        false
    }
}

fn write_db(dir: &Path) -> std::path::PathBuf {
    let path = dir.join("degenbot.db");
    ops::create_new_database(&path).unwrap();
    path
}

fn env_with_rpc() -> MapEnv {
    let mut map = BTreeMap::new();
    map.insert("DEGENBOT_DEFAULT_CHAIN_ID".to_string(), "8453".to_string());
    map.insert(
        "DEGENBOT_RPC_CHAINID_8453".to_string(),
        "http://127.0.0.1:1".to_string(),
    );
    MapEnv::new(map)
}

#[test]
fn pool_update_rejects_a_malformed_to_block_before_any_rpc() {
    let dir = TempDir::new().unwrap();
    let db = write_db(dir.path());
    let e = env_with_rpc();
    let ctx = CliContext::new(&e).with_database(db.display().to_string());
    let prompter = NoPrompt::new();
    let outcome = run(
        &Command::Pool(PoolCommand::Update {
            follow: false,
            to_block: Some("bogus".to_string()),
        }),
        &ctx,
        &prompter,
    );
    assert_eq!(outcome.exit_code, ExitCode::Failure);
    assert!(matches!(
        outcome.error(),
        Some(CliError::InvalidBlockTag(_))
    ));
    assert_eq!(*prompter.calls.borrow(), 0);
}

#[test]
fn pool_update_default_and_latest_take_no_target_read() {
    // An absent target and a bare `latest` both state no ceiling (ADR-119 D8: a
    // target is a ceiling to reach, not a pin), so neither is resolved before the
    // run: an unusable endpoint fails at the run's transport build, never at a
    // pre-run target resolution.
    for to_block in [None, Some("latest".to_string())] {
        let dir = TempDir::new().unwrap();
        let db = write_db(dir.path());
        let mut map = BTreeMap::new();
        map.insert("DEGENBOT_DEFAULT_CHAIN_ID".to_string(), "8453".to_string());
        map.insert(
            "DEGENBOT_RPC_CHAINID_8453".to_string(),
            DROP_ENDPOINT.to_string(),
        );
        let e = MapEnv::new(map);
        let ctx = CliContext::new(&e)
            .with_database(db.display().to_string())
            .with_chain_id("8453");
        let prompter = NoPrompt::new();
        let outcome = run(
            &Command::Pool(PoolCommand::Update {
                follow: false,
                to_block: to_block.clone(),
            }),
            &ctx,
            &prompter,
        );
        assert_eq!(
            outcome.exit_code,
            ExitCode::Failure,
            "{to_block:?} must reach the run"
        );
        assert!(
            matches!(outcome.error(), Some(CliError::PoolCoordinated { .. })),
            "{to_block:?}: expected the run's own transport failure, got {:?}",
            outcome.error()
        );
        assert!(
            !matches!(outcome.error(), Some(CliError::BlockResolution(_))),
            "{to_block:?}: the arm resolves no target before the run"
        );
    }
}

#[test]
fn pool_follow_and_to_block_are_mutually_exclusive() {
    let dir = TempDir::new().unwrap();
    let db = write_db(dir.path());
    let e = env_with_rpc();
    let ctx = CliContext::new(&e).with_database(db.display().to_string());
    let outcome = run(
        &Command::Pool(PoolCommand::Update {
            follow: true,
            to_block: Some("100".to_string()),
        }),
        &ctx,
        &NoPrompt::new(),
    );
    assert_eq!(outcome.exit_code, ExitCode::Failure);
    assert!(
        matches!(outcome.error(), Some(CliError::InvalidArgument(message)) if message.contains("--follow"))
    );
}

#[test]
fn pool_update_cancel_with_no_active_exchanges_is_cancelled_not_complete() {
    // B7-C1: the latch is read before the registry census, so an invocation the
    // operator cancelled with an empty exchange table is a cancelled run — it must
    // not render (or exit) as a completed empty update.
    let dir = TempDir::new().unwrap();
    let db = write_db(dir.path());
    let e = env_with_rpc();
    let ctx = CliContext::new(&e)
        .with_database(db.display().to_string())
        .with_chain_id("8453");
    let prompter = NoPrompt::new();
    let cancel = CancelHandle::new();
    cancel.cancel();
    let outcome = run_with_cancel(
        &Command::Pool(PoolCommand::Update {
            follow: false,
            to_block: Some("100".to_string()),
        }),
        &ctx,
        &prompter,
        &cancel,
    );

    assert_eq!(
        outcome.exit_code,
        ExitCode::Success,
        "a cancel is a terminal outcome, not a failure: {:?}",
        outcome.error()
    );
    let Some(CommandReport::Pool(PoolReport::UpdatedCoordinated { sync, .. })) = outcome.report()
    else {
        panic!("expected UpdatedCoordinated, got {:?}", outcome.report());
    };
    assert_eq!(
        sync.outcome,
        degenbot_cli_core::CoordinatedOutcome::Cancelled,
        "the latch is observed before the empty-registry shortcut"
    );
    assert!(
        !sync.is_complete(),
        "a cancelled empty run must never read as complete"
    );
    let lines = outcome.report().unwrap().render_lines();
    assert!(lines[0].contains("cancelled"), "{lines:?}");
    assert!(lines[0].contains("NOT reached"), "{lines:?}");
    assert!(!lines[0].contains("complete —"), "{lines:?}");
}

#[test]
fn pool_follow_without_chain_id_follows_every_active_chain() {
    let dir = TempDir::new().unwrap();
    let db = write_db(dir.path());
    activate_uniswap_v3_on_chains(&db, &[1, 8453]);
    let mut map = BTreeMap::new();
    map.insert(
        "DEGENBOT_RPC_CHAINID_1".to_string(),
        "http://127.0.0.1:1".to_string(),
    );
    map.insert(
        "DEGENBOT_RPC_CHAINID_8453".to_string(),
        "http://127.0.0.1:1".to_string(),
    );
    let e = MapEnv::new(map);
    let ctx = CliContext::new(&e).with_database(db.display().to_string());
    let cancel = CancelHandle::new();
    cancel.cancel();
    let outcome = run_with_cancel(
        &Command::Pool(PoolCommand::Update {
            follow: true,
            to_block: None,
        }),
        &ctx,
        &NoPrompt::new(),
        &cancel,
    );
    assert_eq!(
        outcome.exit_code,
        ExitCode::Success,
        "{:?}",
        outcome.error()
    );
    let Some(CommandReport::Pool(PoolReport::UpdatedAllChains { chains })) = outcome.report()
    else {
        panic!("expected UpdatedAllChains, got {:?}", outcome.report());
    };
    assert_eq!(
        chains
            .iter()
            .map(|entry| entry.chain_id)
            .collect::<Vec<_>>(),
        vec![1, 8453]
    );
    assert!(chains.iter().all(|entry| {
        entry.sync.outcome == degenbot_cli_core::CoordinatedOutcome::Cancelled
            && entry.sync.policy.is_follow()
    }));
    let lines = outcome.report().unwrap().render_lines();
    assert!(
        lines
            .iter()
            .any(|line| line.starts_with("Chain 1: follow cancelled")),
        "{lines:?}"
    );
    assert!(
        lines
            .iter()
            .any(|line| line.starts_with("Chain 8453: follow cancelled")),
        "{lines:?}"
    );
}

#[test]
fn pool_follow_cancel_is_a_truthful_follow_cancelled_report() {
    let dir = TempDir::new().unwrap();
    let db = write_db(dir.path());
    {
        let (handle, _state) = FixtureDb::open_for_writes(&db).unwrap();
        let exchange = handle
            .upsert_exchange(8453, "uniswap_v3", Address::repeat_byte(0xf2), None)
            .unwrap();
        handle.set_exchange_active(exchange.id, true).unwrap();
    }
    let e = env_with_rpc();
    let ctx = CliContext::new(&e).with_database(db.display().to_string());
    let cancel = CancelHandle::new();
    cancel.cancel();
    let outcome = run_with_cancel(
        &Command::Pool(PoolCommand::Update {
            follow: true,
            to_block: None,
        }),
        &ctx,
        &NoPrompt::new(),
        &cancel,
    );
    assert_eq!(outcome.exit_code, ExitCode::Success);
    let Some(CommandReport::Pool(PoolReport::UpdatedCoordinated { sync, .. })) = outcome.report()
    else {
        panic!("expected UpdatedCoordinated, got {:?}", outcome.report());
    };
    assert_eq!(
        sync.outcome,
        degenbot_cli_core::CoordinatedOutcome::Cancelled
    );
    assert!(sync.policy.is_follow());
    assert!(!sync.is_complete());
    let lines = outcome.report().unwrap().render_lines();
    assert!(lines[0].contains("follow cancelled"), "{lines:?}");
    assert!(!lines[0].contains("complete —"), "{lines:?}");
    assert!(
        lines.iter().any(|line| line.contains("policy follow")),
        "{lines:?}"
    );
}

#[test]
#[expect(clippy::assert_is_empty)]
fn pool_update_with_no_active_exchanges_advances_nothing_and_says_so() {
    // A numeric target takes no chain read, the CLI's live-provider wrapper
    // builds an HTTP transport WITHOUT dialing (connection-pool construction is
    // lazy), and the coordinated arm registers no exchange, so this exercises the
    // success path offline. The report must not claim coverage it never derived.
    let dir = TempDir::new().unwrap();
    let db = write_db(dir.path());
    let e = env_with_rpc();
    let ctx = CliContext::new(&e)
        .with_database(db.display().to_string())
        .with_chain_id("8453");
    let prompter = NoPrompt::new();
    let outcome = run(
        &Command::Pool(PoolCommand::Update {
            follow: false,
            to_block: Some("100".to_string()),
        }),
        &ctx,
        &prompter,
    );
    assert_eq!(outcome.exit_code, ExitCode::Success);
    let Some(CommandReport::Pool(PoolReport::UpdatedCoordinated { sync, .. })) = outcome.report()
    else {
        panic!("expected UpdatedCoordinated, got {:?}", outcome.report());
    };
    assert_eq!(
        sync.outcome,
        degenbot_cli_core::CoordinatedOutcome::NoActiveExchanges
    );
    assert_eq!(sync.target, Some(100));
    assert_eq!(sync.total, 0);
    assert!(sync.batches.is_empty());
    assert_eq!(
        outcome.report().unwrap().render_lines()[0],
        "Chain 8453: no active exchange; no pool was advanced."
    );
}

#[test]
fn pool_update_cancel_is_a_truthful_incomplete_report() {
    // A pre-cancelled handle stops the coordinated run before any exchange is
    // driven: the arm renders the cancelled report — the SUCCESS exit code,
    // distinct from the failure code — and the report states that the target was
    // NOT reached rather than dressing the stop up as completion.
    let dir = TempDir::new().unwrap();
    let db = write_db(dir.path());
    {
        let (handle, _state) = FixtureDb::open_for_writes(&db).unwrap();
        let exchange = handle
            .upsert_exchange(8453, "uniswap_v3", Address::repeat_byte(0xf1), None)
            .unwrap();
        handle.set_exchange_active(exchange.id, true).unwrap();
    }
    let e = env_with_rpc();
    let ctx = CliContext::new(&e).with_database(db.display().to_string());
    let prompter = NoPrompt::new();
    let cancel = CancelHandle::new();
    cancel.cancel();
    let outcome = run_with_cancel(
        &Command::Pool(PoolCommand::Update {
            follow: false,
            to_block: Some("100".to_string()),
        }),
        &ctx,
        &prompter,
        &cancel,
    );

    assert_ne!(
        ExitCode::Success.code(),
        ExitCode::Failure.code(),
        "cancellation exits on its own code, not the failure code",
    );
    assert_eq!(outcome.exit_code, ExitCode::Success);
    let Some(CommandReport::Pool(PoolReport::UpdatedCoordinated { sync, .. })) = outcome.report()
    else {
        panic!("expected UpdatedCoordinated, got {:?}", outcome.report());
    };
    assert_eq!(
        sync.outcome,
        degenbot_cli_core::CoordinatedOutcome::Cancelled
    );
    assert!(
        !sync.is_complete(),
        "a cancelled run never reads as complete"
    );
    assert!(
        sync.batches.is_empty(),
        "nothing committed before the cancel"
    );
    let lines = outcome.report().unwrap().render_lines();
    assert!(lines[0].contains("cancelled"), "{lines:?}");
    assert!(lines[0].contains("NOT reached"), "{lines:?}");
    assert!(!lines[0].contains("complete —"), "{lines:?}");
}

#[test]
#[expect(clippy::too_many_lines)]
fn pool_update_pre_cancel_reports_durable_pending_pool_without_rpc() {
    // B21-C2: a cancelled report is derived from durable state, not from the
    // (empty) list of runs the coordinator happened to start. A pending pool
    // seeded before the run must appear in the cancelled report even though the
    // handle was already cancelled and no client was dialed.
    let dir = TempDir::new().unwrap();
    let db = write_db(dir.path());
    let exchange_id = {
        let (handle, _state) = FixtureDb::open_for_writes(&db).unwrap();
        let exchange = handle
            .upsert_exchange(8453, "uniswap_v2", Address::repeat_byte(0xf1), None)
            .unwrap();
        handle.set_exchange_active(exchange.id, true).unwrap();
        exchange.id
    };
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute(
        "INSERT INTO erc20_tokens (id, chain, address) VALUES (1, 8453, ?1), (2, 8453, ?2)",
        rusqlite::params![
            Address::repeat_byte(0x01).to_checksum(None),
            Address::repeat_byte(0x02).to_checksum(None),
        ],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO pools (id, address, chain, kind, token0_id, token1_id, exchange_id) \
         VALUES (1, ?1, 8453, 'uniswap_v2', 1, 2, ?2)",
        rusqlite::params![Address::repeat_byte(0x81).to_checksum(None), exchange_id],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO uniswap_v2_pools (pool_id, fee_token0, fee_token1, fee_denominator) \
         VALUES (1, 3, 3, 1000)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO pool_sync_cursors (subject_kind, subject_id, exchange_id, state) \
         VALUES ('pool', 1, ?1, 'pending')",
        rusqlite::params![exchange_id],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO exchange_discovery_state \
         (exchange_id, covered_from_genesis, scanned_block, scanned_hash, scanned_origin) \
         VALUES (?1, 0, 80, ?2, 'windowed')",
        rusqlite::params![
            exchange_id,
            alloy::primitives::B256::repeat_byte(0xab).to_string()
        ],
    )
    .unwrap();
    drop(conn);

    let e = env_with_rpc();
    let ctx = CliContext::new(&e).with_database(db.display().to_string());
    let cancel = CancelHandle::new();
    cancel.cancel();
    let outcome = run_with_cancel(
        &Command::Pool(PoolCommand::Update {
            follow: false,
            to_block: Some("100".to_string()),
        }),
        &ctx,
        &NoPrompt::new(),
        &cancel,
    );
    assert_eq!(
        outcome.exit_code,
        ExitCode::Success,
        "{:?}",
        outcome.error()
    );
    let Some(CommandReport::Pool(PoolReport::UpdatedCoordinated { sync, .. })) = outcome.report()
    else {
        panic!("expected UpdatedCoordinated, got {:?}", outcome.report());
    };
    assert_eq!(
        sync.outcome,
        degenbot_cli_core::CoordinatedOutcome::Cancelled
    );
    assert_eq!(sync.total, 1);
    assert_eq!(sync.pending, 1);
    assert_eq!(sync.missing_cursor, 0);
    assert_eq!(sync.incomplete_count(), 1);
    assert_eq!(sync.exchanges.len(), 1);
    assert_eq!(sync.exchanges[0].name, "uniswap_v2");
    assert_eq!(
        sync.exchanges[0].stop,
        degenbot_pool_updater::RunStop::Cancelled
    );
    assert_eq!(sync.exchanges[0].pending, 1);
    assert_eq!(sync.exchanges[0].missing_cursor, 0);
    assert_eq!(sync.exchanges[0].incomplete, 1);
    assert_eq!(sync.exchanges[0].coverage, None);
    assert_eq!(sync.exchanges[0].last_head, None);
    assert!(sync.exchanges[0].scan_frontier.is_some());
    assert!(!sync.is_complete());
    let lines = outcome.report().unwrap().render_lines();
    assert!(lines[0].contains("cancelled"), "{lines:?}");
    assert!(
        lines
            .iter()
            .any(|line| line.contains("incomplete 1") && line.contains("1 pending")),
        "{lines:?}"
    );
    assert!(!lines[0].contains("complete —"), "{lines:?}");
}

#[test]
fn pool_update_without_a_chain_id_and_no_active_exchanges_says_so() {
    let dir = TempDir::new().unwrap();
    let db = write_db(dir.path());
    let e = MapEnv::new(BTreeMap::new());
    let ctx = CliContext::new(&e).with_database(db.display().to_string());
    let outcome = run(
        &Command::Pool(PoolCommand::Update {
            follow: false,
            to_block: Some("100".to_string()),
        }),
        &ctx,
        &NoPrompt::new(),
    );
    assert_eq!(
        outcome.exit_code,
        ExitCode::Success,
        "{:?}",
        outcome.error()
    );
    let Some(CommandReport::Pool(PoolReport::UpdatedAllChains { chains })) = outcome.report()
    else {
        panic!("expected UpdatedAllChains, got {:?}", outcome.report());
    };
    assert_eq!(chains.len(), 0);
    assert_eq!(
        outcome.report().unwrap().render_lines()[0],
        "No active exchanges on any chain; no pool was advanced."
    );
}

fn activate_uniswap_v3_on_chains(db_path: &Path, chains: &[i64]) {
    ensure_supported_registrations(db_path).unwrap();
    let conn = rusqlite::Connection::open(db_path).unwrap();
    for chain_id in chains {
        conn.execute(
            "UPDATE exchanges SET active = 1 WHERE chain_id = ?1 AND name = 'uniswap_v3'",
            rusqlite::params![chain_id],
        )
        .unwrap();
    }
}

fn two_chain_node_env(node1_url: &str, base_url: &str) -> MapEnv {
    let mut map = BTreeMap::new();
    // An env default must not silently narrow the all-chains default.
    map.insert("DEGENBOT_DEFAULT_CHAIN_ID".to_string(), "1".to_string());
    map.insert("DEGENBOT_RPC_CHAINID_1".to_string(), node1_url.to_string());
    map.insert(
        "DEGENBOT_RPC_CHAINID_8453".to_string(),
        base_url.to_string(),
    );
    MapEnv::new(map)
}

#[test]
fn pool_update_without_chain_id_syncs_every_active_chain() {
    let dir = TempDir::new().unwrap();
    let db = write_db(dir.path());
    activate_uniswap_v3_on_chains(&db, &[1, 8453]);
    let node1 = StubNode::spawn_for_chain(1, true);
    let node_base = StubNode::spawn_for_chain(8453, true);
    let env = two_chain_node_env(&node1.url, &node_base.url);
    let ctx = CliContext::new(&env).with_database(db.display().to_string());
    let outcome = run(
        &Command::Pool(PoolCommand::Update {
            follow: false,
            to_block: Some("100".to_string()),
        }),
        &ctx,
        &NoPrompt::new(),
    );
    assert_eq!(
        outcome.exit_code,
        ExitCode::Success,
        "{:?}",
        outcome.error()
    );
    let Some(CommandReport::Pool(PoolReport::UpdatedAllChains { chains })) = outcome.report()
    else {
        panic!("expected UpdatedAllChains, got {:?}", outcome.report());
    };
    assert_eq!(
        chains
            .iter()
            .map(|entry| entry.chain_id)
            .collect::<Vec<_>>(),
        vec![1, 8453]
    );
    assert!(chains.iter().all(|entry| entry.sync.is_complete()));
    let lines = outcome.report().unwrap().render_lines();
    assert!(
        lines
            .iter()
            .any(|line| line.starts_with("Chain 1: complete")),
        "{lines:?}"
    );
    assert!(
        lines
            .iter()
            .any(|line| line.starts_with("Chain 8453: complete")),
        "{lines:?}"
    );
}

#[test]
fn pool_update_explicit_chain_id_updates_only_that_chain() {
    let dir = TempDir::new().unwrap();
    let db = write_db(dir.path());
    activate_uniswap_v3_on_chains(&db, &[1, 8453]);
    let node1 = StubNode::spawn_for_chain(1, true);
    let node_base = StubNode::spawn_for_chain(8453, true);
    let env = two_chain_node_env(&node1.url, &node_base.url);
    let ctx = CliContext::new(&env)
        .with_database(db.display().to_string())
        .with_chain_id("1");
    let outcome = run(
        &Command::Pool(PoolCommand::Update {
            follow: false,
            to_block: Some("100".to_string()),
        }),
        &ctx,
        &NoPrompt::new(),
    );
    assert_eq!(
        outcome.exit_code,
        ExitCode::Success,
        "{:?}",
        outcome.error()
    );
    let Some(CommandReport::Pool(PoolReport::UpdatedCoordinated { chain_id, sync, .. })) =
        outcome.report()
    else {
        panic!(
            "expected UpdatedCoordinated for an explicit --chain-id, got {:?}",
            outcome.report()
        );
    };
    assert_eq!(*chain_id, 1);
    assert!(sync.is_complete());
    let conn = rusqlite::Connection::open(&db).unwrap();
    let base_exchange_id: i64 = conn
        .query_row(
            "SELECT id FROM exchanges WHERE chain_id = 8453 AND name = 'uniswap_v3'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let base_runs: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM updater_run_registry WHERE projection_key = ?1",
            rusqlite::params![format!("pool-exchange:8453:{base_exchange_id}")],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(base_runs, 0, "the unnamed chain must not have been updated");
}

#[test]
fn pool_verify_requires_a_pool_manager_for_v4() {
    let dir = TempDir::new().unwrap();
    let db = write_db(dir.path());
    let e = MapEnv::new(BTreeMap::new());
    let ctx = CliContext::new(&e).with_database(db.display().to_string());
    let prompter = NoPrompt::new();
    let outcome = run(
        &Command::Pool(PoolCommand::Verify {
            rpc_url: "http://127.0.0.1:1".to_string(),
            chain_id: 8453,
            block_number: 1,
            pool: "0x0000000000000000000000000000000000000000000000000000000000000001".to_string(),
            family: PoolFamily::V4,
            pool_manager: None,
        }),
        &ctx,
        &prompter,
    );
    assert_eq!(outcome.exit_code, ExitCode::Failure);
    assert_eq!(
        outcome.error().unwrap().message(),
        "--pool-manager is required for --family v4 (the PoolManager singleton)."
    );
}

#[test]
fn pool_verify_rejects_an_unparseable_v3_address() {
    let dir = TempDir::new().unwrap();
    let db = write_db(dir.path());
    let e = MapEnv::new(BTreeMap::new());
    let ctx = CliContext::new(&e).with_database(db.display().to_string());
    let prompter = NoPrompt::new();
    let outcome = run(
        &Command::Pool(PoolCommand::Verify {
            rpc_url: "http://127.0.0.1:1".to_string(),
            chain_id: 8453,
            block_number: 1,
            pool: "not-an-address".to_string(),
            family: PoolFamily::V3,
            pool_manager: None,
        }),
        &ctx,
        &prompter,
    );
    assert_eq!(outcome.exit_code, ExitCode::Failure);
    assert!(matches!(outcome.error(), Some(CliError::InvalidAddress(_))));
}

#[test]
fn pool_verify_unknown_v3_pool_is_a_typed_failure() {
    let dir = TempDir::new().unwrap();
    let db = write_db(dir.path());
    let e = MapEnv::new(BTreeMap::new());
    let ctx = CliContext::new(&e).with_database(db.display().to_string());
    let prompter = NoPrompt::new();
    let outcome = run(
        &Command::Pool(PoolCommand::Verify {
            rpc_url: "http://127.0.0.1:1".to_string(),
            chain_id: 8453,
            block_number: 1,
            pool: "0x1111111111111111111111111111111111111111".to_string(),
            family: PoolFamily::V3,
            pool_manager: None,
        }),
        &ctx,
        &prompter,
    );
    assert_eq!(outcome.exit_code, ExitCode::Failure);
    assert!(matches!(
        outcome.error(),
        Some(CliError::InvalidArgument(_))
    ));
}

#[test]
fn prompt_plans_are_none_for_both_pool_arms() {
    let e = MapEnv::new(BTreeMap::new());
    let ctx = CliContext::new(&e);
    assert_eq!(
        PoolCommand::Update {
            follow: false,
            to_block: None,
        }
        .prompt_plan(&ctx),
        PromptPlan::None
    );
    assert_eq!(
        PoolCommand::Verify {
            rpc_url: "x".to_string(),
            chain_id: 1,
            block_number: 1,
            pool: "x".to_string(),
            family: PoolFamily::V3,
            pool_manager: None,
        }
        .prompt_plan(&ctx),
        PromptPlan::None
    );
    assert_eq!(
        ExitCode::from(&CliError::InvalidBlockTag("x".to_string())),
        ExitCode::Failure
    );
}

// The connection-class failure is injected honestly through the real seam:
// an unparseable RPC URL makes `AlloyProvider::new` return
// `ProviderError::ConnectionFailed` (the variant the transport's
// `BackendGone` maps onto) before any network is touched.
const DROP_ENDPOINT: &str = "http://[::1";

/// Register the supported chain-8453 pairs, activate them, and stage their
/// cursors so all three resume groups exist: the first row is already at the
/// requested target (current), most sit at block 50 (behind), and every third
/// remaining row was never updated. Returns the staged `(name, cursor)` pairs.
fn exchange_active(db_path: &Path, chain_id: i64, name: &str) -> bool {
    let conn = rusqlite::Connection::open(db_path).unwrap();
    conn.query_row(
        "SELECT active FROM exchanges WHERE chain_id = ?1 AND name = ?2",
        rusqlite::params![chain_id, name],
        |row| row.get(0),
    )
    .unwrap()
}

fn bare_env() -> MapEnv {
    MapEnv::new(BTreeMap::new())
}

#[test]
fn pool_reset_dry_run_states_the_plan_and_writes_nothing() {
    let dir = TempDir::new().unwrap();
    let db = write_db(dir.path());
    ensure_supported_registrations(&db).unwrap();
    let before = exchange_active(&db, 8453, "uniswap_v3");
    let e = bare_env();
    let ctx = CliContext::new(&e).with_database(db.display().to_string());
    let outcome = run(
        &Command::Pool(PoolCommand::Reset {
            chain: "8453".to_string(),
            name: "uniswap_v3".to_string(),
            dry_run: true,
        }),
        &ctx,
        &NoPrompt::new(),
    );
    assert_eq!(outcome.exit_code, ExitCode::Success);
    match outcome.report() {
        Some(CommandReport::Pool(PoolReport::Reset {
            name,
            counts,
            dry_run,
            reinit,
            ..
        })) => {
            assert_eq!(name, "uniswap_v3");
            assert!(dry_run, "the plan is a preview");
            assert!(reinit.is_none(), "a preview re-seeds nothing");
            assert!(
                !counts.is_empty(),
                "the plan states the per-relation counts"
            );
        }
        other => panic!("expected a reset plan, got {other:?}"),
    }
    assert_eq!(
        exchange_active(&db, 8453, "uniswap_v3"),
        before,
        "a dry run writes nothing"
    );
}

#[test]
fn pool_reset_purges_one_exchange_and_re_seeds_its_configuration_substrate() {
    let dir = TempDir::new().unwrap();
    let db = write_db(dir.path());
    let staged = seed_active_exchanges(&db, 8453);
    let target = staged
        .iter()
        .find(|(name, _)| name == "uniswap_v3")
        .expect("the supported registrations include uniswap_v3");
    let sibling = staged
        .iter()
        .find(|(name, _)| name != "uniswap_v3")
        .expect("the chain registers more than one exchange");
    let sibling_before = exchange_active(&db, 8453, &sibling.0);
    let e = bare_env();
    let ctx = CliContext::new(&e).with_database(db.display().to_string());
    let outcome = run(
        &Command::Pool(PoolCommand::Reset {
            chain: "8453".to_string(),
            name: target.0.clone(),
            dry_run: false,
        }),
        &ctx,
        &NoPrompt::new(),
    );
    assert_eq!(
        outcome.exit_code,
        ExitCode::Success,
        "{:?}",
        outcome.error()
    );
    match outcome.report() {
        Some(CommandReport::Pool(PoolReport::Reset {
            dry_run, reinit, ..
        })) => {
            assert!(!dry_run);
            let reinit = reinit.as_ref().expect("a reset reads its facts back");
            assert!(reinit.exchange_activated);
            assert!(
                !reinit.discovery_state_present,
                "discovery state is cleared"
            );
            assert!(!reinit.discovery_covered_from_genesis);
            assert_eq!(reinit.pool_cursors_remaining, 0);
            assert_eq!(reinit.receipts_remaining, 0);
        }
        other => panic!("expected a reset report, got {other:?}"),
    }
    assert!(
        exchange_active(&db, 8453, &target.0),
        "the reset exchange is re-seeded active"
    );
    let conn = rusqlite::Connection::open(&db).unwrap();
    let target_cursors: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM pool_sync_cursors c JOIN exchanges e ON e.id = c.exchange_id \
             WHERE e.chain_id = 8453 AND e.name = ?1",
            [&target.0],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(target_cursors, 0, "the reset clears the exchange's cursors");
    drop(conn);
    assert_eq!(
        exchange_active(&db, 8453, &sibling.0),
        sibling_before,
        "a reset names ONE exchange and never every exchange"
    );
}

#[test]
fn pool_reset_of_an_unknown_exchange_is_refused_before_any_write() {
    let dir = TempDir::new().unwrap();
    let db = write_db(dir.path());
    ensure_supported_registrations(&db).unwrap();
    let e = bare_env();
    let ctx = CliContext::new(&e).with_database(db.display().to_string());
    let outcome = run(
        &Command::Pool(PoolCommand::Reset {
            chain: "8453".to_string(),
            name: "not_a_dex".to_string(),
            dry_run: false,
        }),
        &ctx,
        &NoPrompt::new(),
    );
    assert_eq!(outcome.exit_code, ExitCode::Failure);
    assert!(matches!(
        outcome.error(),
        Some(CliError::UnknownExchange { chain_id: 8453, name }) if name == "not_a_dex"
    ));
}

fn seed_active_exchanges(db_path: &Path, chain_id: i64) -> Vec<(String, Option<i64>)> {
    ensure_supported_registrations(db_path).unwrap(); // already registered; idempotent
    let conn = rusqlite::Connection::open(db_path).unwrap();
    conn.execute_batch(
        "INSERT OR IGNORE INTO erc20_tokens (id, chain, address, name, symbol, decimals) VALUES \
         (1, 8453, '0x0000000000000000000000000000000000000001', 'T0', 'T0', 18), \
         (2, 8453, '0x0000000000000000000000000000000000000002', 'T1', 'T1', 18);",
    )
    .unwrap();
    let rows: Vec<(i64, String)> = {
        let mut statement = conn
            .prepare("SELECT id, name FROM exchanges WHERE chain_id = ?1 ORDER BY id")
            .unwrap();
        let mapped = statement
            .query_map([chain_id], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap();
        mapped.map(|row| row.unwrap()).collect()
    };
    let mut staged = Vec::with_capacity(rows.len());
    for (index, (id, name)) in rows.iter().enumerate() {
        let cursor = if index == 0 {
            Some(500)
        } else if index % 3 == 2 {
            None
        } else {
            Some(50)
        };
        conn.execute(
            "UPDATE exchanges SET active = 1 WHERE id = ?1",
            rusqlite::params![id],
        )
        .unwrap();
        let pool_address = format!("0x{:040x}", 0x1000_u64 + u64::try_from(*id).unwrap());
        conn.execute(
            "INSERT INTO pools (address, chain, kind, token0_id, token1_id, exchange_id) \
             VALUES (?1, ?2, ?3, 1, 2, ?4)",
            rusqlite::params![pool_address, chain_id, name, id],
        )
        .unwrap();
        let pool_id = conn.last_insert_rowid();
        if let Some(block) = cursor {
            let hash = format!("0x{}", "11".repeat(32));
            conn.execute(
                "INSERT INTO pool_sync_cursors \
                 (subject_kind, subject_id, exchange_id, state, snapshot_block, snapshot_hash, \
                  synced_through_block, synced_through_hash) \
                 VALUES ('pool', ?1, ?2, 'ready', ?3, ?4, ?3, ?4)",
                rusqlite::params![pool_id, id, block, hash],
            )
            .unwrap();
        }
        staged.push((name.clone(), cursor));
    }
    staged
}

/// Run `pool update --to-block 100` against the drop endpoint (no network is
/// touched) on a temp database and return the rendered failure message.
fn drop_failure_message(db_path: &Path) -> String {
    let mut map = BTreeMap::new();
    map.insert("DEGENBOT_DEFAULT_CHAIN_ID".to_string(), "8453".to_string());
    map.insert(
        "DEGENBOT_RPC_CHAINID_8453".to_string(),
        DROP_ENDPOINT.to_string(),
    );
    let e = MapEnv::new(map);
    let ctx = CliContext::new(&e).with_database(db_path.display().to_string());
    let prompter = NoPrompt::new();
    let outcome = run(
        &Command::Pool(PoolCommand::Update {
            follow: false,
            to_block: Some("100".to_string()),
        }),
        &ctx,
        &prompter,
    );
    assert_eq!(outcome.exit_code, ExitCode::Failure);
    assert!(
        matches!(outcome.error(), Some(CliError::PoolCoordinated { .. })),
        "expected PoolCoordinated, got {:?}",
        outcome.error()
    );
    outcome.error().unwrap().message()
}

#[test]
fn pool_update_transport_failure_names_endpoint_chain_and_range() {
    let dir = TempDir::new().unwrap();
    let db = write_db(dir.path());
    let staged = seed_active_exchanges(&db, 8453);
    assert!(!staged.is_empty(), "the fixture must register exchanges");
    let message = drop_failure_message(&db);
    // The failure names the endpoint and chain the coordinated run was bound to,
    // and keeps the library's own refusal as the detail.
    assert!(
        message.contains(&format!("pool update against {DROP_ENDPOINT} failed")),
        "endpoint wording missing: {message}"
    );
    assert!(message.contains("8453"), "chain missing: {message}");
    assert!(
        message.contains("the head read failed") || message.contains("failed"),
        "the cause is kept as detail: {message}"
    );
    assert!(
        message.contains("pool(s) incomplete"),
        "the derived per-exchange state is carried for the rerun: {message}"
    );
}

#[test]
fn pool_update_failure_renders_sticky_floors_for_ready_plus_pending_and_cursorless() {
    let dir = TempDir::new().unwrap();
    let db = write_db(dir.path());
    ensure_supported_registrations(&db).unwrap();
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch(
        "INSERT OR IGNORE INTO erc20_tokens (id, chain, address, name, symbol, decimals) VALUES \
         (1, 8453, '0x0000000000000000000000000000000000000001', 'T0', 'T0', 18), \
         (2, 8453, '0x0000000000000000000000000000000000000002', 'T1', 'T1', 18);",
    )
    .unwrap();
    let rows: Vec<(i64, String)> = {
        let mut statement = conn
            .prepare(
                "SELECT id, name FROM exchanges \
                 WHERE chain_id = 8453 AND name IN ('sushiswap_v2', 'uniswap_v3') \
                 ORDER BY name",
            )
            .unwrap();
        let mapped = statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap();
        mapped.map(|row| row.unwrap()).collect()
    };
    assert_eq!(
        rows.len(),
        2,
        "the supported registrations include both exchanges"
    );
    let hash = format!("0x{}", "11".repeat(32));
    for (index, (id, name)) in rows.iter().enumerate() {
        conn.execute(
            "UPDATE exchanges SET active = 1 WHERE id = ?1",
            rusqlite::params![id],
        )
        .unwrap();
        for slot in 0..2_i64 {
            let pool_id = i64::try_from(index).unwrap() * 10 + slot + 1;
            let address = format!("0x{:040x}", 0x2000_u64 + u64::try_from(pool_id).unwrap());
            conn.execute(
                "INSERT INTO pools (id, address, chain, kind, token0_id, token1_id, exchange_id) \
                 VALUES (?1, ?2, 8453, ?3, 1, 2, ?4)",
                rusqlite::params![pool_id, address, name, id],
            )
            .unwrap();
            if slot == 0 {
                conn.execute(
                    "INSERT INTO pool_sync_cursors \
                     (subject_kind, subject_id, exchange_id, state, snapshot_block, snapshot_hash, \
                      synced_through_block, synced_through_hash) \
                     VALUES ('pool', ?1, ?2, 'ready', 50, ?3, 50, ?3)",
                    rusqlite::params![pool_id, id, hash],
                )
                .unwrap();
            } else if name == "sushiswap_v2" {
                conn.execute(
                    "INSERT INTO pool_sync_cursors (subject_kind, subject_id, exchange_id, state) \
                     VALUES ('pool', ?1, ?2, 'pending')",
                    rusqlite::params![pool_id, id],
                )
                .unwrap();
            }
        }
    }
    drop(conn);

    let message = drop_failure_message(&db);
    assert!(
        message.contains("sushiswap_v2: 1 of 2 pool(s) incomplete (1 pending, 0 missing cursor"),
        "ready+explicit-pending exchange with a sticky unknown floor: {message}"
    );
    assert!(
        message.contains("uniswap_v3: 1 of 2 pool(s) incomplete (1 pending, 1 missing cursor"),
        "ready+cursor-less exchange with a sticky unknown floor: {message}"
    );
    assert!(
        message.contains("minimum synced-through coverage unknown"),
        "sticky NULL floors render as unknown: {message}"
    );
}
#[test]
fn pool_update_failure_reports_per_exchange_resume_state() {
    let dir = TempDir::new().unwrap();
    let db = write_db(dir.path());
    seed_active_exchanges(&db, 8453);
    let message = drop_failure_message(&db);
    // Classify from the same read-only view the failure report uses, so the
    // assertions are independent of the staged fixture's id order.
    let conn = rusqlite::Connection::open(&db).unwrap();
    let mut statement = conn
        .prepare(
            "SELECT e.name, MAX(c.synced_through_block) FROM exchanges e \
             LEFT JOIN pools p ON p.exchange_id = e.id \
             LEFT JOIN pool_sync_cursors c \
               ON c.subject_kind = 'pool' AND c.subject_id = p.id AND c.exchange_id = e.id \
             WHERE e.chain_id = 8453 AND e.active = 1 GROUP BY e.id, e.name ORDER BY e.name",
        )
        .unwrap();
    let rows: Vec<(String, Option<i64>)> = statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .map(|row| row.unwrap())
        .collect();
    assert!(!rows.is_empty(), "the fixture must register exchanges");
    let current: Vec<String> = rows
        .iter()
        .filter(|(_, cursor)| matches!(cursor, Some(block) if *block >= 100))
        .map(|(name, _)| name.clone())
        .collect();
    let behind: Vec<String> = rows
        .iter()
        .filter(|(_, cursor)| matches!(cursor, Some(block) if *block < 100))
        .map(|(name, cursor)| format!("{name} (block {})", cursor.unwrap()))
        .collect();
    let never: Vec<String> = rows
        .iter()
        .filter(|(_, cursor)| cursor.is_none())
        .map(|(name, _)| name.clone())
        .collect();
    // Every active exchange is named with its derived coordinator state, so the
    // rerun knows which of them still has pending work.
    for (name, _) in &rows {
        assert!(
            message.contains(&format!("  {name}: ")),
            "exchange {name} is missing from the failure report: {message}"
        );
    }
    assert!(
        current.is_empty() || message.contains("pool(s) incomplete"),
        "{message}"
    );
    assert!(
        behind.is_empty() || message.contains("pool(s) incomplete"),
        "{message}"
    );
    assert!(
        !never.is_empty(),
        "the fixture stages never-updated exchanges"
    );
    assert!(
        message.contains("pool(s) incomplete"),
        "the failure report uses the incomplete aggregate: {message}"
    );
    assert!(
        message.contains("missing cursor"),
        "a cursor-less registered subject is surfaced as missing cursor: {message}"
    );
}

/// The finalized watermark the stub node reports, and a tip far above it: the
/// ceiling is therefore `min(finalized, latest - 64) = FINALIZED`, so a
/// finalized-bounded default target is distinguishable from the tip.
const STUB_FINALIZED: u64 = 50;
const STUB_LATEST: u64 = 5_000;

/// A one-request-per-connection JSON-RPC stub: the chain binding, the two
/// ceiling tags with complete headers, empty `eth_getLogs` answers, and a
/// `finalized` refusal when the caller asks for one. Every other method is a
/// `-32601` failure, so nothing the arm does not need can be served silently.
struct StubNode {
    url: String,
    shutdown: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl StubNode {
    fn spawn(refuse_finalized: bool) -> Self {
        Self::spawn_with(refuse_finalized, false)
    }

    fn spawn_empty_factory(refuse_finalized: bool) -> Self {
        Self::spawn_with(refuse_finalized, true)
    }

    fn spawn_for_chain(chain_id: u64, empty_factory: bool) -> Self {
        Self::spawn_with_chain_id(false, empty_factory, chain_id)
    }

    fn spawn_with(refuse_finalized: bool, empty_factory: bool) -> Self {
        Self::spawn_with_chain_id(refuse_finalized, empty_factory, 8453)
    }

    fn spawn_with_chain_id(refuse_finalized: bool, empty_factory: bool, chain_id: u64) -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let shutdown = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = std::sync::Arc::clone(&shutdown);
        listener.set_nonblocking(true).unwrap();
        std::thread::spawn(move || {
            while !flag.load(std::sync::atomic::Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _addr)) => {
                        let _ = answer(&mut stream, refuse_finalized, empty_factory, chain_id);
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self { url, shutdown }
    }
}

impl Drop for StubNode {
    fn drop(&mut self) {
        self.shutdown
            .store(true, std::sync::atomic::Ordering::Release);
    }
}

#[expect(clippy::too_many_lines)]
fn answer(
    stream: &mut std::net::TcpStream,
    refuse_finalized: bool,
    empty_factory: bool,
    chain_id: u64,
) -> std::io::Result<()> {
    use std::io::{Read, Write};
    stream.set_read_timeout(Some(std::time::Duration::from_secs(10)))?;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        let n = stream.read(&mut chunk)?;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let headers = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let content_length = headers
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.trim()
                .eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().ok())?
        })
        .unwrap_or(0);
    while buf.len() < header_end + content_length {
        let n = stream.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let request: serde_json::Value =
        serde_json::from_slice(&buf[header_end..]).unwrap_or(serde_json::Value::Null);
    let id = request["id"].clone();
    let response = match request["method"].as_str().unwrap_or_default() {
        "eth_getLogs" => serde_json::json!({"jsonrpc": "2.0", "id": id, "result": []}),
        "eth_chainId" => {
            serde_json::json!({"jsonrpc": "2.0", "id": id, "result": format!("0x{chain_id:x}")})
        }
        "eth_blockNumber" if empty_factory => serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": format!("0x{:x}", STUB_LATEST),
        }),
        "eth_call" if empty_factory => serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": format!("0x{}", alloy::hex::encode([0u8; 32])),
        }),
        "eth_getBlockByNumber" if empty_factory => {
            let tag = request["params"][0].as_str().unwrap_or_default();
            let number = match tag {
                "latest" => Some(STUB_LATEST),
                "finalized" => Some(STUB_FINALIZED),
                _ => tag
                    .strip_prefix("0x")
                    .and_then(|hex| u64::from_str_radix(hex, 16).ok()),
            };
            match number {
                Some(number) => {
                    serde_json::json!({"jsonrpc": "2.0", "id": id, "result": block(number)})
                }
                None => serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {"code": -32602, "message": "unexpected block id"},
                }),
            }
        }
        "eth_getBlockByNumber" => match request["params"][0].as_str().unwrap_or_default() {
            "latest" => {
                serde_json::json!({"jsonrpc": "2.0", "id": id, "result": block(STUB_LATEST)})
            }
            "finalized" if refuse_finalized => serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {
                    "code": -32602,
                    "message": "invalid params: unknown block tag: finalized",
                },
            }),
            "finalized" => serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": block(STUB_FINALIZED),
            }),
            _ => serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {"code": -32602, "message": "unexpected block id"},
            }),
        },
        _ => serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": -32601, "message": "method not found"},
        }),
    };
    let body = response.to_string();
    let head = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(body.as_bytes())?;
    stream.flush()
}

fn block(number: u64) -> serde_json::Value {
    let word = |fill: u8| format!("0x{}", alloy::hex::encode([fill; 32]));
    // A streaming scan checks parent-hash linkage across subchunks: every
    // non-genesis header chains to the same stub hash its predecessor serves.
    let parent_hash = if number == 0 { word(0x00) } else { word(0xab) };
    serde_json::json!({
        "number": format!("0x{number:x}"),
        "hash": word(0xab),
        "parentHash": parent_hash,
        "sha3Uncles": word(0x11),
        "miner": format!("0x{}", alloy::hex::encode([0xee; 20])),
        "stateRoot": word(0x22),
        "transactionsRoot": word(0x33),
        "receiptsRoot": word(0x44),
        "logsBloom": format!("0x{}", alloy::hex::encode([0x00; 256])),
        "difficulty": "0x0",
        "gasLimit": "0x1c9c380",
        "gasUsed": "0x0",
        "timestamp": format!("0x{:x}", 1_700_000_000u64 + number),
        "extraData": "0x",
        "mixHash": word(0x55),
        "nonce": "0x0000000000000000",
    })
}

/// A database with one ACTIVE configuration-only `uniswap_v3` exchange.
fn seed_active_exchange(db_path: &Path) {
    ensure_supported_registrations(db_path).unwrap();
    let (db, _state) = FixtureDb::open_for_writes(db_path).unwrap();
    let conn = db.lock();
    conn.execute(
        "UPDATE exchanges SET active = 1 \
         WHERE chain_id = 8453 AND name = 'uniswap_v3'",
        [],
    )
    .unwrap();
}

fn run_coordinated_update_against(
    node_url: &str,
    to_block: Option<String>,
) -> degenbot_cli_core::CommandOutcome {
    let dir = TempDir::new().unwrap();
    let db = write_db(dir.path());
    seed_active_exchange(&db);
    let mut map = BTreeMap::new();
    map.insert("DEGENBOT_DEFAULT_CHAIN_ID".to_string(), "8453".to_string());
    map.insert(
        "DEGENBOT_RPC_CHAINID_8453".to_string(),
        node_url.to_string(),
    );
    let e = MapEnv::new(map);
    let ctx = CliContext::new(&e).with_database(db.display().to_string());
    let prompter = NoPrompt::new();
    run(
        &Command::Pool(PoolCommand::Update {
            follow: false,
            to_block,
        }),
        &ctx,
        &prompter,
    )
}

#[test]
fn pool_update_no_longer_reads_the_finalized_tag() {
    // The retired chunk loop bounded its default target by the `finalized`
    // watermark (ADR-111 D2). The coordinated run drives each pool toward a target
    // ceiling and derives completeness from per-pool coverage, so the watermark no
    // longer participates: a node that refuses `finalized` is not a pre-run
    // refusal here, and the arm never reports the finalized-tag classes.
    let node = StubNode::spawn(true);
    let outcome = run_coordinated_update_against(&node.url, None);

    assert!(
        !matches!(
            outcome.error(),
            Some(CliError::FinalizedUnsupported(_) | CliError::FinalizedObservationFailed(_))
        ),
        "the coordinated arm must not depend on the finalized tag: {:?}",
        outcome.error()
    );
    match outcome.error() {
        Some(CliError::PoolCoordinated { chain_id, .. }) => {
            assert_eq!(*chain_id, 8453, "the failure names the chain it advances");
        }
        other => panic!(
            "the stub serves only headers and empty logs, so the run fails on its own census \
             read rather than on the finalized tag: {other:?}"
        ),
    }
}

#[test]
fn pool_update_empty_exchange_with_explicit_ceiling_is_complete_and_exits_zero() {
    // B21-C1: an active exchange whose discovery census finds zero pools has no
    // coverage floor to state, but an explicit one-shot ceiling over a completed
    // scan is complete — not a false INCOMPLETE / failing update.
    let node = StubNode::spawn_empty_factory(false);
    let outcome = run_coordinated_update_against(&node.url, Some("100".to_string()));
    assert_eq!(
        outcome.exit_code,
        ExitCode::Success,
        "{:?}",
        outcome.error()
    );
    let Some(CommandReport::Pool(PoolReport::UpdatedCoordinated { sync, .. })) = outcome.report()
    else {
        panic!("expected UpdatedCoordinated, got {:?}", outcome.report());
    };
    assert_eq!(
        sync.outcome,
        degenbot_cli_core::CoordinatedOutcome::Complete
    );
    assert_eq!(sync.target, Some(100));
    assert_eq!(sync.total, 0);
    assert_eq!(sync.min_synced_through, None);
    assert_eq!(sync.exchanges.len(), 1);
    assert_eq!(
        sync.exchanges[0].stop,
        degenbot_pool_updater::RunStop::Complete
    );
    assert!(
        sync.is_complete(),
        "empty exchange reaches explicit ceiling"
    );
    let lines = outcome.report().unwrap().render_lines();
    assert!(
        lines[0].contains("complete — target 100 reached"),
        "{lines:?}"
    );
    assert!(!lines[0].contains("INCOMPLETE"), "{lines:?}");
}

/// A registry row the deleted backfill mode wrote for one exchange. Only a
/// historical rendering reads it; no run advances under it until an operator
/// clears it.
fn seed_pre_cutover_record(db: &Path, projection_key: &str, cursor: i64) {
    rusqlite::Connection::open(db)
        .unwrap()
        .execute(
            "INSERT INTO updater_run_registry (projection_key, database_identity, run_id, \
             writer_epoch, process_id, mode, lifecycle, stop_reason, cursor, cursor_origin, \
             disposition, record_origin, record_version) \
             VALUES (?1, ?2, 7, 1, 4242, 'backfill', 'stopped', 'target_complete', ?3, \
             'forward', 'clean', 'run_owned', 3)",
            rusqlite::params![projection_key, db.display().to_string(), cursor],
        )
        .unwrap();
}

#[test]
fn pool_reset_opens_on_a_pre_cutover_registry_record() {
    let dir = TempDir::new().unwrap();
    let db = write_db(dir.path());
    seed_active_exchanges(&db, 8453);
    let exchange_id: i64 = rusqlite::Connection::open(&db)
        .unwrap()
        .query_row(
            "SELECT id FROM exchanges WHERE chain_id = 8453 AND name = 'uniswap_v3'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    seed_pre_cutover_record(
        &db,
        &format!("pool-exchange:8453:{exchange_id}"),
        26_544_623,
    );

    let e = bare_env();
    let ctx = CliContext::new(&e).with_database(db.display().to_string());
    let preview = run(
        &Command::Pool(PoolCommand::Reset {
            chain: "8453".to_string(),
            name: "uniswap_v3".to_string(),
            dry_run: true,
        }),
        &ctx,
        &NoPrompt::new(),
    );
    assert_eq!(
        preview.exit_code,
        ExitCode::Success,
        "the preview opens on the garbled state: {:?}",
        preview.error()
    );

    let outcome = run(
        &Command::Pool(PoolCommand::Reset {
            chain: "8453".to_string(),
            name: "uniswap_v3".to_string(),
            dry_run: false,
        }),
        &ctx,
        &NoPrompt::new(),
    );
    assert_eq!(
        outcome.exit_code,
        ExitCode::Success,
        "the disaster door opens on a record it cannot run: {:?}",
        outcome.error()
    );
    match outcome.report() {
        Some(CommandReport::Pool(PoolReport::Reset {
            reinit: Some(reinit),
            ..
        })) => {
            assert_eq!(
                reinit.clear,
                PoolResetClearOutcome::HistoricalCleared { record_version: 4 },
                "the reset acknowledges the dead record in the purge transaction"
            );
        }
        other => panic!("expected a reset report, got {other:?}"),
    }

    let projection = ProjectionId::pool_exchange(&db, 8453, exchange_id).unwrap();
    let guard = ProjectionWriterGuard::acquire(&db, std::slice::from_ref(&projection)).unwrap();
    let mut conn = rusqlite::Connection::open(&db).unwrap();
    RunRegistry::new(&db)
        .unwrap()
        .start(
            &mut conn,
            &guard,
            RunStart {
                mode: Mode::Continuous,
                target_spec: Some("finalized".to_string()),
                family: Some("pool".to_string()),
                pending_action_resolved: false,
                now_ms: 1_000,
            },
        )
        .expect("the disaster door admits the next run");
}

// ---------------------------------------------------------------------------
// pool status
// ---------------------------------------------------------------------------

fn status_exchange(db: &Path, id: i64, chain_id: i64, name: &str, active: bool) {
    let conn = rusqlite::Connection::open(db).unwrap();
    conn.execute_batch(
        "INSERT OR IGNORE INTO erc20_tokens (id, chain, address, name, symbol, decimals) VALUES \
         (1, 8453, '0x0000000000000000000000000000000000000001', 'T0', 'T0', 18), \
         (2, 8453, '0x0000000000000000000000000000000000000002', 'T1', 'T1', 18);",
    )
    .unwrap();
    conn.execute(
        "INSERT INTO exchanges (id, chain_id, name, active, factory) \
         VALUES (?1, ?2, ?3, ?4, '0x1F98431c8aD98523631AE4a59f267346ea31F984')",
        rusqlite::params![id, chain_id, name, active],
    )
    .unwrap();
}

fn status_discovery(db: &Path, exchange_id: i64, from_genesis: bool, scanned: Option<(i64, &str)>) {
    let conn = rusqlite::Connection::open(db).unwrap();
    let hash = format!("0x{}", "11".repeat(32));
    match scanned {
        Some((block, origin)) => conn
            .execute(
                "INSERT INTO exchange_discovery_state \
                 (exchange_id, covered_from_genesis, scanned_block, scanned_hash, scanned_origin) \
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                rusqlite::params![exchange_id, i64::from(from_genesis), block, hash, origin],
            )
            .unwrap(),
        None => conn
            .execute(
                "INSERT INTO exchange_discovery_state \
                 (exchange_id, covered_from_genesis, scanned_block, scanned_hash, scanned_origin) \
                 VALUES (?1, ?2, NULL, NULL, NULL)",
                rusqlite::params![exchange_id, i64::from(from_genesis)],
            )
            .unwrap(),
    };
}

fn status_pool(db: &Path, exchange_id: i64, chain_id: i64, pool_id: i64) -> i64 {
    let conn = rusqlite::Connection::open(db).unwrap();
    let address = format!("0x{:040x}", 0x9000_u64 + u64::try_from(pool_id).unwrap());
    conn.execute(
        "INSERT INTO pools (id, address, chain, kind, token0_id, token1_id, exchange_id) \
         VALUES (?1, ?2, ?3, 'uniswap_v3', 1, 2, ?4)",
        rusqlite::params![pool_id, address, chain_id, exchange_id],
    )
    .unwrap();
    pool_id
}

fn status_cursor(
    db: &Path,
    subject_kind: &str,
    subject_id: i64,
    exchange_id: i64,
    state: &str,
    block: Option<i64>,
) {
    let conn = rusqlite::Connection::open(db).unwrap();
    let hash = format!("0x{}", "22".repeat(32));
    let (snapshot_block, snapshot_hash, synced_block, synced_hash) = match block {
        Some(block) => (Some(block), Some(hash.clone()), Some(block), Some(hash)),
        None => (None, None, None, None),
    };
    conn.execute(
        "INSERT INTO pool_sync_cursors \
         (subject_kind, subject_id, exchange_id, state, snapshot_block, snapshot_hash, \
          synced_through_block, synced_through_hash) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        rusqlite::params![
            subject_kind,
            subject_id,
            exchange_id,
            state,
            snapshot_block,
            snapshot_hash,
            synced_block,
            synced_hash
        ],
    )
    .unwrap();
}

fn pool_status_run(
    db: &Path,
    chain: &str,
    name: Option<&str>,
    json: bool,
) -> degenbot_cli_core::CommandOutcome {
    let e = bare_env();
    let ctx = CliContext::new(&e).with_database(db.display().to_string());
    run(
        &Command::Pool(PoolCommand::Status {
            chain: chain.to_string(),
            name: name.map(str::to_string),
            json,
        }),
        &ctx,
        &NoPrompt::new(),
    )
}

fn pool_status_json(
    db: &Path,
    chain: &str,
    name: Option<&str>,
) -> (degenbot_cli_core::CommandOutcome, serde_json::Value) {
    let outcome = pool_status_run(db, chain, name, true);
    let lines = outcome.report().unwrap().render_lines();
    assert_eq!(lines.len(), 1, "JSON renders one line: {lines:?}");
    let value: serde_json::Value = serde_json::from_str(&lines[0]).unwrap();
    (outcome, value)
}

fn status_run_request() -> RunStart {
    RunStart {
        mode: Mode::Continuous,
        target_spec: Some("latest".to_string()),
        family: Some("pool".to_string()),
        pending_action_resolved: false,
        now_ms: 1_000,
    }
}

fn start_status_run(
    db: &Path,
    chain_id: i64,
    exchange_id: i64,
) -> (degenbot_db::sync::StartedRun, ProjectionWriterGuard) {
    let projection = ProjectionId::pool_exchange(db, chain_id, exchange_id).unwrap();
    let guard = ProjectionWriterGuard::acquire(db, std::slice::from_ref(&projection)).unwrap();
    let mut conn = rusqlite::Connection::open(db).unwrap();
    let started = RunRegistry::new(db)
        .unwrap()
        .start(&mut conn, &guard, status_run_request())
        .unwrap();
    (started, guard)
}

fn stop_status_run(
    db: &Path,
    chain_id: i64,
    exchange_id: i64,
    reason: StopReason,
) -> degenbot_db::sync::StartedRun {
    let (started, guard) = start_status_run(db, chain_id, exchange_id);
    let mut conn = rusqlite::Connection::open(db).unwrap();
    RunRegistry::new(db)
        .unwrap()
        .stop(
            &mut conn,
            &started,
            RunOutcome {
                reason,
                last_error: None,
            },
            2_000,
        )
        .unwrap();
    drop(guard);
    started
}

#[test]
#[expect(clippy::too_many_lines)]
fn pool_status_renders_discovery_liquidity_and_all_discovery_categories() {
    let dir = TempDir::new().unwrap();
    let db = write_db(dir.path());
    let chain = 8453;
    for (id, name) in [
        (1, "dex_scanned"),
        (2, "dex_windowed"),
        (3, "dex_claim"),
        (4, "dex_frontier"),
        (5, "dex_never"),
    ] {
        status_exchange(&db, id, chain, name, true);
    }
    status_discovery(&db, 1, true, Some((100, "genesis")));
    status_discovery(&db, 2, false, Some((200, "windowed")));
    status_discovery(&db, 3, true, None);
    status_discovery(&db, 4, false, None);

    let pool = status_pool(&db, 1, chain, 1);
    status_cursor(&db, "pool", pool, 1, "ready", Some(100));
    status_pool(&db, 1, chain, 2); // cursor-less subject

    let outcome = pool_status_run(&db, "8453", None, false);
    assert_eq!(
        outcome.exit_code,
        ExitCode::Success,
        "{:?}",
        outcome.error()
    );
    let lines = outcome.report().unwrap().render_lines();
    let joined = lines.join("\n");
    assert!(joined.contains("8453 dex_scanned active"), "{joined}");
    assert!(
        joined.contains("discovery:  scanned through 100 (genesis, from genesis: yes)"),
        "{joined}"
    );
    assert!(
        joined.contains("discovery:  scanned through 200 (windowed, from genesis: no)"),
        "{joined}"
    );
    assert!(
        joined
            .contains("discovery:  from genesis: yes; scan frontier unavailable (claim retained)"),
        "{joined}"
    );
    assert!(
        joined.contains("discovery:  from genesis: no; scan frontier unavailable"),
        "{joined}"
    );
    assert!(joined.contains("discovery:  never scanned"), "{joined}");
    // The claim-only exchange says claim retained, never never-scanned.
    let claim_block = lines
        .windows(4)
        .find(|window| window[0].contains("dex_claim"))
        .unwrap();
    assert!(
        claim_block
            .iter()
            .any(|line| line.contains("claim retained")),
        "{claim_block:?}"
    );
    assert!(
        !claim_block
            .iter()
            .any(|line| line.contains("never scanned")),
        "{claim_block:?}"
    );
    assert!(
        joined.contains(
            "liquidity:  1 ready, 0 catching up, 1 pending, 0 snapshotting, 0 resnapshot \
             required, 1 missing cursor, incomplete 1, coverage floor unknown"
        ),
        "{joined}"
    );

    let (json_outcome, value) = pool_status_json(&db, "8453", None);
    assert_eq!(json_outcome.exit_code, ExitCode::Success);
    assert_eq!(value["command"], "pool status");
    assert_eq!(value["chain_id"], chain);
    assert_eq!(value["name"], serde_json::Value::Null);
    assert_eq!(value["disposition"], serde_json::Value::Null);
    let entries = value["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 5);

    let scanned = entries.iter().find(|e| e["exchange_id"] == 1).unwrap();
    assert_eq!(scanned["orphan"], false);
    assert_eq!(scanned["discovery_state"], "scanned");
    assert_eq!(scanned["discovery_state_present"], true);
    assert_eq!(scanned["discovery_from_genesis"], true);
    assert_eq!(scanned["discovery_scanned"], true);
    assert_eq!(scanned["discovery_scanned_block"], 100);
    assert_eq!(scanned["discovery_origin"], "genesis");
    assert_eq!(scanned["total_pools"], 2);
    assert_eq!(scanned["ready_pools"], 1);
    assert_eq!(scanned["pending_pools"], 1);
    assert_eq!(scanned["missing_cursor_pools"], 1);
    assert_eq!(scanned["incomplete_pools"], 1);
    assert_eq!(scanned["liquidity_coverage_floor"], serde_json::Value::Null);
    assert_eq!(scanned["run"], serde_json::Value::Null);
    assert_eq!(scanned["run_health"], "not_applicable");

    let claim = entries.iter().find(|e| e["exchange_id"] == 3).unwrap();
    assert_eq!(claim["discovery_state"], "claim_only");
    assert_eq!(claim["discovery_state_present"], true);
    assert_eq!(claim["discovery_from_genesis"], true);
    assert_eq!(claim["discovery_scanned"], false);
    assert_eq!(claim["discovery_scanned_block"], serde_json::Value::Null);
    assert_eq!(claim["discovery_scanned_hash"], serde_json::Value::Null);
    assert_eq!(claim["discovery_origin"], serde_json::Value::Null);

    let frontier = entries.iter().find(|e| e["exchange_id"] == 4).unwrap();
    assert_eq!(frontier["discovery_state"], "frontier_unavailable");
    assert_eq!(frontier["discovery_from_genesis"], false);

    let never = entries.iter().find(|e| e["exchange_id"] == 5).unwrap();
    assert_eq!(never["discovery_state"], "never_scanned");
    assert_eq!(never["discovery_state_present"], false);

    // --name selects exactly the named exchange and its own projection key join.
    let (filtered_outcome, filtered) = pool_status_json(&db, "8453", Some("dex_windowed"));
    assert_eq!(filtered_outcome.exit_code, ExitCode::Success);
    let filtered_entries = filtered["entries"].as_array().unwrap();
    assert_eq!(filtered_entries.len(), 1);
    assert_eq!(filtered_entries[0]["exchange_id"], 2);
    assert_eq!(
        filtered_entries[0]["projection_key"],
        "pool-exchange:8453:2"
    );
}

#[test]
#[expect(clippy::too_many_lines)]
fn pool_status_renders_no_run_diagnostic_stopped_owned_unknown_head_and_heartbeat() {
    let dir = TempDir::new().unwrap();
    let db = write_db(dir.path());
    let chain = 8453;
    for (id, name) in [
        (10, "dex_none"),
        (11, "dex_diag"),
        (12, "dex_stopped"),
        (13, "dex_starting_unknown"),
        (14, "dex_owned"),
    ] {
        status_exchange(&db, id, chain, name, true);
    }
    // 14 has genuine liquidity lag below the observed head, but run health is
    // still fence/heartbeat based.
    let pool = status_pool(&db, 14, chain, 14);
    status_cursor(&db, "pool", pool, 14, "ready", Some(50));

    // 11: stopped clean then diagnostic.
    let _stopped_diag = stop_status_run(&db, chain, 11, StopReason::TargetComplete);
    let diag_projection = ProjectionId::pool_exchange(&db, chain, 11).unwrap();
    let mut conn = rusqlite::Connection::open(&db).unwrap();
    let record_version: i64 = conn
        .query_row(
            "SELECT record_version FROM updater_run_registry WHERE projection_key = ?1",
            rusqlite::params!["pool-exchange:8453:11"],
            |row| row.get(0),
        )
        .unwrap();
    let preview = PreviewGuard::acquire(&db, std::slice::from_ref(&diag_projection)).unwrap();
    RunRegistry::new(&db)
        .unwrap()
        .record_diagnostic(
            &mut conn,
            &preview,
            DiagnosticWrite {
                projection: diag_projection,
                expected_version: Some(record_version),
                reason: StopReason::FinalizedUnsupported,
                target_spec: "latest".to_string(),
                family: "pool".to_string(),
                last_error: Some("diagnostic".to_string()),
                now_ms: 2_500,
            },
        )
        .unwrap();
    drop(preview);

    // 12: stopped intervention record.
    let _stopped = stop_status_run(&db, chain, 12, StopReason::ResetRequired);

    // 13: active Starting with observed_head NULL and absent heartbeat.
    let (_started_13, guard_13) = start_status_run(&db, chain, 13);
    conn.execute(
        "UPDATE updater_run_registry SET heartbeat_at_ms = NULL \
         WHERE projection_key = 'pool-exchange:8453:13'",
        [],
    )
    .unwrap();

    // 14: active run with a stale inherited cursor and observed head 10000;
    // health stays live while the liquidity floor reports 50.
    let (started_14, guard_14) = start_status_run(&db, chain, 14);
    let live_now = i64::try_from(degenbot_core::time::unix_ms()).unwrap_or(i64::MAX);
    RunRegistry::new(&db)
        .unwrap()
        .record_status(
            &mut conn,
            &started_14,
            StatusUpdate {
                cursor: Some(1),
                observed_head: Some(10_000),
                ..StatusUpdate::default()
            },
            live_now,
        )
        .unwrap();
    RunRegistry::new(&db)
        .unwrap()
        .heartbeat(&mut conn, &started_14, live_now)
        .unwrap();
    drop(conn);

    let outcome = pool_status_run(&db, "8453", None, false);
    assert_eq!(
        outcome.exit_code.code(),
        69,
        "worst disposition is intervention_required"
    );
    let lines = outcome.report().unwrap().render_lines();
    let joined = lines.join("\n");
    // 10: no run.
    assert!(
        joined.contains("run:        none\n  health:     not_applicable"),
        "{joined}"
    );
    // 11: diagnostic-only.
    assert!(
        joined.contains("run:        none (diagnostic record)"),
        "{joined}"
    );
    // 12: stopped row with owner ids.
    assert!(
        joined.contains("run:        stopped (reset_required, intervention_required) [run "),
        "{joined}"
    );
    // 13: owned Starting with unknown observed head and unknown heartbeat; the
    // missing heartbeat makes the held fence stale.
    let starting_block = lines
        .windows(5)
        .find(|window| window[0].contains("dex_starting_unknown"))
        .unwrap();
    let starting_run = starting_block
        .iter()
        .find(|line| line.contains("run:        starting"))
        .unwrap();
    assert!(starting_run.contains("health stale"), "{starting_run}");
    assert!(
        starting_run.contains("observed head unknown"),
        "{starting_run}"
    );
    assert!(
        starting_run.contains("heartbeat age unknown"),
        "{starting_run}"
    );
    assert!(starting_run.contains("fence held"), "{starting_run}");
    // 14: owned live row and explicit observed head/heartbeat age; liquidity lag
    // is in liquidity only.
    let owned_block = lines
        .windows(7)
        .find(|window| window[0].contains("dex_owned"))
        .unwrap();
    let owned_run = owned_block
        .iter()
        .find(|line| line.contains("run:        starting"))
        .unwrap();
    assert!(owned_run.contains("health unknown"), "{owned_run}");
    assert!(owned_run.contains("run "), "{owned_run}");
    assert!(owned_run.contains("epoch "), "{owned_run}");
    assert!(owned_run.contains("pid "), "{owned_run}");
    assert!(owned_run.contains("observed head 10000"), "{owned_run}");
    assert!(owned_run.contains("heartbeat age "), "{owned_run}");
    assert!(
        owned_block
            .iter()
            .any(|line| line.contains("coverage floor 50")),
        "{owned_block:?}"
    );
    assert!(
        !owned_run.contains("lagging"),
        "liquidity lag must not become run_health: {owned_run}"
    );

    let (json_outcome, value) = pool_status_json(&db, "8453", None);
    assert_eq!(json_outcome.exit_code.code(), 69);
    assert_eq!(value["disposition"], "intervention_required");
    let entries = value["entries"].as_array().unwrap();
    let no_run = entries.iter().find(|e| e["exchange_id"] == 10).unwrap();
    assert_eq!(no_run["run"], serde_json::Value::Null);
    assert_eq!(no_run["run_health"], "not_applicable");
    assert_eq!(no_run["run_id"], serde_json::Value::Null);
    let diagnostic = entries.iter().find(|e| e["exchange_id"] == 11).unwrap();
    assert_eq!(diagnostic["run"]["record_origin"], "diagnostic");
    assert_eq!(diagnostic["run"]["run_id"], serde_json::Value::Null);
    assert_eq!(diagnostic["run_health"], "not_applicable");
    let stopped = entries.iter().find(|e| e["exchange_id"] == 12).unwrap();
    assert_eq!(stopped["run"]["lifecycle"], "stopped");
    assert_eq!(stopped["run"]["stop_reason"], "reset_required");
    assert_eq!(stopped["run"]["disposition"], "intervention_required");
    assert_eq!(stopped["run_disposition"], "intervention_required");
    assert_eq!(stopped["supervisor_disposition"], "intervention_required");
    let starting = entries.iter().find(|e| e["exchange_id"] == 13).unwrap();
    assert_eq!(starting["run"]["lifecycle"], "starting");
    assert_eq!(starting["run"]["observed_head"], serde_json::Value::Null);
    assert_eq!(starting["run"]["heartbeat_at_ms"], serde_json::Value::Null);
    assert_eq!(starting["run_observed_head"], serde_json::Value::Null);
    assert_eq!(starting["heartbeat_age_ms"], serde_json::Value::Null);
    assert_eq!(starting["run_health"], "stale");
    assert_eq!(starting["fence_state"], "held");
    assert!(starting["run_id"].is_number());
    assert!(starting["writer_epoch"].is_number());
    assert!(starting["process_id"].is_number());
    assert_eq!(starting["record_origin"], "run_owned");
    assert!(starting["fence_device"].is_number());
    assert!(starting["fence_inode"].is_number());
    assert!(starting["record_version"].is_number());
    let owned = entries.iter().find(|e| e["exchange_id"] == 14).unwrap();
    assert_eq!(owned["run_health"], "unknown");
    assert_eq!(owned["run_observed_head"], 10_000);
    assert_eq!(owned["liquidity_coverage_floor"], 50);
    assert_eq!(owned["ready_pools"], 1);
    assert_eq!(owned["supervisor_disposition"], "clean");
    assert!(owned["heartbeat_age_ms"].is_number());

    drop(guard_13);
    drop(guard_14);
}

#[test]
#[expect(clippy::assert_is_empty, clippy::too_many_lines)]
fn pool_status_fence_states_render_compromised_and_stale_and_orphan_entries_exit_worst() {
    let dir = TempDir::new().unwrap();
    let db = write_db(dir.path());
    let chain = 8453;
    for (id, name) in [
        (15, "dex_missing_fence"),
        (16, "dex_free_fence"),
        (17, "dex_replaced_fence"),
        (20, "dex_orphan"),
    ] {
        status_exchange(&db, id, chain, name, true);
    }
    let (_started_15, guard_15) = start_status_run(&db, chain, 15);
    drop(guard_15);
    std::fs::remove_file(
        ProjectionId::pool_exchange(&db, chain, 15)
            .unwrap()
            .lock_path(),
    )
    .unwrap();

    let (_started_16, guard_16) = start_status_run(&db, chain, 16);
    drop(guard_16);

    let (_started_17, guard_17) = start_status_run(&db, chain, 17);
    let fence_17 = ProjectionId::pool_exchange(&db, chain, 17)
        .unwrap()
        .lock_path();
    let held = std::fs::File::open(&fence_17).unwrap();
    std::fs::remove_file(&fence_17).unwrap();
    std::fs::write(&fence_17, b"").unwrap();
    drop(held);
    drop(guard_17);

    let _stopped_orphan = stop_status_run(&db, chain, 20, StopReason::ResetRequired);
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute("DELETE FROM exchanges WHERE id = 20", [])
        .unwrap();

    let outcome = pool_status_run(&db, "8453", None, false);
    assert_eq!(
        outcome.exit_code.code(),
        69,
        "orphan intervention disposition drives exit"
    );
    let lines = outcome.report().unwrap().render_lines();
    let joined = lines.join("\n");
    assert!(
        joined.contains("health:     compromised (fence missing)"),
        "{joined}"
    );
    assert!(
        joined.contains("health:     stale (fence free)"),
        "{joined}"
    );
    assert!(
        joined.contains("health:     compromised (fence replaced)"),
        "{joined}"
    );
    assert!(
        joined.contains("run:        stopped (reset_required, intervention_required)"),
        "{joined}"
    );
    assert!(
        joined
            .contains("8453 pool-exchange:20 [orphan] exchange configuration missing (orphan run)"),
        "{joined}"
    );
    assert!(
        joined.contains("discovery:  unavailable (exchange configuration missing (orphan run))"),
        "{joined}"
    );
    assert!(
        joined.contains("liquidity:  unavailable (exchange configuration missing (orphan run))"),
        "{joined}"
    );

    let (json_outcome, value) = pool_status_json(&db, "8453", None);
    assert_eq!(json_outcome.exit_code.code(), 69);
    assert_eq!(value["disposition"], "intervention_required");
    let entries = value["entries"].as_array().unwrap();
    let missing = entries.iter().find(|e| e["exchange_id"] == 15).unwrap();
    assert_eq!(missing["run_health"], "compromised");
    assert_eq!(missing["fence_state"], "missing");
    let free = entries.iter().find(|e| e["exchange_id"] == 16).unwrap();
    assert_eq!(free["run_health"], "stale");
    assert_eq!(free["fence_state"], "free");
    let replaced = entries.iter().find(|e| e["exchange_id"] == 17).unwrap();
    assert_eq!(replaced["run_health"], "compromised");
    assert_eq!(replaced["fence_state"], "free");
    let orphan = entries.iter().find(|e| e["exchange_id"] == 20).unwrap();
    assert_eq!(orphan["orphan"], true);
    assert_eq!(orphan["projection_key"], "pool-exchange:8453:20");
    assert_eq!(orphan["chain_id"], 8453);
    assert_eq!(orphan["exchange_id"], 20);
    assert_eq!(orphan["name"], serde_json::Value::Null);
    assert_eq!(orphan["active"], serde_json::Value::Null);
    assert_eq!(orphan["discovery_state"], serde_json::Value::Null);
    assert_eq!(orphan["discovery_state_present"], serde_json::Value::Null);
    assert_eq!(orphan["total_pools"], serde_json::Value::Null);
    assert_eq!(orphan["liquidity_coverage_floor"], serde_json::Value::Null);
    assert_eq!(orphan["run"]["disposition"], "intervention_required");
    assert_eq!(orphan["run_disposition"], "intervention_required");
    assert_eq!(orphan["run_health"], "not_applicable");
    assert_eq!(orphan["supervisor_disposition"], "intervention_required");

    // Orphans are chain-visible but excluded by a configured-name filter.
    let (filtered_outcome, filtered) = pool_status_json(&db, "8453", Some("dex_orphan"));
    assert_eq!(filtered_outcome.exit_code, ExitCode::Success);
    assert!(filtered["entries"].as_array().unwrap().is_empty());
}

#[test]
fn pool_status_renders_legacy_adoption_states_labels_and_json_fields() {
    let dir = TempDir::new().unwrap();
    let db = write_db(dir.path());
    let chain = 8453;
    for (id, name) in [
        (1, "dex_invalidated"),
        (2, "dex_adoption"),
        (3, "uniswap_v4"),
    ] {
        status_exchange(&db, id, chain, name, true);
    }
    let h = format!("0x{}", "33".repeat(32));
    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute(
            "INSERT INTO exchange_discovery_state \
             (exchange_id, covered_from_genesis, scanned_block, scanned_hash, scanned_origin, \
              legacy_adopted_block, legacy_adopted_hash, legacy_adopted_source, \
              legacy_baseline_verification, legacy_baseline_invalidated) \
             VALUES (1, 0, 200, ?1, 'windowed', 100, ?1, 'legacy_backup', 'mismatch', 1), \
                    (3, 0, 9000, ?1, 'windowed', 6000, ?1, 'v25_staging', 'verified', 0)",
            rusqlite::params![h],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO legacy_exchange_sync_evidence \
             (exchange_id, captured_at_ms, source, resolution_state) \
             VALUES (2, 1, 'v25_staging', 'unresolved')",
            [],
        )
        .unwrap();
    }

    let outcome = pool_status_run(&db, "8453", None, false);
    assert_eq!(
        outcome.exit_code,
        ExitCode::Success,
        "{:?}",
        outcome.error()
    );
    let lines = outcome.report().unwrap().render_lines();
    let joined = lines.join("\n");
    assert!(
        joined.contains(
            "discovery:  legacy_baseline_invalidated (legacy baseline at block 100 invalidated; run degenbot pool adopt-legacy --resnapshot-unresolved)"
        ),
        "{joined}"
    );
    assert!(
        joined.contains(
            "discovery:  legacy_adoption_required (legacy evidence staged; run degenbot pool adopt-legacy or --resnapshot-unresolved)"
        ),
        "{joined}"
    );
    assert!(
        joined.contains(
            "discovery:  legacy baseline at block 6000; scanned through 9000 (windowed, from genesis: no)"
        ),
        "{joined}"
    );

    let (json_outcome, value) = pool_status_json(&db, "8453", None);
    assert_eq!(json_outcome.exit_code, ExitCode::Success);
    let entries = value["entries"].as_array().unwrap();
    let invalidated = entries.iter().find(|e| e["exchange_id"] == 1).unwrap();
    assert_eq!(
        invalidated["discovery_state"],
        "legacy_baseline_invalidated"
    );
    assert_eq!(invalidated["legacy_baseline_block"], 100);
    assert_eq!(invalidated["legacy_baseline_source"], "legacy_backup");
    assert_eq!(invalidated["legacy_baseline_verification"], "mismatch");
    assert_eq!(invalidated["legacy_baseline_invalidated"], true);
    assert_eq!(invalidated["legacy_adoption_required"], false);
    assert_eq!(invalidated["resolved_by_resnapshot"], false);
    assert_eq!(invalidated["baseline_covered"], false);
    assert_eq!(invalidated["discovery_from_genesis"], false);
    assert_eq!(invalidated["discovery_scanned"], true);

    let staged = entries.iter().find(|e| e["exchange_id"] == 2).unwrap();
    assert_eq!(staged["discovery_state"], "legacy_adoption_required");
    assert_eq!(staged["legacy_baseline_block"], serde_json::Value::Null);
    assert_eq!(staged["legacy_baseline_hash"], serde_json::Value::Null);
    assert_eq!(staged["legacy_baseline_source"], serde_json::Value::Null);
    assert_eq!(
        staged["legacy_baseline_verification"],
        serde_json::Value::Null
    );
    assert_eq!(staged["legacy_adoption_required"], true);
    assert_eq!(staged["baseline_covered"], false);

    let baseline = entries.iter().find(|e| e["exchange_id"] == 3).unwrap();
    assert_eq!(baseline["discovery_state"], "baseline_scanned");
    assert_eq!(baseline["legacy_baseline_block"], 6000);
    assert_eq!(baseline["legacy_baseline_source"], "v25_staging");
    assert_eq!(baseline["legacy_baseline_verification"], "verified");
    assert_eq!(baseline["legacy_baseline_invalidated"], false);
    assert_eq!(baseline["legacy_adoption_required"], false);
    assert_eq!(baseline["resolved_by_resnapshot"], false);
    assert_eq!(baseline["baseline_covered"], true);
    assert_eq!(baseline["discovery_from_genesis"], false);
}
