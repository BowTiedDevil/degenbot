#![expect(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

//! Acceptance for runtime reorg detection and recovery (M2.5b): the branch
//! proof each observation round takes, the canonical-header walk that finds the
//! common ancestor, the one fenced recovery transaction, and the ordinary block
//! path that continues on the replacement branch.
//!
//! Every case drives the production engine over a real file-backed database and
//! a real provider over a scripted transport: only the node's answers — and, in
//! the retry case, a seeded database fault — are scripted.

use std::sync::Arc;

use alloy::primitives::{keccak256, Address, Bytes, B256, U256};
use degenbot_core::address_utils::address_to_checksum_string;
use degenbot_core::canonical_head::{LogRef, TxRef};
use degenbot_core::runtime::get_runtime;
use degenbot_db::sync::{
    BlockFrame, CanonicalDeltaEncoding, CanonicalRound, ContinuousChunkEvidence, Lifecycle,
    ObservationRound, ResetRequired, StopReason,
};
use degenbot_db::AaveUpdaterDb;
use rusqlite::{params, Connection};

use super::super::recovery::{BranchVerdict, ContinuousRecovery};
use super::super::{ContinuousBlockEngine, RunError, VerifyPolicy};
use serde_json::json;

use super::{
    baselined, engine_spec, hash_at, registered, rendered, Collector, Fixture, BASE, MARKET_ID,
    POOL,
};
use crate::projection::{CanonicalDelta, ConfigurationEffect, DeltaEffect, DELTA_ENCODING_VERSION};
use crate::updater::run::apply::apply_canonical_deltas;
use crate::updater::run::substrate::ChunkSubstrate;
use crate::updater::test_chain::replacement_hash;
use crate::updater::test_chain::Answer;

const NOW_MS: i64 = 1_000;

/// The user a non-empty replacement candidate touches, and the aToken its
/// collateral position is denominated in.
const VERIFY_USER: Address = Address::repeat_byte(0xa1);
const VERIFY_A_TOKEN: Address = Address::repeat_byte(0xa2);
const CANDIDATE_TX: B256 = B256::new([0x3c; 32]);

fn engine_over<'a>(
    handle: &'a AaveUpdaterDb<'a>,
    fixture: &Fixture,
    cadence: u64,
) -> ContinuousBlockEngine<'a, 'a> {
    let (writer, _run) = baselined(handle, fixture);
    let spec = engine_spec(
        fixture,
        cadence,
        VerifyPolicy::default(),
        Arc::new(Collector::default()),
    );
    get_runtime()
        .block_on(ContinuousBlockEngine::new(handle, writer, spec))
        .expect("the engine opens over the baseline")
}

fn commit(engine: &mut ContinuousBlockEngine<'_, '_>, fixture: &Fixture, number: u64) {
    let report = get_runtime()
        .block_on(engine.process_block(fixture.anchor(number), fixture.observation()))
        .expect("the block commits on the branch the engine holds")
        .committed()
        .expect("the candidate commits inside the run's evidence policy");
    assert_eq!(report.cursor.height(), number);
}

fn heights(numbers: impl Iterator<Item = u64>) -> Vec<i64> {
    numbers
        .map(|number| i64::try_from(number).unwrap())
        .collect()
}

/// Every relational and evidence row the fixture holds, in a stable order: the
/// byte-identity a stop with no recovery must preserve.
fn state(conn: &Connection) -> Vec<(String, Vec<String>)> {
    [
        "aave_v3_markets",
        "aave_v3_assets",
        "aave_v3_users",
        "aave_v3_collateral_positions",
        "aave_v3_debt_positions",
        "aave_v3_asset_configs",
        "aave_v3_contracts",
        "erc20_tokens",
        "aave_v3_continuous_cursor",
        "aave_v3_continuous_frames",
        "aave_v3_continuous_deltas",
        "aave_v3_continuous_checkpoints",
    ]
    .into_iter()
    .map(|table| (table.to_string(), dump(conn, table)))
    .collect()
}

fn dump(conn: &Connection, table: &str) -> Vec<String> {
    let mut statement = conn.prepare(&format!("SELECT * FROM {table}")).unwrap();
    let columns = statement.column_count();
    let mut rows = statement.query([]).unwrap();
    let mut out = Vec::new();
    while let Some(row) = rows.next().unwrap() {
        let mut cells = Vec::with_capacity(columns);
        for index in 0..columns {
            cells.push(format!("{:?}", row.get_ref(index).unwrap()));
        }
        out.push(cells.join("|"));
    }
    out.sort();
    out
}

#[test]
fn a_reorg_while_idle_recovers_the_branch_and_continues_on_the_replacement() {
    let fixture = Fixture::with_head(BASE + 3, BASE);
    let handle = AaveUpdaterDb::borrow_fixture(&fixture.db);
    let mut engine = engine_over(&handle, &fixture, 32);
    for number in BASE + 1..=BASE + 3 {
        commit(&mut engine, &fixture, number);
    }
    let observation = fixture.observation();
    assert_eq!(
        get_runtime()
            .block_on(engine.check_branch(observation))
            .expect("the branch's own block resolves"),
        BranchVerdict::Canonical,
        "the caught-up branch is the chain's own"
    );

    fixture.chain.clone().reorg(BASE + 2);
    let observation = fixture.observation();
    assert_eq!(
        get_runtime()
            .block_on(engine.check_branch(observation))
            .expect("the replaced block still resolves by height"),
        BranchVerdict::Noncanonical,
        "the branch's own block was replaced"
    );

    let recovered = get_runtime()
        .block_on(engine.recover(observation))
        .expect("the recovery commits");
    let ContinuousRecovery::Recovered(outcome) = recovered else {
        panic!("a canonical retained position above the watermark recovers");
    };
    assert_eq!(
        outcome.branch().height(),
        BASE + 1,
        "the deepest canonical retained position is the fork's own prefix"
    );
    assert_eq!(
        outcome.replayed_frames(),
        1,
        "the frame below the first replaced height is proved by the ancestor walk"
    );
    assert_eq!(
        outcome.replayed_deltas(),
        0,
        "the scripted blocks are empty"
    );
    assert_eq!(outcome.removed().frames(), 2);
    assert_eq!(outcome.output().frames(), 1);
    assert_eq!(engine.branch().height(), BASE + 1);
    assert_eq!(
        fixture.branch(),
        Some((
            i64::try_from(BASE + 1).unwrap(),
            rendered(hash_at(BASE + 1))
        )),
        "the recovered branch is the canonical position the walk proved"
    );
    assert_eq!(
        fixture.frame_heights(),
        heights(BASE + 1..=BASE + 1),
        "the abandoned frames are gone"
    );
    assert_eq!(
        fixture.checkpoint_heights(),
        heights(BASE..=BASE),
        "the recovery base is the only retained checkpoint"
    );
    assert_eq!(registered(&fixture).lifecycle, Lifecycle::CatchingUp);

    for number in BASE + 2..=BASE + 3 {
        commit(&mut engine, &fixture, number);
    }
    assert_eq!(
        fixture.frame_heights(),
        heights(BASE + 1..=BASE + 3),
        "the replacement branch commits one frame per block"
    );
    assert_eq!(
        fixture.branch(),
        Some((
            i64::try_from(BASE + 3).unwrap(),
            rendered(replacement_hash(BASE + 3))
        )),
        "the run continues on the replacement branch in the same process"
    );
    assert_eq!(fixture.stamp(), Some(i64::try_from(BASE + 3).unwrap()));
}

#[test]
fn a_reorg_between_the_check_and_the_next_anchor_recovers_under_a_fresh_pass() {
    let fixture = Fixture::with_head(BASE + 3, BASE);
    let handle = AaveUpdaterDb::borrow_fixture(&fixture.db);
    let mut engine = engine_over(&handle, &fixture, 32);
    for number in BASE + 1..=BASE + 3 {
        commit(&mut engine, &fixture, number);
    }
    let observation = fixture.observation();
    assert_eq!(
        get_runtime()
            .block_on(engine.check_branch(observation))
            .expect("the branch's own block resolves"),
        BranchVerdict::Canonical
    );

    fixture.chain.clone().reorg(BASE + 3).head(BASE + 4, BASE);
    let observation = fixture.observation();
    let error = get_runtime()
        .block_on(engine.process_block(fixture.anchor(BASE + 4), observation))
        .expect_err("the candidate does not extend the branch the run holds");
    assert!(
        matches!(error, RunError::BranchDiscontinuity { .. }),
        "a parent/branch discontinuity is its own typed refusal: {error}"
    );
    assert_eq!(
        fixture.branch(),
        Some((
            i64::try_from(BASE + 3).unwrap(),
            rendered(hash_at(BASE + 3))
        )),
        "a discontinuity commits nothing"
    );
    assert_eq!(fixture.frame_heights(), heights(BASE + 1..=BASE + 3));

    let recovered = get_runtime()
        .block_on(engine.recover(observation))
        .expect("the fresh pass recovers the branch");
    let ContinuousRecovery::Recovered(outcome) = recovered else {
        panic!("the fork above the watermark leaves a canonical ancestor");
    };
    assert_eq!(
        outcome.branch().height(),
        BASE + 2,
        "the fork is BASE+3, so BASE+2 is the deepest canonical retained position"
    );
    assert_eq!(outcome.replayed_frames(), 2);
    assert_eq!(outcome.removed().frames(), 1);

    for number in BASE + 3..=BASE + 4 {
        commit(&mut engine, &fixture, number);
    }
    assert_eq!(
        fixture.branch(),
        Some((
            i64::try_from(BASE + 4).unwrap(),
            rendered(replacement_hash(BASE + 4))
        ))
    );
}

#[test]
fn a_checkpoint_at_the_common_ancestor_recovers_without_replaying_frames() {
    let fixture = Fixture::with_head(BASE + 4, BASE + 2);
    let handle = AaveUpdaterDb::borrow_fixture(&fixture.db);
    let mut engine = engine_over(&handle, &fixture, 2);
    for number in BASE + 3..=BASE + 4 {
        commit(&mut engine, &fixture, number);
    }
    assert_eq!(
        fixture.checkpoint_heights(),
        heights([BASE + 2, BASE + 4].into_iter()),
        "the baseline's checkpoint and the cadence's boundary"
    );

    fixture.chain.clone().reorg(BASE + 3);
    let observation = fixture.observation();
    let recovered = get_runtime()
        .block_on(engine.recover(observation))
        .expect("the checkpoint at the ancestor is a recovery base");
    let ContinuousRecovery::Recovered(outcome) = recovered else {
        panic!("a canonical checkpoint at the ancestor recovers");
    };
    assert_eq!(outcome.branch().height(), BASE + 2);
    assert_eq!(outcome.replayed_frames(), 0, "the base is the ancestor");
    assert_eq!(outcome.removed().frames(), 2);
    assert_eq!(
        outcome.removed().checkpoints(),
        1,
        "the abandoned checkpoint above the ancestor goes with the branch"
    );
    assert_eq!(
        fixture.checkpoint_heights(),
        heights([BASE + 2].into_iter())
    );
}

#[test]
fn a_replacement_with_no_canonical_position_above_the_watermark_stops_reset_required() {
    let fixture = Fixture::with_head(BASE + 3, BASE);
    let handle = AaveUpdaterDb::borrow_fixture(&fixture.db);
    let mut engine = engine_over(&handle, &fixture, 32);
    for number in BASE + 1..=BASE + 3 {
        commit(&mut engine, &fixture, number);
    }

    fixture
        .chain
        .clone()
        .reorg(BASE + 1)
        .head(BASE + 3, BASE + 1);
    let observation = fixture.observation();
    let before = state(&fixture.reader());

    let recovered = get_runtime()
        .block_on(engine.recover(observation))
        .expect("an unavailable recovery is an outcome, not an error");
    let ContinuousRecovery::ResetRequired(reset) = recovered else {
        panic!("no retained position above the watermark is canonical");
    };
    assert!(
        matches!(reset, ResetRequired::NoCommonAncestor { .. }),
        "{reset:?}"
    );
    assert_eq!(
        state(&fixture.reader()),
        before,
        "an unavailable recovery writes nothing"
    );
    assert_eq!(engine.branch().height(), BASE + 3);
    assert_eq!(registered(&fixture).lifecycle, Lifecycle::Recovering);

    let stop = engine
        .finish(StopReason::ResetRequired, NOW_MS)
        .expect("the reset records the run's typed outcome and releases the fence");
    assert_eq!(stop.reason(), StopReason::ResetRequired);
    assert_eq!(
        state(&fixture.reader()),
        before,
        "the reset leaves every relational and evidence row byte-identical"
    );
    let record = registered(&fixture);
    assert_eq!(record.stop_reason, Some(StopReason::ResetRequired));
    assert!(!record.is_active());
    assert_eq!(
        fixture.branch(),
        Some((
            i64::try_from(BASE + 3).unwrap(),
            rendered(hash_at(BASE + 3))
        )),
        "the noncanonical branch is preserved for the operator"
    );
    assert_eq!(fixture.stamp(), Some(i64::try_from(BASE + 3).unwrap()));
}

#[test]
fn a_replacement_of_the_finalized_block_is_a_finalized_boundary_reset() {
    let fixture = Fixture::with_head(BASE + 3, BASE);
    let handle = AaveUpdaterDb::borrow_fixture(&fixture.db);
    let mut engine = engine_over(&handle, &fixture, 32);
    for number in BASE + 1..=BASE + 3 {
        commit(&mut engine, &fixture, number);
    }

    fixture
        .chain
        .clone()
        .reorg(BASE + 1)
        .head(BASE + 1, BASE + 1);
    let observation = fixture.observation();
    let before = state(&fixture.reader());

    let recovered = get_runtime()
        .block_on(engine.recover(observation))
        .expect("an unavailable recovery is an outcome, not an error");
    let ContinuousRecovery::ResetRequired(reset) = recovered else {
        panic!("the replacement reaches the watermark itself");
    };
    assert_eq!(
        reset,
        ResetRequired::FinalizedBoundary {
            finalized: BASE + 1,
            replaced: BASE + 1
        }
    );
    assert_eq!(state(&fixture.reader()), before);

    let stop = engine
        .finish(StopReason::ResetRequired, NOW_MS)
        .expect("the boundary records the run's typed outcome");
    assert_eq!(stop.reason(), StopReason::ResetRequired);
    assert_eq!(state(&fixture.reader()), before);
    assert_eq!(
        registered(&fixture).stop_reason,
        Some(StopReason::ResetRequired)
    );
}

#[test]
fn a_refused_recovery_leaves_the_fenced_run_and_its_branch_for_a_retry() {
    let fixture = Fixture::with_head(BASE + 2, BASE);
    let handle = AaveUpdaterDb::borrow_fixture(&fixture.db);
    let mut engine = engine_over(&handle, &fixture, 32);
    for number in BASE + 1..=BASE + 2 {
        commit(&mut engine, &fixture, number);
    }
    fixture.chain.clone().reorg(BASE + 2);
    let observation = fixture.observation();
    fixture
        .reader()
        .execute_batch(
            "CREATE TRIGGER boom BEFORE DELETE ON aave_v3_continuous_frames \
             BEGIN SELECT RAISE(ABORT, 'boom'); END;",
        )
        .unwrap();
    let before = state(&fixture.reader());

    let error = get_runtime()
        .block_on(engine.recover(observation))
        .expect_err("the seeded delete fault rolls the recovery back");
    assert!(
        matches!(error, RunError::Recovery(_)),
        "the recovery's own refusal is reported: {error}"
    );
    assert_eq!(
        state(&fixture.reader()),
        before,
        "a refused recovery writes nothing"
    );
    assert_eq!(
        engine.branch().height(),
        BASE + 2,
        "the writer keeps the noncanonical branch"
    );
    let record = registered(&fixture);
    assert_eq!(record.lifecycle, Lifecycle::Recovering);
    assert_eq!(record.stop_reason, None);
    assert!(record.is_active(), "the fenced run survives for the retry");

    fixture
        .reader()
        .execute_batch("DROP TRIGGER boom;")
        .unwrap();
    let recovered = get_runtime()
        .block_on(engine.recover(observation))
        .expect("the corrected retry commits");
    let ContinuousRecovery::Recovered(outcome) = recovered else {
        panic!("the retry recovers the branch");
    };
    assert_eq!(outcome.branch().height(), BASE + 1);
    assert_eq!(
        fixture.branch(),
        Some((
            i64::try_from(BASE + 1).unwrap(),
            rendered(hash_at(BASE + 1))
        ))
    );
    assert_eq!(registered(&fixture).lifecycle, Lifecycle::CatchingUp);
}

fn event_topic(signature: &str) -> String {
    format!("{}", keccak256(signature.as_bytes()))
}

fn address_topic(address: Address) -> String {
    format!(
        "0x000000000000000000000000{}",
        alloy::hex::encode(address.as_slice())
    )
}

fn word(value: u64) -> String {
    format!(
        "0x{}",
        alloy::hex::encode(U256::from(value).to_be_bytes::<32>())
    )
}

/// A `UserEModeSet` log on the pool at `number`: a receipt-only configuration
/// event, so the candidate needs no call trace, and one that names its user in a
/// topic — the user the touched verification reads.
fn candidate_log(number: u64, tx: B256) -> serde_json::Value {
    json!({
        "address": format!("{POOL}"),
        "topics": [
            event_topic("UserEModeSet(address,uint8)"),
            address_topic(VERIFY_USER),
        ],
        "data": word(1),
        "blockHash": format!("{}", replacement_hash(number)),
        "blockNumber": format!("0x{number:x}"),
        "transactionHash": format!("{tx}"),
        "transactionIndex": "0x0",
        "logIndex": "0x0",
        "removed": false,
    })
}

/// The receipt of the candidate transaction: the complete log set of one
/// successful transaction at the replacement branch's block.
fn candidate_receipt(number: u64, tx: B256) -> serde_json::Value {
    json!({
        "type": "0x2",
        "status": "0x1",
        "cumulativeGasUsed": "0x5208",
        "logs": [candidate_log(number, tx)],
        "logsBloom": format!("0x{}", "00".repeat(256)),
        "transactionHash": format!("{tx}"),
        "transactionIndex": "0x0",
        "blockHash": format!("{}", replacement_hash(number)),
        "blockNumber": format!("0x{number:x}"),
        "gasUsed": "0x5208",
        "effectiveGasPrice": "0x1",
        "from": format!("{}", Address::repeat_byte(0x0f)),
        "to": format!("{POOL}"),
        "contractAddress": null,
    })
}

fn selector(signature: &str) -> [u8; 4] {
    let hash = keccak256(signature.as_bytes());
    let mut selector = [0u8; 4];
    selector.copy_from_slice(&hash[..4]);
    selector
}

fn answer_word(value: u64) -> Answer {
    Answer::Return(Bytes::from(U256::from(value).to_be_bytes::<32>().to_vec()))
}

/// The relational rows the touched verification reads: one reserve whose aToken
/// holds the candidate's user position.
fn seed_verification_positions(fixture: &Fixture) {
    let conn = fixture.reader();
    conn.execute_batch(&format!(
        "INSERT INTO erc20_tokens (id, chain, address, name, symbol, decimals) VALUES \
           (1, 1, '0x0000000000000000000000000000000000000001', 'Wrapped Ether', 'WETH', 18), \
           (2, 1, '{a_token}', 'Aave WETH', 'aWETH', 18), \
           (3, 1, '0x0000000000000000000000000000000000000003', 'Debt WETH', 'variableDebtWETH', 18); \
         INSERT INTO aave_v3_assets (id, market_id, underlying_asset_id, a_token_id, \
           a_token_revision, v_token_id, v_token_revision, e_mode_category_id, price_source, \
           last_update_block, liquidity_index, liquidity_rate, borrow_index, borrow_rate) VALUES \
           (1, {market}, 1, 2, 1, 3, 1, NULL, NULL, NULL, '1000', '1', '1000', '2'); \
         INSERT INTO aave_v3_users (id, market_id, address, e_mode, gho_discount, stk_aave_balance, \
           isolation_mode_collateral_asset_id, isolation_mode_debt) VALUES \
           (1, {market}, '{user}', 0, 0, NULL, NULL, '0'); \
         INSERT INTO aave_v3_collateral_positions (id, user_id, asset_id, balance, last_index) \
           VALUES (1, 1, 1, '5', '7');",
        a_token = address_to_checksum_string(&VERIFY_A_TOKEN),
        market = MARKET_ID,
        user = address_to_checksum_string(&VERIFY_USER),
    ))
    .unwrap();
}

/// The chain truth the touched verification compares: the user's scaled balance
/// and the aToken's previous index. The stored row says `5`, so a branch that
/// answers `6` is the replacement candidate's divergence.
fn script_verification_answers(fixture: &Fixture, balance: u64) {
    fixture
        .chain
        .clone()
        .answer(
            VERIFY_A_TOKEN,
            selector("scaledBalanceOf(address)"),
            answer_word(balance),
        )
        .answer(
            VERIFY_A_TOKEN,
            selector("getPreviousIndex(address)"),
            answer_word(7),
        );
}

#[test]
#[expect(clippy::too_many_lines)]
fn a_replacement_candidates_touched_verification_divergence_commits_nothing() {
    let candidate = BASE + 2;
    let fixture = Fixture::with_head(BASE + 3, BASE);
    seed_verification_positions(&fixture);
    fixture
        .chain
        .clone()
        .logs(vec![candidate_log(candidate, CANDIDATE_TX)])
        .receipt(CANDIDATE_TX, candidate_receipt(candidate, CANDIDATE_TX));
    let handle = AaveUpdaterDb::borrow_fixture(&fixture.db);
    let (writer, _run) = baselined(&handle, &fixture);
    let spec = engine_spec(
        &fixture,
        32,
        VerifyPolicy {
            verify_chunk: true,
            verify_all_interval: None,
            verify_all_at_completion: false,
        },
        Arc::new(Collector::default()),
    );
    let mut engine = get_runtime()
        .block_on(ContinuousBlockEngine::new(&handle, writer, spec))
        .expect("the engine opens over the baseline");
    commit(&mut engine, &fixture, BASE + 1);

    fixture.chain.clone().reorg(candidate);
    let observation = fixture.observation();
    let recovered = get_runtime()
        .block_on(engine.recover(observation))
        .expect("the fork above the watermark leaves a canonical ancestor");
    let ContinuousRecovery::Recovered(outcome) = recovered else {
        panic!("the replacement branch is recoverable");
    };
    assert_eq!(outcome.branch().height(), BASE + 1);
    assert_eq!(
        engine.branch().height(),
        BASE + 1,
        "the replacement candidate is the block above the recovered branch"
    );
    let before = state(&fixture.reader());

    script_verification_answers(&fixture, 6);

    let error = get_runtime()
        .block_on(engine.process_block(fixture.anchor(candidate), observation))
        .expect_err("the touched verification disagreed with the chain");
    let RunError::Verification {
        chunk_start,
        chunk_end,
        divergences,
    } = error
    else {
        panic!("a touched-verification disagreement keeps its own refusal: {error}");
    };
    assert_eq!((chunk_start, chunk_end), (candidate, candidate));
    assert_eq!(
        divergences.len(),
        1,
        "the candidate's touched user diverged: {divergences:?}"
    );
    assert_eq!(
        state(&fixture.reader()),
        before,
        "a refused replacement candidate rolls back whole"
    );
    assert_eq!(
        fixture.frame_heights(),
        heights(BASE + 1..=BASE + 1),
        "no frame is appended for the refused candidate"
    );
    assert_eq!(
        fixture.branch(),
        Some((
            i64::try_from(BASE + 1).unwrap(),
            rendered(hash_at(BASE + 1))
        )),
        "the branch stays on the recovered position"
    );
    assert_eq!(engine.branch().height(), BASE + 1);
    assert_eq!(
        fixture.stamp(),
        Some(i64::try_from(BASE + 1).unwrap()),
        "the numeric mirror is untouched"
    );
    assert_eq!(
        fixture
            .reader()
            .query_row("SELECT e_mode FROM aave_v3_users WHERE id = 1", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap(),
        0,
        "the candidate's own delta never landed"
    );

    script_verification_answers(&fixture, 5);
    let report = get_runtime()
        .block_on(engine.process_block(fixture.anchor(candidate), observation))
        .expect("an honest chain truth admits the same candidate")
        .committed()
        .expect("the candidate commits inside the run's evidence policy");
    assert_eq!(report.cursor.height(), candidate);
    assert_eq!(
        report.events_applied(),
        1,
        "the replacement candidate is non-empty"
    );
    assert_eq!(
        fixture.branch(),
        Some((
            i64::try_from(candidate).unwrap(),
            rendered(replacement_hash(candidate))
        )),
        "the honest candidate commits on the replacement branch"
    );
    assert_eq!(
        fixture
            .reader()
            .query_row("SELECT e_mode FROM aave_v3_users WHERE id = 1", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap(),
        1,
        "the committed delta set the user's e-mode"
    );
    assert_eq!(fixture.delta_rows().len(), 1);
}

#[test]
#[expect(clippy::too_many_lines)]
fn a_recovery_refreshes_the_fetch_plan_from_the_restored_rows() {
    let fixture = Fixture::with_head(BASE + 1, BASE);
    let handle = AaveUpdaterDb::borrow_fixture(&fixture.db);
    let (mut writer, _run) = baselined(&handle, &fixture);
    writer
        .advance(
            ObservationRound::Canonical(
                CanonicalRound::new(fixture.observation(), i64::try_from(BASE).unwrap()).unwrap(),
            ),
            NOW_MS,
        )
        .unwrap();
    let rotated = Address::repeat_byte(0x77);
    let rotation = CanonicalDelta::new(
        LogRef::new(
            TxRef::new(
                fixture.anchor(BASE + 1),
                alloy::primitives::B256::repeat_byte(0x33),
                0,
            )
            .unwrap(),
            1,
        ),
        None,
        DeltaEffect::Configuration(ConfigurationEffect::ContractAddressChanged {
            market_id: MARKET_ID,
            name: "POOL".to_string(),
            old_address: address_to_checksum_string(&Address::repeat_byte(0x11)),
            new_address: address_to_checksum_string(&rotated),
        }),
    );
    let evidence = ContinuousChunkEvidence::new(
        writer.branch(),
        BlockFrame::new(MARKET_ID, fixture.anchor(BASE + 1)).unwrap(),
        vec![CanonicalDeltaEncoding::new(DELTA_ENCODING_VERSION, rotation.encode()).unwrap()],
        None,
        fixture.observation(),
    )
    .unwrap();
    writer
        .chunk(evidence)
        .unwrap()
        .commit_with(
            |apply| {
                let mut substrate = ChunkSubstrate::lazy(1_i64);
                apply_canonical_deltas(apply, std::slice::from_ref(&rotation), &mut substrate)?;
                substrate.flush_reserve_data_updates(apply)?;
                Ok::<(), degenbot_db::DbError>(())
            },
            NOW_MS,
        )
        .unwrap()
        .committed()
        .expect("the rotation block commits inside the default policy");

    let spec = engine_spec(
        &fixture,
        32,
        VerifyPolicy::default(),
        Arc::new(Collector::default()),
    );
    let mut engine = get_runtime()
        .block_on(ContinuousBlockEngine::new(&handle, writer, spec))
        .expect("the engine opens over the rotated rows");
    assert_eq!(
        engine.fetch.pool_address, rotated,
        "the run's plan follows the committed rotation"
    );

    fixture.chain.clone().reorg(BASE + 1);
    let observation = fixture.observation();
    let recovered = get_runtime()
        .block_on(engine.recover(observation))
        .expect("the checkpoint restores the pre-rotation rows");
    assert!(matches!(recovered, ContinuousRecovery::Recovered(_)));
    assert_eq!(
        engine.fetch.pool_address,
        Address::repeat_byte(0x11),
        "the plan is rebuilt from the rows the restore rewrote"
    );
    assert!(
        !engine.endpoints_dirty,
        "the restored plan owes no endpoint refresh to the next block"
    );
    assert_eq!(
        fixture
            .reader()
            .query_row(
                "SELECT address FROM aave_v3_contracts WHERE market_id = ?1 AND name = 'POOL'",
                params![MARKET_ID],
                |row| row.get::<_, String>(0),
            )
            .unwrap(),
        address_to_checksum_string(&Address::repeat_byte(0x11)),
        "the relational endpoint row is the checkpoint's"
    );

    commit(&mut engine, &fixture, BASE + 1);
    assert_eq!(
        fixture.branch(),
        Some((
            i64::try_from(BASE + 1).unwrap(),
            rendered(replacement_hash(BASE + 1))
        )),
        "the replacement candidate commits through the refreshed plan"
    );
}
