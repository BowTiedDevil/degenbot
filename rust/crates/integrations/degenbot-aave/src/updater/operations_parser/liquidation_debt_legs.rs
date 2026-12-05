//! The captured liquidation receipts whose debt legs pin how a liquidation
//! group's scaled balance is sized.
//!
//! A group is one `(user, debt vToken)` liquidated by one transaction's
//! `LiquidationCall`s. Aave's `_burnScaled` reports each leg as a `Burn`,
//! except when that leg's accrued interest exceeds the amount it repays — then
//! the leg's report is a `Mint` (`value < balance_increase`) whose net effect is
//! a burn. The GHO vToken reports that shape the same way, so one rule counts a
//! GHO group's movements: a `Burn`, or the net-burn `Mint`.
//!
//! The group's debt reduction is the sum of each leg's own `debtToCover`,
//! floor-divided at the debt-burn rounding row; it is never one leg's word
//! repeated per movement, and never the summed word divided once. A movement
//! event's own fields do not state that word: `_burnScaled` divides first and
//! emits `value` as a `ray_mul` of the scaled amount, so the event's fields can
//! sit one scaled unit below the leg's own `debtToCover`.
//!
//! Four committed captures state that:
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
//! - block `26_560_690` (`liquidation_gho_mixed_mint_burn_26560690`): two legs on
//!   one variableDebtEthGHO position, the first an interest-exceeds `Mint` and
//!   the second a `Burn`. The chain moves `13_550_545_927_967_448_958_144`
//!   scaled units (`scaledBalanceOf` `15_670_157_347_169_194_058_033` at the
//!   parent → `2_119_611_419_201_745_099_889` after the block); the legs carry
//!   `787_487_513_271_626_078_346` + `15_636_434_570_380_000_000_000` GHO. The
//!   same transaction carries a burn-only GHO group (one leg, one `Burn`).
//! - block `26_559_985` (`liquidation_gho_interest_exceeds_mint_26559985`): one
//!   leg on one variableDebtEthGHO position, reported as an interest-exceeds
//!   `Mint` alone. The chain moves `440_292_757_641_183_662_579` scaled units.

#![expect(clippy::expect_used)]

use super::receipt_repro::{bound_evidence, load_capture, seeded_market};
use super::*;
use crate::updater::projection::{DeltaEffect, ProjectionView};
use crate::updater::run::seed::ChunkSeed;
use crate::updater::transaction_processor::{MarketIdentity, OperationReducer};
use alloy::primitives::{I256, U256};
use std::collections::HashMap;
use std::str::FromStr;

fn signed(value: i128) -> I256 {
    I256::try_from(value).expect("the captured deltas fit i128")
}

/// One capture's liquidated position: the fixture pair, its owner, the debt
/// vToken whose scaled balance the block moves, and the chain's own
/// `scaledBalanceOf` for that position at the capture's parent block.
struct CapturedDebtLegs {
    fixture: &'static str,
    trace: &'static str,
    user: &'static str,
    v_token: &'static str,
    /// The position's inherited scaled balance (decimal). The GHO debt-burn arm
    /// tests a leg's request against the position's balance before it, so a
    /// GHO capture states the balance the block found.
    inherited: Option<&'static str>,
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
    inherited: None,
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
    inherited: None,
};

/// The block-26_560_690 capture: two legs on one variableDebtEthGHO position,
/// the first reported as an interest-exceeds `Mint` and the second as a `Burn`.
const GHO_MIXED: CapturedDebtLegs = CapturedDebtLegs {
    fixture: concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../../tests/fixtures/aave_receipts/liquidation_gho_mixed_mint_burn_26560690.json"
    ),
    trace: concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../../tests/fixtures/aave_receipts/liquidation_trace_gho_mixed_mint_burn_26560690.json"
    ),
    user: "0xd15b9e76bf85fa61699199568125ff0145e9d8af",
    v_token: "0x786dBff3f1292ae8F92ea68Cf93c30b34B1ed04B",
    inherited: Some("15670157347169194058033"),
};

/// The same capture's burn-only GHO group: one leg reporting a `Burn`.
const GHO_BURN_ONLY: CapturedDebtLegs = CapturedDebtLegs {
    fixture: GHO_MIXED.fixture,
    trace: GHO_MIXED.trace,
    user: "0x626c6bf2db6126de495e4c918bedf5d52211c676",
    v_token: "0x786dBff3f1292ae8F92ea68Cf93c30b34B1ed04B",
    inherited: Some("8041721673076183947057"),
};

/// The block-26_559_985 capture: one leg on one variableDebtEthGHO position
/// whose accrued interest exceeds its repay, so its only report is a `Mint`.
const GHO_MINT_ONLY: CapturedDebtLegs = CapturedDebtLegs {
    fixture: concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../../tests/fixtures/aave_receipts/liquidation_gho_interest_exceeds_mint_26559985.json"
    ),
    trace: concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../../tests/fixtures/aave_receipts/liquidation_trace_gho_interest_exceeds_mint_26559985.json"
    ),
    user: "0x80c460d68e32f76245ed48a3cb8d2f41923c8105",
    v_token: "0x786dBff3f1292ae8F92ea68Cf93c30b34B1ed04B",
    inherited: Some("114703009350794139629025"),
};

/// Reduce one captured transaction through the production parse + dispatch and
/// return every scaled-balance delta it states for the captured position.
fn stated_debt_deltas(capture: &CapturedDebtLegs) -> Vec<I256> {
    let (_document, market, logs) = load_capture(capture.fixture);
    let db = seeded_market(&market);
    let conn = db.lock();
    let users = captured_users(&logs);
    // Interning creates the position rows; the substrate the reduction reads is
    // built after the inherited balance is written.
    ChunkSeed::for_tests_users(&conn, 1, market.chain_id, &users);
    if let Some(inherited) = capture.inherited {
        let user = Address::from_str(capture.user).expect("the captured user address");
        let v_token = Address::from_str(capture.v_token).expect("the captured vToken address");
        conn.execute(
            "UPDATE aave_v3_debt_positions SET balance = ?1 WHERE id = ?2",
            rusqlite::params![
                U256::from_str(inherited)
                    .expect("the captured parent balance")
                    .to_string(),
                debt_position_id(&conn, &user, &v_token)
            ],
        )
        .expect("the seeded position takes the chain's inherited balance");
    }
    let mut substrate =
        ChunkSeed::for_tests_users(&conn, 1, market.chain_id, &users).into_substrate();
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

/// Assert the row the captured deltas leave behind: the position's inherited
/// scaled balance reduced by every stated delta is the chain's own
/// `scaledBalanceOf` after the block.
fn assert_post_block_row(capture: &CapturedDebtLegs, post: &str, stated: &[I256]) {
    let inherited = U256::from_str(
        capture
            .inherited
            .expect("a captured post row states its inherited balance"),
    )
    .expect("the captured parent balance");
    let movement = U256::try_from(-total(stated)).expect("the captured block reduces the position");
    assert_eq!(
        inherited - movement,
        U256::from_str(post).expect("the captured post balance"),
        "the apply must land the chain's own scaledBalanceOf after the block",
    );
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

/// Block `26_560_690`: two GHO legs on one position — an interest-exceeds
/// `Mint` then a `Burn`. Each report is its own leg's, so the apply states two
/// deltas, each sized by its own `debtToCover` at the GHO debt-burn rounding
/// row: sizing the mint's leg from the event's own fields loses the final
/// scaled unit, and counting the burn against the mint leg's word repeats one
/// leg while dropping the other.
#[test]
fn the_mixed_gho_mint_and_burn_group_states_one_debt_delta_per_leg() {
    let stated = stated_debt_deltas(&GHO_MIXED);
    assert_eq!(
        stated,
        vec![
            signed(-649_716_046_017_403_238_782),
            signed(-12_900_829_881_950_045_719_362)
        ],
        "one delta per LiquidationCall leg",
    );
    assert_eq!(
        total(&stated),
        signed(-13_550_545_927_967_448_958_144),
        "the apply must state the chain's scaled-balance movement",
    );
    assert_post_block_row(&GHO_MIXED, "2119611419201745099889", &stated);
}

/// The same block's burn-only GHO group: the leg's report is a `Burn`, sized by
/// its own `debtToCover` — the shape the mixed group's second leg states.
#[test]
fn the_burn_only_gho_leg_states_its_own_word() {
    let stated = stated_debt_deltas(&GHO_BURN_ONLY);
    assert_eq!(stated, vec![signed(-4_020_860_767_688_877_904_115)]);
    assert_eq!(
        total(&stated),
        signed(-4_020_860_767_688_877_904_115),
        "the apply must state the chain's scaled-balance movement",
    );
    assert_post_block_row(&GHO_BURN_ONLY, "4020860905387306042942", &stated);
}

/// Block `26_559_985`: a GHO leg whose accrued interest exceeds its repay. The
/// group's one report is the interest-exceeds `Mint` — there is no sibling
/// movement beside it, and the leg's reduction is its own `debtToCover` at the
/// GHO debt-burn rounding row.
#[test]
fn the_gho_mint_only_group_states_the_repays_burn() {
    let stated = stated_debt_deltas(&GHO_MINT_ONLY);
    assert_eq!(stated, vec![signed(-440_292_757_641_183_662_579)]);
    assert_eq!(
        total(&stated),
        signed(-440_292_757_641_183_662_579),
        "the apply must state the chain's scaled-balance movement",
    );
    assert_post_block_row(&GHO_MINT_ONLY, "114262716593152955966446", &stated);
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
