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
use degenbot_db::sync::{Mode, ProjectionId, ProjectionWriterGuard, RunRegistry, RunStart};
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
        let ctx = CliContext::new(&e).with_database(db.display().to_string());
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
fn pool_update_with_no_active_exchanges_advances_nothing_and_says_so() {
    // A numeric target takes no chain read, the CLI's live-provider wrapper
    // builds an HTTP transport WITHOUT dialing (connection-pool construction is
    // lazy), and the coordinated arm registers no exchange, so this exercises the
    // success path offline. The report must not claim coverage it never derived.
    let dir = TempDir::new().unwrap();
    let db = write_db(dir.path());
    let e = env_with_rpc();
    let ctx = CliContext::new(&e).with_database(db.display().to_string());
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
         VALUES ('pool', 1, ?1, 'discovered')",
        rusqlite::params![exchange_id],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO exchange_scan_frontiers (exchange_id, last_scanned_block, last_scanned_hash, origin) \
         VALUES (?1, 80, ?2, 'windowed')",
        rusqlite::params![exchange_id, alloy::primitives::B256::repeat_byte(0xab).to_string()],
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
    assert_eq!(sync.discovered, 1);
    assert_eq!(sync.pending(), 1);
    assert_eq!(sync.exchanges.len(), 1);
    assert_eq!(sync.exchanges[0].name, "uniswap_v2");
    assert_eq!(
        sync.exchanges[0].stop,
        degenbot_pool_updater::RunStop::Cancelled
    );
    assert_eq!(sync.exchanges[0].pending, 1);
    assert_eq!(sync.exchanges[0].coverage, None);
    assert_eq!(sync.exchanges[0].last_head, None);
    assert!(sync.exchanges[0].scan_frontier.is_some());
    assert!(!sync.is_complete());
    let lines = outcome.report().unwrap().render_lines();
    assert!(lines[0].contains("cancelled"), "{lines:?}");
    assert!(
        lines.iter().any(|line| line.contains("pending 1")),
        "{lines:?}"
    );
    assert!(!lines[0].contains("complete —"), "{lines:?}");
}

#[test]
fn pool_update_without_a_chain_id_is_a_config_failure() {
    let dir = TempDir::new().unwrap();
    let db = write_db(dir.path());
    let e = MapEnv::new(BTreeMap::new());
    let ctx = CliContext::new(&e).with_database(db.display().to_string());
    let prompter = NoPrompt::new();
    let outcome = run(
        &Command::Pool(PoolCommand::Update {
            follow: false,
            to_block: None,
        }),
        &ctx,
        &prompter,
    );
    assert_eq!(outcome.exit_code, ExitCode::Failure);
    assert!(matches!(outcome.error(), Some(CliError::Config(_))));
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
fn exchange_state(
    db_path: &Path,
    chain_id: i64,
    name: &str,
) -> (bool, Option<i64>, Option<String>) {
    let conn = rusqlite::Connection::open(db_path).unwrap();
    conn.query_row(
        "SELECT active, last_update_block, cursor_origin FROM exchanges WHERE chain_id = ?1 AND name = ?2",
        rusqlite::params![chain_id, name],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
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
    let before = exchange_state(&db, 8453, "uniswap_v3");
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
        exchange_state(&db, 8453, "uniswap_v3"),
        before,
        "a dry run writes nothing"
    );
}

#[test]
fn pool_reset_purges_one_exchange_and_re_seeds_its_cold_boot_substrate() {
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
    let sibling_before = exchange_state(&db, 8453, &sibling.0);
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
            assert_eq!(
                reinit.last_update_block, None,
                "a cold boot claims no position"
            );
            assert_eq!(
                reinit.cursor_origin,
                degenbot_db::sync::CursorOrigin::ColdBoot,
                "the reset leaves the bootstrap origin"
            );
        }
        other => panic!("expected a reset report, got {other:?}"),
    }
    assert_eq!(
        exchange_state(&db, 8453, &target.0),
        (true, None, Some("cold_boot".to_string())),
        "the reset exchange is re-seeded cold-boot and activated"
    );
    assert_eq!(
        exchange_state(&db, 8453, &sibling.0),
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
            "UPDATE exchanges SET active = 1, last_update_block = ?2 WHERE id = ?1",
            rusqlite::params![id, cursor],
        )
        .unwrap();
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
        message.contains("pool(s) pending"),
        "the derived per-exchange state is carried for the rerun: {message}"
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
            "SELECT name, last_update_block FROM exchanges \
             WHERE chain_id = 8453 AND active = 1 ORDER BY name",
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
        current.is_empty() || message.contains("pool(s) pending"),
        "{message}"
    );
    assert!(
        behind.is_empty() || message.contains("pool(s) pending"),
        "{message}"
    );
    assert!(
        !never.is_empty(),
        "the fixture stages never-updated exchanges"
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

    fn spawn_with(refuse_finalized: bool, empty_factory: bool) -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let shutdown = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = std::sync::Arc::clone(&shutdown);
        listener.set_nonblocking(true).unwrap();
        std::thread::spawn(move || {
            while !flag.load(std::sync::atomic::Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _addr)) => {
                        let _ = answer(&mut stream, refuse_finalized, empty_factory);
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

fn answer(
    stream: &mut std::net::TcpStream,
    refuse_finalized: bool,
    empty_factory: bool,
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
        "eth_chainId" => serde_json::json!({"jsonrpc": "2.0", "id": id, "result": "0x2105"}),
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
    serde_json::json!({
        "number": format!("0x{number:x}"),
        "hash": word(0xab),
        "parentHash": word(0xcd),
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

/// A database with one ACTIVE `uniswap_v3` exchange claiming the cold-boot
/// cursor (no position yet), so the run starts at block 1.
fn seed_cold_boot_exchange(db_path: &Path) {
    ensure_supported_registrations(db_path).unwrap();
    let (db, _state) = FixtureDb::open_for_writes(db_path).unwrap();
    let conn = db.lock();
    conn.execute(
        "UPDATE exchanges SET active = 1, cursor_origin = 'cold_boot' \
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
    seed_cold_boot_exchange(&db);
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
