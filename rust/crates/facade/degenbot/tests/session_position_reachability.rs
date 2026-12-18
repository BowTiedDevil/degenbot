//! A pure-Rust consumer installs the Aave position reader on a session and
//! reads a position — through the umbrella crate alone.
//!
//! Every name below is reached as `degenbot::…`, so this is also the reach
//! proof for the re-exports: remove `AavePositionObserver` or the position types
//! from the umbrella and this stops compiling, which is the point of pinning the
//! consumer path rather than the crate-internal one.
//!
//! It is also the pure-Rust consumer's own wiring site, and the reason the
//! umbrella has no install of its own: it has no Aave updater, so it has no
//! database handle and no session to bind against. A consumer that runs the
//! updater composes its session and installs its reader in the two lines below,
//! at its own composition point — the same two lines the Python-driven bot's
//! boot performs. See `docs/architecture/session-object-registry.md`, *Who
//! installs it, and where*.
//!
//! The fixture is in-memory, which is also the maintenance-participation
//! contract's in-memory arm: an exploratory position read joins no maintenance
//! fence and keeps its stale-refusal behavior, while the current read fails
//! closed on the untracked handle — no run record or projection fence exists to
//! admit it against.
//!
//! What both doors report for a funded account is the analysis's own refusal:
//! the fixture market stores no oracle price, and an unpriced leg refuses rather
//! than pricing the asset at 1. The refusal is the contract, not a gap.

#![expect(
    clippy::expect_used,
    clippy::panic,
    clippy::panic_in_result_fn,
    reason = "test assertions fail loudly"
)]

use std::collections::HashMap;
use std::future::{ready, Ready};
use std::sync::Arc;

use alloy::primitives::{Address, U256};
use degenbot::{
    aave::{
        AaveCurrentPositionObserver, AavePositionObserver, AavePriceSource, PriceSourceRefusal,
    },
    Freshness, PositionObserver, PositionRefusal, SessionObjectRegistry,
};
use degenbot_db::fixture::FixtureDb;
use degenbot_db::read_session::{
    CursorPeek, FinalityFacts, ObservationError, ObservationFacts, ObservationProvider,
};

const CHAIN_ID: u64 = 1;
const APPLIED_AT: u64 = 21_000_000;

fn market() -> Address {
    Address::from([0x7bu8; 20])
}

fn account() -> Address {
    Address::from([0x8bu8; 20])
}

/// The consumer's whole wiring: a session, a database handle, one install, and a
/// read whose freshness requirement the caller states. The read reaches the
/// analysis and stops there: the seeded market carries no oracle price, so the
/// account's ratio stays absent.
#[test]
fn a_consumer_installs_the_reader_and_reads_a_typed_unpriced_refusal() {
    let (db, _state) = FixtureDb::open_in_memory_for_writes().expect("open an Aave DB");
    seed_position(&db);
    let db = db.into_handle();

    let session = SessionObjectRegistry::new(CHAIN_ID);
    let identity = session.position_identity(market(), account());

    // Before the install the session has no reader, and says so rather than
    // answering with a position nobody read.
    assert!(!session.has_position_observer());
    assert_eq!(
        session
            .read_position(&identity, &Freshness::Any)
            .expect_err("no reader yet"),
        PositionRefusal::NoPositionOwner
    );

    assert!(
        session
            .install_position_observer(Arc::new(AavePositionObserver::new(Arc::clone(&db))))
            .is_ok(),
        "the first position observer installed wins"
    );

    let refusal = session
        .read_position(
            &identity,
            &Freshness::AtMost {
                max_age: 10,
                head: APPLIED_AT,
            },
        )
        .expect_err("an unpriced position has no ratio to report");
    assert!(
        matches!(
            &refusal,
            PositionRefusal::UnreadablePosition { identity: refused, reason }
                if refused == &identity && reason.contains("no oracle price for")
        ),
        "an unpriced position refuses as unreadable, naming the missing price, got {refusal:?}"
    );
    assert!(
        !refusal.is_retryable(),
        "a missing oracle price is not a transient fault"
    );

    // The same read under a requirement the market cannot satisfy is refused as
    // stale, from the consumer's side, with the block it actually observed.
    assert_eq!(
        session
            .read_position(
                &identity,
                &Freshness::AtOrAfter {
                    block: APPLIED_AT + 1
                }
            )
            .expect_err("the market is behind the requirement"),
        PositionRefusal::StaleObservation {
            identity,
            observed_block: Some(APPLIED_AT),
            required: Freshness::AtOrAfter {
                block: APPLIED_AT + 1
            },
        }
    );
}

/// The consumer seam's in-memory arms of the maintenance-participation
/// contract: the exploratory read joins no fence on a handle with no file
/// identity and refuses at the analysis (no oracle price), and the
/// `RequireCurrent` read fails closed instead of admitting against a run record
/// that cannot exist in memory.
#[test]
fn an_in_memory_consumer_refuses_the_unpriced_exploratory_and_current_doors() {
    let (db, _state) = FixtureDb::open_in_memory_for_writes().expect("open an Aave DB");
    seed_position(&db);
    let db = db.into_handle();
    assert!(
        db.main_database_file().is_none(),
        "the consumer fixture is in-memory: no file identity to fence or join"
    );

    let session = SessionObjectRegistry::new(CHAIN_ID);
    let identity = session.position_identity(market(), account());

    let unpriced = AavePositionObserver::new(Arc::clone(&db))
        .read_position(&identity, &Freshness::Any)
        .expect_err("the in-memory exploratory read reaches the unpriced analysis");
    assert!(
        matches!(
            &unpriced,
            PositionRefusal::UnreadablePosition { reason, .. }
                if reason.contains("no oracle price for")
        ),
        "the exploratory read refuses for want of a price, got {unpriced:?}"
    );

    let refused = AaveCurrentPositionObserver::with_price_source(
        Arc::clone(&db),
        StubProvider,
        Arc::new(NeverPricing),
    )
    .read_position(&identity, &Freshness::Any)
    .expect_err("an in-memory handle admits no current read");
    assert!(
        matches!(
            &refused,
            PositionRefusal::UnreadablePosition { reason, .. }
                if reason.contains("in-memory handle")
        ),
        "the current read fails closed on the untracked handle, got {refused:?}"
    );
    assert!(
        !refused.is_retryable(),
        "no retry can give an in-memory handle a run record"
    );
}

/// The one head observation the current door acquires. Evidence is minted from
/// these facts by `degenbot_db`, so the test describes the chain but fabricates
/// nothing: the finalized arm never runs, because the in-memory current read
/// refuses at admission.
struct StubProvider;

impl ObservationProvider for StubProvider {
    type Observe<'a> = Ready<Result<ObservationFacts, ObservationError>>;
    type Finalize<'a> = Ready<Result<FinalityFacts, ObservationError>>;

    fn observe(&self) -> Self::Observe<'_> {
        ready(Ok(ObservationFacts {
            observed_at_ms: i64::try_from(APPLIED_AT).expect("the fixture block fits an i64"),
            chain_head: i64::try_from(APPLIED_AT).expect("the fixture block fits an i64"),
            finalized: None,
        }))
    }

    fn finalize(&self, _peek: CursorPeek) -> Self::Finalize<'_> {
        ready(Err(ObservationError::Provider {
            fault: "the in-memory current read refuses before any finalized proof".to_string(),
        }))
    }
}

/// The price source a decision-facing observer now always holds. This read
/// refuses at admission — an in-memory handle carries no run record or fence to
/// admit it against — so no price is ever asked for. A call here would mean
/// pricing was reached on a handle that cannot be admitted, and it says so
/// rather than answering a price nothing priced.
struct NeverPricing;

impl AavePriceSource for NeverPricing {
    fn prices(
        &self,
        _oracle_address: &str,
        _assets: &[String],
        _block: u64,
    ) -> Result<HashMap<String, U256>, PriceSourceRefusal> {
        panic!(
            "an_in_memory_consumer_refuses_the_unpriced_exploratory_and_current_doors reached its \
             price source: the in-memory current read must refuse at admission, before pricing"
        );
    }
}

/// One market, one supplied-and-borrowed account, applied at `APPLIED_AT`.
/// Written through the handle the database crate exposes, so the consumer path
/// needs no dependency of its own beyond the umbrella. The user's collateral
/// config row enables the seeded asset: absence is a refusal, not an implicit
/// "enabled", so the market must state it to reach the unpriced analysis.
fn seed_position(db: &FixtureDb) {
    let user = account().to_checksum(None);
    let conn = db.lock();
    conn.execute_batch(&format!(
        "INSERT INTO aave_v3_markets (id, chain_id, name, active, last_update_block) \
         VALUES (1, 1, 'Aave Ethereum Market', 1, {APPLIED_AT}); \
         INSERT INTO erc20_tokens (id, chain, address) \
         VALUES (1, 1, '0x0000000000000000000000000000000000000001'); \
         INSERT INTO aave_v3_assets \
         (id, market_id, underlying_asset_id, a_token_id, a_token_revision, \
          v_token_id, v_token_revision, liquidity_index, liquidity_rate, \
          borrow_index, borrow_rate) \
         VALUES (1, 1, 1, 1, 1, 1, 1, '1000000000000000000000000000', '0', \
                 '1000000000000000000000000000', '0'); \
         INSERT INTO aave_v3_asset_configs (id, asset_id, ltv, liquidation_threshold, \
              liquidation_bonus, borrowing_enabled, stable_borrowing_enabled, \
              flash_loan_enabled, isolation_mode, borrowable_in_isolation) \
         VALUES (1, 1, 8000, 8500, 10500, 1, 1, 1, 0, 0); \
         INSERT INTO aave_v3_users (id, market_id, address, e_mode, gho_discount, \
              isolation_mode_debt) VALUES (1, 1, '{user}', 0, 0, '0'); \
         INSERT INTO aave_v3_collateral_positions (id, user_id, asset_id, balance) \
         VALUES (1, 1, 1, '1000000000000000000000'); \
         INSERT INTO aave_v3_debt_positions (id, user_id, asset_id, balance) \
         VALUES (1, 1, 1, '1000000000000000000000'); \
         INSERT INTO aave_v3_user_collateral_configs (id, user_id, asset_id, enabled) \
         VALUES (1, 1, 1, 1);"
    ))
    .expect("seed the Aave market and position rows");
    conn.execute(
        "INSERT INTO aave_v3_contracts (id, market_id, name, address, revision) \
         VALUES (1, 1, 'POOL', ?1, 1)",
        [market().to_checksum(None)],
    )
    .expect("seed the pool contract");
}
