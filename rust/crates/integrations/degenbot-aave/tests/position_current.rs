//! The strategy-facing current-state Aave position read (ADR-112 D7
//! activation): a following, live market admits, no healthy updater refuses
//! typed before any row is read, and the current read never silently
//! downgrades to the observe read beside it.

#![expect(clippy::expect_used, clippy::panic)]

use std::future::Ready;
use std::path::PathBuf;

use alloy::primitives::Address;
use degenbot_aave::AavePositionObserver;
use degenbot_core::session_positions::{
    Freshness, PositionIdentity, PositionObserver, PositionRefusal,
};
use degenbot_db::fixture::FixtureDb;
use degenbot_db::read_session::{
    CursorPeek, FinalityFacts, Observation, ObservationError, ObservationFacts, ObservationProvider,
};
use degenbot_db::{
    Lifecycle, Mode, ProjectionId, ProjectionWriterGuard, RunRegistry, RunStart, StatusUpdate,
};
use rusqlite::params;

const CHAIN_ID: u64 = 1;
const MARKET: i64 = 1;
const APPLIED_AT: i64 = 21_000_000;

fn pool() -> Address {
    Address::from([0x7bu8; 20])
}

fn account() -> Address {
    Address::from([0x8bu8; 20])
}

fn identity() -> PositionIdentity {
    PositionIdentity::new(CHAIN_ID, pool(), account())
}

struct FixedChain {
    facts: ObservationFacts,
}

impl ObservationProvider for FixedChain {
    type Observe<'a> = Ready<Result<ObservationFacts, ObservationError>>;
    type Finalize<'a> = Ready<Result<FinalityFacts, ObservationError>>;

    fn observe(&self) -> Self::Observe<'_> {
        std::future::ready(Ok(self.facts))
    }

    fn finalize(&self, _peek: CursorPeek) -> Self::Finalize<'_> {
        std::future::ready(Err(ObservationError::Provider {
            fault: "the fixed chain resolves no cursor hash".to_string(),
        }))
    }
}

fn now_ms() -> i64 {
    i64::try_from(degenbot_core::time::unix_ms()).unwrap_or(i64::MAX)
}

fn observation(head: i64) -> Observation {
    degenbot_core::runtime::get_runtime()
        .block_on(Observation::acquire(&FixedChain {
            facts: ObservationFacts {
                observed_at_ms: now_ms(),
                chain_head: head,
                finalized: None,
            },
        }))
        .expect("the fixed chain answers")
}

fn open_write_db(name: &str) -> (FixtureDb, PathBuf) {
    let path = std::env::temp_dir().join(format!(
        "degenbot-aave-position-current-{name}-{}.db",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    let (db, _state) = FixtureDb::open_for_writes(&path).expect("open a fresh Aave DB");
    (db, path)
}

fn seed_market(db: &FixtureDb) {
    let conn = db.lock();
    conn.execute(
        "INSERT INTO aave_v3_markets (id, chain_id, name, active, last_update_block) \
         VALUES (1, 1, 'Aave Ethereum Market', 1, ?1)",
        params![APPLIED_AT],
    )
    .expect("seed the market");
    conn.execute(
        "INSERT INTO aave_v3_contracts (id, market_id, name, address, revision) \
         VALUES (1, 1, 'POOL', ?1, 1)",
        params![pool().to_checksum(None)],
    )
    .expect("seed the pool contract");
    conn.execute(
        "INSERT INTO erc20_tokens (id, chain, address) \
         VALUES (1, 1, '0x0000000000000000000000000000000000000001')",
        [],
    )
    .expect("seed the underlying token");
    conn.execute(
        "INSERT INTO aave_v3_assets \
         (id, market_id, underlying_asset_id, a_token_id, a_token_revision, \
          v_token_id, v_token_revision, liquidity_index, liquidity_rate, \
          borrow_index, borrow_rate) \
         VALUES (1, 1, 1, 1, 1, 1, 1, '1000000000000000000000000000', '0', \
                 '1000000000000000000000000000', '0')",
        [],
    )
    .expect("seed the asset");
    conn.execute(
        "INSERT INTO aave_v3_asset_configs (id, asset_id, ltv, liquidation_threshold, \
             liquidation_bonus, borrowing_enabled, stable_borrowing_enabled, \
             flash_loan_enabled, isolation_mode, borrowable_in_isolation) \
         VALUES (1, 1, 8000, 8500, 10500, 1, 1, 1, 0, 0)",
        [],
    )
    .expect("seed the asset config");
    conn.execute(
        "INSERT INTO aave_v3_users (id, market_id, address, e_mode, gho_discount, \
             isolation_mode_debt) VALUES (1, 1, ?1, 0, 0, '0')",
        params![account().to_checksum(None)],
    )
    .expect("seed the user");
    conn.execute(
        "INSERT INTO aave_v3_collateral_positions (id, user_id, asset_id, balance) \
         VALUES (1, 1, 1, '1000000000000000000000')",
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
         VALUES (1, 1, 1, '100000000000000000000')",
        [],
    )
    .expect("seed the debt position");
}

/// The continuous updater the current read must observe: one fenced run over
/// the market scope, recorded at the live clock so its heartbeat is fresh.
struct Writer {
    _guard: ProjectionWriterGuard,
    fixture: FixtureDb,
    registry: RunRegistry,
    run: degenbot_db::StartedRun,
}

impl Writer {
    fn following(path: &std::path::Path, cursor: i64) -> Self {
        let scope = ProjectionId::aave_market(path, MARKET).expect("a market scope");
        let guard = ProjectionWriterGuard::acquire(path, std::slice::from_ref(&scope))
            .expect("the fence is free");
        let (fixture, _state) =
            FixtureDb::open_for_writes(path).expect("open the fixture's write handle");
        let registry = RunRegistry::new(path).expect("open the run registry");
        let run = {
            let mut conn = fixture.lock();
            registry
                .start(
                    &mut conn,
                    &guard,
                    RunStart {
                        mode: Mode::Continuous,
                        target_spec: None,
                        family: None,
                        pending_action_resolved: false,
                        now_ms: now_ms(),
                    },
                )
                .expect("start the run")
        };
        let mut writer = Self {
            _guard: guard,
            fixture,
            registry,
            run,
        };
        writer.record(Lifecycle::Following, cursor);
        writer
    }

    fn record(&mut self, lifecycle: Lifecycle, cursor: i64) {
        let mut conn = self.fixture.lock();
        self.registry
            .record_status(
                &mut conn,
                &self.run,
                StatusUpdate {
                    lifecycle: Some(lifecycle),
                    cursor: Some(cursor),
                    observed_head: Some(cursor),
                    ..StatusUpdate::default()
                },
                now_ms(),
            )
            .expect("record the status");
    }
}

#[test]
fn a_current_position_read_admits_a_following_live_market() {
    let (db, path) = open_write_db("admits");
    seed_market(&db);
    let _writer = Writer::following(&path, APPLIED_AT);
    let observer = AavePositionObserver::new(db.into_handle());

    // The policy admits the read; the analysis is what refuses, because the
    // seeded market carries no oracle price for its assets. Reaching the
    // analysis is exactly what "following + live admits a current read" means.
    let refusal = observer
        .read_position_current(&identity(), &Freshness::Any, observation(APPLIED_AT + 1))
        .expect_err("the market carries no oracle price for its assets");
    assert!(
        matches!(
            &refusal,
            PositionRefusal::UnreadablePosition { identity: refused, reason }
                if refused == &identity() && reason.contains("no oracle price for")
        ),
        "the policy admits and the analysis refuses, got {refusal:?}"
    );
}

#[test]
fn a_current_position_read_refuses_typed_without_a_healthy_updater() {
    let (db, _path) = open_write_db("refuses");
    seed_market(&db);
    let observer = AavePositionObserver::new(db.into_handle());

    let refused =
        observer.read_position_current(&identity(), &Freshness::Any, observation(APPLIED_AT + 1));
    let refusal = refused.expect_err("no run record refuses a current read");
    match &refusal {
        PositionRefusal::TransientRead { reason, .. } => {
            assert!(
                reason.contains("no run record exists"),
                "the refusal carries the policy's own verdict verbatim: {reason}"
            );
        }
        other => panic!("the current read refuses typed, got {other:?}"),
    }
    assert!(
        refusal.is_retryable(),
        "restoring the continuous updater is what makes the retry answer"
    );
}

#[test]
fn a_current_position_read_never_downgrades_to_the_observe_read() {
    let (db, path) = open_write_db("no-downgrade");
    seed_market(&db);
    let observer = AavePositionObserver::new(db.into_handle());

    let observe_answer = observer.read_position(&identity(), &Freshness::Any);
    assert!(
        matches!(
            &observe_answer,
            Err(PositionRefusal::UnreadablePosition { reason, .. })
                if reason.contains("no oracle price for")
        ),
        "the observe read beside it reaches the analysis: the refusal below is the policy's, not the rows', got {observe_answer:?}"
    );

    let refused =
        observer.read_position_current(&identity(), &Freshness::Any, observation(APPLIED_AT + 1));
    assert!(
        refused.is_err(),
        "the current read refuses rather than serving the same rows under a weaker policy"
    );

    // A SIGKilled writer's free fence is stale immediately: the same rows stay
    // refused even with a fresh heartbeat on the record.
    let writer = Writer::following(&path, APPLIED_AT);
    let Writer {
        _guard: guard,
        fixture: _,
        registry: _,
        run: _,
    } = writer;
    drop(guard);
    let refused =
        observer.read_position_current(&identity(), &Freshness::Any, observation(APPLIED_AT + 1));
    assert!(
        refused.is_err(),
        "a free fence under an active run refuses the current read immediately"
    );
}
