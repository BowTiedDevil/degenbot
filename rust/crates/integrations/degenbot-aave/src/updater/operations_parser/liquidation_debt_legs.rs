//! The captured liquidation receipts whose debt legs pin how a liquidation
//! group's scaled balance is sized.
//!
//! A group is one `(user, debt vToken)` liquidated by one transaction's
//! `LiquidationCall`s. Aave's `_burnScaled` reports each leg as a `Burn`,
//! except when that leg's accrued interest exceeds the amount it repays — then
//! the leg's report is a `Mint` (`value < balance_increase`) whose net effect is
//! a burn. The group's debt reduction is the sum of each leg's own
//! `debtToCover`, floor-divided at the debt-burn rounding row; it is never one
//! leg's word repeated per movement, and never the summed word divided once.
//!
//! Two committed captures state that:
//!
//! - block `26_560_564` (`liquidation_interest_exceeds_debt_mint_26560564`):
//!   three legs on one vUSDT position, the first of them an interest-exceeds
//!   `Mint`. The chain moves `13_163_904_167` scaled units (`scaledBalanceOf`
//!   `3_080_803_613_272` at the parent → `3_067_639_709_105` after the block);
//!   the legs carry `13_030_988_298` + `1_689_227_397` + `1_826_760_019`
//!   underlying USDT.
//! - block `26_458_346` (`liquidation_collateral_ownership_26458346`): two legs
//!   on one vDAI position, the first an interest-exceeds `Mint`. The chain moves
//!   `101_522_750_368_605_304_873` scaled units; the legs carry
//!   `130_102_820_872_626_335_474` + `505_719_807_089_094` DAI.

#![expect(clippy::expect_used)]

use super::receipt_repro::{bound_evidence, load_capture, seeded_market};
use super::*;
use crate::updater::projection::{DeltaEffect, ProjectionView};
use crate::updater::run::seed::ChunkSeed;
use crate::updater::transaction_processor::{MarketIdentity, OperationReducer};
use alloy::primitives::I256;
use std::collections::HashMap;
use std::str::FromStr;

fn signed(value: i128) -> I256 {
    I256::try_from(value).expect("the captured deltas fit i128")
}

/// One capture's liquidated position: the fixture pair, its owner, and the debt
/// vToken whose scaled balance the block moves.
struct CapturedDebtLegs {
    fixture: &'static str,
    trace: &'static str,
    user: &'static str,
    v_token: &'static str,
}

/// The block-26_560_564 capture: three legs on one vUSDT position.
const INTEREST_EXCEEDS_USDT: CapturedDebtLegs = CapturedDebtLegs {
    fixture: concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../../tests/fixtures/aave_receipts/liquidation_interest_exceeds_debt_mint_26560564.json"
    ),
    trace: concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../../tests/fixtures/aave_receipts/liquidation_trace_interest_exceeds_debt_mint_26560564.json"
    ),
    user: "0x337132aE95a795CaF32a28DDda9A66646B6ee01B",
    v_token: "0x6df1C1E379bC5a00a7b4C6E67A203333772f45A8",
};

/// The block-26_458_346 capture: two legs on one vDAI position.
const INTEREST_EXCEEDS_DAI: CapturedDebtLegs = CapturedDebtLegs {
    fixture: concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../../tests/fixtures/aave_receipts/liquidation_collateral_ownership_26458346.json"
    ),
    trace: concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../../tests/fixtures/aave_receipts/liquidation_trace_26458346.json"
    ),
    user: "0x21ebC7C1635410eE52397d3a281404E4664fbDcc",
    v_token: "0xcf8D0c70c850859266f5C338b38F9D663181C314",
};

/// Reduce one captured transaction through the production parse + dispatch and
/// return every scaled-balance delta it states for the captured position.
fn stated_debt_deltas(capture: &CapturedDebtLegs) -> Vec<I256> {
    let (_document, market, logs) = load_capture(capture.fixture);
    let db = seeded_market(&market);
    let conn = db.lock();
    let mut substrate =
        ChunkSeed::for_tests_users(&conn, 1, market.chain_id, &captured_users(&logs))
            .into_substrate();
    let evidence = bound_evidence(capture.fixture, capture.trace);
    let discounts = HashMap::new();
    let mut view = ProjectionView::new();
    let identity = MarketIdentity {
        market_id: 1,
        chain_id: market.chain_id,
        pool_address: market.pool,
        gho_token_address: Some(market.gho_token),
        gho_vtoken_address: Some(market.gho_vtoken),
    };
    let tx = *evidence.tx();
    let mut reducer = OperationReducer::new(identity, tx, &discounts, &mut substrate, &mut view);
    let reduction = reducer
        .reduce_transaction(&evidence, &[])
        .expect("the captured block must reduce (the chunk aborts otherwise)");
    let user = Address::from_str(capture.user).expect("the captured user address");
    let v_token = Address::from_str(capture.v_token).expect("the captured vToken address");
    let debt_position = debt_position_id(&conn, &user, &v_token);
    let mut stated = Vec::new();
    for delta in &reduction.deltas {
        if let DeltaEffect::ScaledBalance {
            subject,
            balance_delta,
            ..
        } = delta.effect()
        {
            if subject.position == degenbot_db::ScaledTokenPosition::Debt
                && subject.position_id == debt_position
            {
                stated.push(*balance_delta);
            }
        }
    }
    stated
}

/// The position row the captured user's debt vToken resolves to.
fn debt_position_id(conn: &rusqlite::Connection, user: &Address, v_token: &Address) -> i64 {
    conn.query_row(
        "SELECT p.id FROM aave_v3_debt_positions p \
         JOIN aave_v3_users u ON u.id = p.user_id \
         JOIN aave_v3_assets a ON a.id = p.asset_id \
         JOIN erc20_tokens t ON t.id = a.v_token_id \
         WHERE u.address = ?1 AND t.address = ?2",
        rusqlite::params![user.to_checksum(None), v_token.to_checksum(None)],
        |row| row.get(0),
    )
    .expect("the captured position exists")
}

/// Every address a captured receipt names in a log topic: the chunk seed interns
/// each as a position identity, because the reduction's position lookups read
/// decoded events rather than the log slice handed to the seed.
fn captured_users(logs: &[Log]) -> Vec<Address> {
    let mut users: Vec<Address> = logs
        .iter()
        .flat_map(|log| log.topics().iter().skip(1).copied())
        .map(Address::from_word)
        .collect();
    users.sort_unstable();
    users.dedup();
    users
}

fn total(stated: &[I256]) -> I256 {
    stated.iter().copied().fold(I256::ZERO, |acc, d| acc + d)
}

/// Block `26_560_564`: one delta per leg, each sized by that leg's own
/// `debtToCover`. The interest-exceeds `Mint` is the FIRST leg's report, so it
/// neither adds a fourth movement nor carries a sibling leg's word — the two
/// defects this capture caught (one leg's word repeated per movement over-burns
/// the scaled balance by `17_936_403_973`).
#[test]
fn the_three_leg_liquidation_states_one_debt_delta_per_leg() {
    let stated = stated_debt_deltas(&INTEREST_EXCEEDS_USDT);
    assert_eq!(
        stated,
        vec![
            signed(-10_366_769_380),
            signed(-1_343_860_531),
            signed(-1_453_274_256)
        ],
        "one delta per LiquidationCall leg, each sized by that leg's own debtToCover",
    );
    assert_eq!(
        total(&stated),
        signed(-13_163_904_167),
        "the apply must state the chain's scaled-balance movement",
    );
}

/// Block `26_458_346`: the same pairing on a two-leg group. The interest-exceeds
/// `Mint` at log 69 is leg 78's report and the `Burn` at log 85 is leg 96's, so
/// each carries its own `LiquidationCall`'s `debtToCover` — never leg 78's word
/// twice.
#[test]
fn the_two_leg_liquidation_states_one_debt_delta_per_leg() {
    let stated = stated_debt_deltas(&INTEREST_EXCEEDS_DAI);
    assert_eq!(
        stated,
        vec![
            signed(-101_522_355_743_294_205_785),
            signed(-394_625_311_099_088)
        ],
        "one delta per LiquidationCall leg",
    );
    assert_eq!(
        total(&stated),
        signed(-101_522_750_368_605_304_873),
        "the apply must state the chain's scaled-balance movement",
    );
}
