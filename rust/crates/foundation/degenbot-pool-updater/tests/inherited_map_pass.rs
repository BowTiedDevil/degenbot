//! The first-run pass over inherited data (ADR-111 D13/D14, Q16/Q18).
//!
//! Three contracts are pinned without a chain read, because each is the DECISION
//! the pass rests on rather than the comparison itself:
//!
//! - the pass is due exactly once (its mark is what retires it),
//! - an empty inherited map owes no pass at all,
//! - a difference over inherited rows is suspect state whose typed route is the
//!   reset door — never a rewrite of the old rows.
#![expect(clippy::unwrap_used, clippy::panic)]

use alloy::primitives::{Address, U128};
use degenbot_db::fixture::FixtureDb;
use degenbot_db::pool_updater::PoolUpdaterDb;
use degenbot_pool_updater::{
    inherited_map_present, inherited_pass_due, LiquidityDivergence, PoolMapDivergence, ResetDoor,
    RunError,
};
use rusqlite::params;
use tempfile::TempDir;

const CHAIN: i64 = 1;

/// The re-run rule (Q16): one pass, retired by its mark — a second run pays it
/// again only while the first never earned one.
#[test]
fn the_inherited_pass_is_due_exactly_until_its_mark_exists() {
    assert!(
        inherited_pass_due(false, 21_000_000, true),
        "an inherited map with no trust mark owes the pass"
    );
    assert!(
        !inherited_pass_due(true, 21_000_000, true),
        "a recorded trust mark retires the pass: a second run must not re-do it"
    );
    assert!(
        !inherited_pass_due(false, 0, true),
        "a cold boot inherits nothing, so it owes no inherited-map pass"
    );
    assert!(
        !inherited_pass_due(false, 21_000_000, false),
        "an empty committed map has nothing to compare, so nothing is recorded"
    );
}

#[test]
fn map_presence_reads_the_committed_pool_rows() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("inherited.db");
    {
        let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let exchange = fixture
            .upsert_exchange(CHAIN, "uniswap_v3", Address::repeat_byte(0xf1), None)
            .unwrap();
        let conn = fixture.lock();
        conn.execute(
            "UPDATE exchanges SET active = 1, last_update_block = 99, cursor_origin = 'forward' \
             WHERE id = ?1",
            params![exchange.id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO erc20_tokens (id, chain, address, name, symbol, decimals) \
             VALUES (1, ?1, ?2, 'T0', 'T0', 18), (2, ?1, ?3, 'T1', 'T1', 18)",
            params![
                CHAIN,
                Address::repeat_byte(0x01).to_checksum(None),
                Address::repeat_byte(0x02).to_checksum(None)
            ],
        )
        .unwrap();
        drop(conn);
        drop(fixture);
    }
    {
        let (db, _state) = PoolUpdaterDb::open(&path).unwrap();
        assert!(
            !inherited_map_present(&db, CHAIN).unwrap(),
            "a cursor alone inherits no map: the pass would compare nothing"
        );
    }
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute(
            "INSERT INTO pools (id, address, chain, kind, token0_id, token1_id, exchange_id) \
             VALUES (1, ?1, ?2, 'uniswap_v3', 1, 2, 1)",
            params![Address::repeat_byte(0xaa).to_checksum(None), CHAIN],
        )
        .unwrap();
    }
    let (db, _state) = PoolUpdaterDb::open(&path).unwrap();
    assert!(
        inherited_map_present(&db, CHAIN).unwrap(),
        "a committed pool IS an inherited map to read back"
    );
    assert!(!inherited_map_present(&db, CHAIN + 1).unwrap());
}

/// The failure posture (Q17/Q18): the exact differences travel typed, and the
/// only route the error states is the reset door — a person decides.
#[test]
fn a_suspect_inherited_map_routes_to_the_reset_door() {
    let divergences = vec![PoolMapDivergence {
        pool: "0x1cD938dF5700D97B393dd9ad3bd5fF2Dd7fA8E13".to_string(),
        divergences: vec![
            LiquidityDivergence::TickGross {
                tick: -120,
                expected: U128::from(5),
                actual: U128::from(6),
            },
            LiquidityDivergence::TickPresence {
                tick: 120,
                stored: true,
                observed: false,
            },
        ],
    }];
    let error = RunError::InheritedMapSuspect {
        block_number: 21_000_000,
        divergences: divergences.clone(),
        reset: ResetDoor::Pool {
            chain_id: CHAIN,
            exchange_ids: vec![1, 2],
        },
    };
    assert!(
        !matches!(error, RunError::Verification { .. }),
        "inherited suspect state is its own typed arm, not the per-commit refusal"
    );
    let rendered = error.to_string();
    assert!(rendered.contains("inherited map suspect"), "{rendered}");
    assert!(
        rendered.contains("21000000"),
        "the inherited tip: {rendered}"
    );
    assert!(
        rendered.contains("exchanges [1, 2]"),
        "the door's scope: {rendered}"
    );
    assert!(
        rendered.contains("one exchange at a time"),
        "the pool door is per exchange, never every exchange: {rendered}"
    );
    match error {
        RunError::InheritedMapSuspect {
            divergences: carried,
            ..
        } => assert_eq!(carried, divergences, "the exact differences survive typed"),
        other => panic!("expected InheritedMapSuspect, got {other:?}"),
    }
}
