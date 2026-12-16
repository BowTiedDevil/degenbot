//! Parity gate (`docs/architecture/parity-gate.md`) for the READ-ONLY
//! candidate-pool discovery surface (`degenbot-db::discovery_read`).
//!
//! Opens the frozen Rust-owned `fixtures/parity.db` (chain 8453: one
//! `uniswap_v3` pool registered under the `aerodrome_v3` exchange + one
//! Uniswap V4 managed pool under the `uniswap_v4` manager) and asserts the
//! discovery rows carry every column the Python `build_paths.py` ->
//! `PoolBuilder` construction path reads: the base `pools` fields, the
//! token0/token1 `erc20_tokens` join (address + decimals), the owning
//! `exchanges` row (name / active / factory / deployer — the v24
//! configuration-only shape), and the per-family fee / tick-spacing /
//! Aerodrome `stable` / V4 `PoolManager` detail.
//!
//! The frozen-cut variant is exercised through `HeldRead` — the discipline
//! `build_paths.py` relies on for a frozen startup DB cut.

#![cfg(feature = "sql-ledger")]
#![expect(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // parity/integration test harness
use std::future::Future;
use std::path::PathBuf;
use std::task::{Context, Poll, Waker};

use degenbot_db::fixture::FixtureDb;
use degenbot_db::read_session::{
    CursorPeek, FinalityFacts, Observation, ObservationError, ObservationFacts, ObservationProvider,
};
use degenbot_db::{DiscoveryPoolRow, HeldRead, SchemaState};
const FIXTURE_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures");
const CHAIN_ID: i64 = 8453;

fn fixture_db_path() -> PathBuf {
    PathBuf::from(FIXTURE_DIR).join("parity.db")
}

/// A writable copy of the parity fixture: a held read takes the database's
/// shared maintenance participation, which creates a lock file beside the file,
/// so the frozen fixture itself is never opened.
fn fixture_copy() -> PathBuf {
    let copy = std::env::temp_dir().join(format!(
        "degenbot-discovery-parity-{}.db",
        std::process::id()
    ));
    std::fs::copy(fixture_db_path(), &copy).expect("copy the parity fixture");
    copy
}

/// The head facts this harness reports. The discovery read is an `Observe`
/// read, so the evidence names the fixture's chain head and nothing else.
struct FixtureHead;

impl ObservationProvider for FixtureHead {
    type Observe<'a> = std::future::Ready<Result<ObservationFacts, ObservationError>>;
    type Finalize<'a> = std::future::Ready<Result<FinalityFacts, ObservationError>>;

    fn observe(&self) -> Self::Observe<'_> {
        std::future::ready(Ok(ObservationFacts {
            observed_at_ms: 0,
            chain_head: 12_345_000,
            finalized: None,
        }))
    }

    fn finalize(&self, _peek: CursorPeek) -> Self::Finalize<'_> {
        std::future::ready(Err(ObservationError::Provider {
            fault: "this harness reads no finalized cursor".into(),
        }))
    }
}

/// The evidence the held read is judged against, minted through the same
/// validation a production provider's facts go through.
fn observation() -> Observation {
    let mut future = std::pin::pin!(Observation::acquire(&FixtureHead));
    let mut context = Context::from_waker(Waker::noop());
    match future.as_mut().poll(&mut context) {
        Poll::Ready(Ok(observation)) => observation,
        Poll::Ready(Err(error)) => panic!("the fixture head mints no evidence: {error}"),
        Poll::Pending => panic!("a ready-provider observation resolves on its first poll"),
    }
}

fn open_db() -> FixtureDb {
    let (db, state) = FixtureDb::open(&fixture_db_path())
        .unwrap_or_else(|e| panic!("open {}: {e}", fixture_db_path().display()));
    assert!(matches!(state, SchemaState::RustOwned { .. }));
    db
}

#[test]
fn fetch_discovery_rows_yields_v3_and_v4_for_chain() {
    let db = open_db();
    let rows = db.fetch_discovery_rows(CHAIN_ID).unwrap();
    assert_eq!(rows.len(), 2, "fixture has one V3 + one V4 pool");
    assert!(
        matches!(rows[0], DiscoveryPoolRow::V3(_)),
        "first row is the uniswap_v3 pool"
    );
    assert!(
        matches!(rows[1], DiscoveryPoolRow::V4(_)),
        "second row is the uniswap_v4 managed pool"
    );
}

#[test]
fn discovery_row_v3_carries_every_build_paths_column() {
    let db = open_db();
    let rows = db.fetch_discovery_rows(CHAIN_ID).unwrap();
    let DiscoveryPoolRow::V3(v3) = &rows[0] else {
        panic!("expected V3 row, got {:?}", rows[0]);
    };

    // base `pools` row
    assert_eq!(v3.pool.id, 1);
    assert_eq!(v3.pool.chain, CHAIN_ID);
    assert_eq!(v3.pool.kind, "uniswap_v3");
    assert_eq!(
        v3.pool.address.to_checksum(None),
        "0x7b8c1d2E3f4a5b6c7d8E9f0A1b2C3D4E5f6a7b8c"
    );
    // token0/token1 join (address + decimals)
    assert_eq!(v3.token0.symbol.as_deref(), Some("TKA"));
    assert_eq!(v3.token0.decimals, Some(18));
    assert_eq!(v3.token1.symbol.as_deref(), Some("TKB"));
    assert_eq!(v3.token1.decimals, Some(18));
    assert_eq!(v3.pool.token0_id, v3.token0.id);
    assert_eq!(v3.pool.token1_id, v3.token1.id);
    // exchanges row — the V3 pool's exchange is `aerodrome_v3`
    assert_eq!(v3.exchange.name, "aerodrome_v3");
    assert_eq!(v3.exchange.chain_id, CHAIN_ID);
    assert!(v3.exchange.active);
    assert_eq!(v3.exchange.id, v3.pool.exchange_id);
    assert_eq!(
        v3.exchange.factory.to_checksum(None),
        "0x1AE92F98d07afFD821725Cd463C223c1E8C5A6d2"
    );
    assert_eq!(v3.pool.exchange_id, v3.exchange.id);
    // V3 subclass detail — fees, tick spacing, liquidity marker
    assert_eq!(
        (v3.fee_token0, v3.fee_token1, v3.fee_denominator),
        (3, 3, 1000)
    );
    assert_eq!(v3.tick_spacing, 60);
    assert_eq!(v3.liquidity_update_block, Some(12_345_000));
    assert_eq!(v3.liquidity_update_log_index, Some(42));
}

#[test]
fn discovery_row_v4_carries_every_build_paths_column() {
    let db = open_db();
    let rows = db.fetch_discovery_rows(CHAIN_ID).unwrap();
    let DiscoveryPoolRow::V4(v4) = &rows[1] else {
        panic!("expected V4 row, got {:?}", rows[1]);
    };

    // managed_pools + uniswap_v4_pools detail
    assert_eq!(v4.managed_pool_id, 1);
    assert_eq!(
        format!("{:#x}", v4.pool_hash),
        "0x96d4b53a38337a5733179751781178a2613306063c511b78cd02684739288c0a"
    );
    assert_eq!(
        v4.hooks.to_checksum(None),
        "0x0000000000000000000000000000000000000000"
    );
    assert_eq!(
        (v4.fee_currency0, v4.fee_currency1, v4.fee_denominator),
        (0, 0, 1_000_000)
    );
    assert_eq!(v4.tick_spacing, 60);
    assert_eq!(v4.liquidity_update_block, Some(12_340_000));
    assert_eq!(v4.liquidity_update_log_index, Some(7));
    // currency0/currency1 token join
    assert_eq!(v4.token0.id, 1);
    assert_eq!(v4.token0.decimals, Some(18));
    assert_eq!(v4.token1.id, 3);
    assert_eq!(v4.token1.decimals, Some(6));
    assert_eq!(v4.token1.symbol.as_deref(), Some("USDC"));
    // pool_managers row (address + state_view) and its exchange
    assert_eq!(
        v4.manager.address.to_checksum(None),
        "0x498581fF718922c3f8e6A244956aF099B2652b2b"
    );
    assert_eq!(v4.manager.chain, CHAIN_ID);
    assert_eq!(
        v4.manager.state_view.unwrap().to_checksum(None),
        "0x0000000000000000000000000000000000000001"
    );
    assert_eq!(v4.exchange.name, "uniswap_v4");
    assert_eq!(
        v4.exchange.factory.to_checksum(None),
        "0x000000000004444c5DC75Cb358380D8E63429569"
    );
    assert_eq!(v4.manager.exchange_id, v4.exchange.id);
    assert_eq!(v4.exchange.name, "uniswap_v4");
    assert_eq!(v4.exchange.chain_id, CHAIN_ID);
}

#[test]
fn discovery_rows_for_unknown_chain_are_empty() {
    let db = open_db();
    let rows = db.fetch_discovery_rows(999_999).unwrap();
    assert!(rows.is_empty(), "unknown chain must discover nothing");
}

/// The v24 behavioral probe: the configuration-only fixture rows decode through
/// both the per-call discovery read and the held frozen cut with identical
/// exchange identity and no progress fields on the exchange row.
#[test]
fn held_read_discovery_matches_the_per_call_read() {
    let database = fixture_copy();
    let direct = open_db().fetch_discovery_rows(CHAIN_ID).unwrap();
    let (held, state) = HeldRead::open(&database).expect("open the held read");
    assert!(matches!(state, SchemaState::RustOwned { .. }));
    let input = held
        .pool_construction_input(CHAIN_ID, &[], observation())
        .expect("held-cut discovery read");
    assert_eq!(
        input.discovery(),
        direct.as_slice(),
        "the held cut's discovery set must match the direct FixtureDb read"
    );
    held.close().expect("the sole owner releases the cut");
    std::fs::remove_file(&database).expect("the temp copy is removable");
}
