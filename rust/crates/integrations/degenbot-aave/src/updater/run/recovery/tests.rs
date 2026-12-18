#![expect(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

//! Acceptance for the Aave continuous-recovery apply: a real multi-block reorg
//! replayed backward to a checkpoint behind the ancestor, with exact relational
//! parity against the pre-reorg canonical state.
//!
//! The fixture builds its evidence through the production continuous commit: a
//! catch-up baseline captures the checkpoint, every later block commits its frame
//! and its real canonical delta encodings through the chunk's own apply, and the
//! divergent branch commits blocks the recovery must abandon. Nothing is seeded
//! by hand except the market's starting rows.

use std::path::PathBuf;

use alloy::primitives::{B256, I256, U256};
use degenbot_core::canonical_head::{ChainAnchor, LogRef, TxRef};
use degenbot_core::runtime::get_runtime;
use degenbot_db::fixture::FixtureDb;
use degenbot_db::read_session::Observation;
use degenbot_db::sync::{
    AavePreparation, BlockFrame, CanonicalDeltaEncoding, CanonicalRound, CanonicalSegment,
    ContinuousChunkEvidence, ContinuousWriter, Mode, ObservationRound, ProjectionId,
    ProjectionWriterGuard, RecoveryError, RecoveryInput, RecoveryOutcome, ResumeVerdict,
    RunRegistry, RunStart, StartingWriter, StartupObservation, StartupOutcome, StopReason,
};
use degenbot_db::{create_new_database, AaveUpdaterDb, DbError};
use degenbot_rpc::observation::AlloyObservationProvider;
use rusqlite::{params, Connection};
use tempfile::TempDir;

use super::*;
use crate::projection::{
    CanonicalDelta, ConfigurationEffect, ContinuousDeltaRow, ContractRole, DeltaEffect,
    GenerationActivation, GenerationEntity, GenerationRef, PositionSubject, ProjectionError,
    ProjectionView, DELTA_ENCODING_VERSION,
};
use crate::updater::run::apply::apply_canonical_deltas;
use crate::updater::run::substrate::ChunkSubstrate;
use crate::updater::run::test_support::relational_state as state;
use crate::updater::test_chain::ScriptedChain;

const CHAIN: u64 = 1;
const MARKET: i64 = 1;
const BASE: u64 = 100;
const FINALIZED: u64 = BASE;
const NOW_MS: i64 = 1_000;

fn hash_at(number: u64) -> B256 {
    B256::from(U256::from(number).to_be_bytes::<32>())
}

fn replacement_hash(number: u64) -> B256 {
    B256::from(U256::from(20_000 + number).to_be_bytes::<32>())
}

fn rendered(value: B256) -> String {
    alloy::hex::encode_prefixed(value)
}

fn anchor(number: u64) -> ChainAnchor {
    ChainAnchor::new(CHAIN, number, hash_at(number), hash_at(number - 1)).unwrap()
}

fn replacement_anchor(number: u64, parent: B256) -> ChainAnchor {
    ChainAnchor::new(CHAIN, number, replacement_hash(number), parent).unwrap()
}

fn source_at(number: u64, log_index: u64) -> LogRef {
    let tx = TxRef::new(anchor(number), B256::repeat_byte(0x33), 0).unwrap();
    LogRef::new(tx, log_index)
}

fn delta(
    number: u64,
    log_index: u64,
    generation: Option<GenerationRef>,
    effect: DeltaEffect,
) -> CanonicalDelta {
    CanonicalDelta::new(source_at(number, log_index), generation, effect)
}

fn scaled(user: i64, delta_balance: i64, index: u64) -> DeltaEffect {
    DeltaEffect::ScaledBalance {
        subject: PositionSubject {
            position: degenbot_db::ScaledTokenPosition::Collateral,
            position_id: user,
        },
        balance_delta: I256::try_from(delta_balance).unwrap(),
        index: U256::from(index),
    }
}

fn contract_generation() -> GenerationRef {
    GenerationRef::new(
        GenerationEntity::Contract {
            market_id: MARKET,
            role: ContractRole::Pool,
        },
        2,
    )
}

fn observed(head: u64) -> Observation {
    let chain = ScriptedChain::new()
        .headers_over(BASE - 1, head + 1)
        .head(head, FINALIZED);
    let provider = get_runtime().block_on(chain.provider());
    get_runtime()
        .block_on(Observation::acquire(&AlloyObservationProvider::new(
            provider,
        )))
        .expect("the scripted chain states a head and a finalized watermark")
}

fn request() -> RunStart {
    RunStart {
        mode: Mode::Continuous,
        target_spec: Some("finalized".to_string()),
        family: Some("aave".to_string()),
        pending_action_resolved: false,
        now_ms: NOW_MS,
    }
}

fn row(db: &std::path::Path) -> Connection {
    let conn = Connection::open(db).unwrap();
    conn.execute_batch("PRAGMA foreign_keys=ON").unwrap();
    conn
}

fn seed(path: &std::path::Path) -> PathBuf {
    create_new_database(path).unwrap();
    let (db, _state) = FixtureDb::open_for_writes(path).unwrap();
    {
        let conn = db.lock();
        conn.execute(
            "INSERT INTO aave_v3_markets (id, chain_id, name, active, last_update_block, \
             last_update_block_hash, cursor_origin) \
             VALUES (?1, 1, 'market', 1, ?2, ?3, 'forward')",
            params![
                MARKET,
                i64::try_from(BASE).unwrap(),
                rendered(hash_at(BASE))
            ],
        )
        .unwrap();
        conn.execute_batch(
            "INSERT INTO erc20_tokens (id, chain, address, name, symbol, decimals) VALUES \
               (1, 1, '0x0000000000000000000000000000000000000001', 'Wrapped Ether', 'WETH', 18), \
               (2, 1, '0x0000000000000000000000000000000000000002', 'Aave WETH', 'aWETH', 18), \
               (3, 1, '0x0000000000000000000000000000000000000003', 'Debt WETH', 'variableDebtWETH', 18), \
               (4, 1, '0x0000000000000000000000000000000000000004', 'Other', 'OTH', 18); \
             INSERT INTO aave_v3_assets (id, market_id, underlying_asset_id, a_token_id, a_token_revision, \
               v_token_id, v_token_revision, e_mode_category_id, price_source, last_update_block, \
               liquidity_index, liquidity_rate, borrow_index, borrow_rate) VALUES \
               (1, 1, 1, 2, 1, 3, 1, NULL, NULL, NULL, '1000', '1', '1000', '2'); \
             INSERT INTO aave_v3_users (id, market_id, address, e_mode, gho_discount, stk_aave_balance, \
               isolation_mode_collateral_asset_id, isolation_mode_debt) VALUES \
               (1, 1, '0x00000000000000000000000000000000000000a1', 0, 0, NULL, NULL, '0'); \
             INSERT INTO aave_v3_collateral_positions (id, user_id, asset_id, balance, last_index) \
               VALUES (1, 1, 1, '5', '7'); \
             INSERT INTO aave_v3_markets (id, chain_id, name, active, last_update_block, \
               last_update_block_hash, cursor_origin) VALUES \
               (2, 1, 'other', 1, 50, '0x0000000000000000000000000000000000000000000000000000000000000032', 'continuous'); \
             INSERT INTO aave_v3_users (id, market_id, address, e_mode, gho_discount, stk_aave_balance, \
               isolation_mode_collateral_asset_id, isolation_mode_debt) VALUES \
               (2, 2, '0x00000000000000000000000000000000000000b2', 3, 0, NULL, NULL, '0');",
        )
        .unwrap();
    }
    path.to_path_buf()
}

/// Commit one block's deltas through the continuous chunk, applying them with
/// the chunk's own relational writer.
fn commit_block(
    writer: &mut ContinuousWriter<'_>,
    number: u64,
    deltas: &[CanonicalDelta],
    observation: Observation,
) {
    let frame = BlockFrame::new(MARKET, anchor(number)).unwrap();
    let encodings = deltas
        .iter()
        .map(|delta| CanonicalDeltaEncoding::new(DELTA_ENCODING_VERSION, delta.encode()).unwrap())
        .collect();
    let evidence =
        ContinuousChunkEvidence::new(writer.branch(), frame, encodings, None, observation).unwrap();
    let chunk = writer.chunk(evidence).unwrap();
    let outcome = chunk
        .commit_with(
            |apply| {
                let mut substrate = ChunkSubstrate::lazy(i64::try_from(CHAIN).unwrap());
                apply_canonical_deltas(apply, deltas, &mut substrate)?;
                substrate.flush_reserve_data_updates(apply)?;
                Ok::<(), DbError>(())
            },
            NOW_MS,
        )
        .unwrap();
    assert!(
        outcome.committed().is_some(),
        "block {number} commits inside the evidence policy"
    );
}

fn pending_creations(path: &std::path::Path) -> i64 {
    row(path)
        .query_row(
            "SELECT COUNT(*) FROM aave_v3_identity_creations \
             WHERE market_id = ?1 AND frame_hash IS NULL",
            params![MARKET],
            |r| r.get(0),
        )
        .unwrap()
}

fn branch(conn: &Connection) -> (i64, String) {
    conn.query_row(
        "SELECT block_number, block_hash FROM aave_v3_continuous_cursor WHERE market_id = ?1",
        params![MARKET],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .unwrap()
}

fn frame_heights(conn: &Connection) -> Vec<i64> {
    let mut statement = conn
        .prepare(
            "SELECT block_number FROM aave_v3_continuous_frames WHERE market_id = ?1 \
             ORDER BY block_number ASC",
        )
        .unwrap();
    statement
        .query_map(params![MARKET], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

#[test]
#[expect(clippy::too_many_lines)]
fn a_multi_block_reorg_replays_to_exact_relational_parity_with_the_ancestor() {
    let dir = TempDir::new().unwrap();
    let path = seed(&dir.path().join("recovery.db"));
    let ancestor = BASE + 5;
    let observation = observed(ancestor + 4);
    let handle = AaveUpdaterDb::open(&path).unwrap().0;
    let registry = RunRegistry::new(&path).unwrap();
    let projection = ProjectionId::aave_market(&path, MARKET).unwrap();
    let guard = ProjectionWriterGuard::acquire(&path, &[projection]).unwrap();
    let starting = StartingWriter::acquire(&handle, &registry, guard, &request()).unwrap();
    let startup =
        StartupObservation::new(observation, anchor(FINALIZED), ResumeVerdict::Canonical).unwrap();
    let StartupOutcome::CatchUp(catch_up) = starting.start(startup, NOW_MS).unwrap() else {
        panic!("the forward cursor at its finalized block catches up");
    };
    let mut writer = catch_up.finish_baseline(NOW_MS).unwrap();
    writer
        .advance(
            ObservationRound::Canonical(
                CanonicalRound::new(observation, i64::try_from(BASE).unwrap()).unwrap(),
            ),
            NOW_MS,
        )
        .unwrap();

    let canonical_blocks: Vec<(u64, Vec<CanonicalDelta>)> = vec![
        (
            BASE + 1,
            vec![delta(
                BASE + 1,
                1,
                Some(GenerationRef::new(
                    GenerationEntity::ScaledToken {
                        asset_id: 1,
                        position: degenbot_db::ScaledTokenPosition::Collateral,
                    },
                    2,
                )),
                scaled(1, 5, 9),
            )],
        ),
        (
            BASE + 2,
            vec![delta(
                BASE + 2,
                2,
                Some(contract_generation()),
                DeltaEffect::Configuration(ConfigurationEffect::UserEModeSet {
                    user_id: 1,
                    e_mode: 1,
                }),
            )],
        ),
        (
            BASE + 3,
            vec![delta(
                BASE + 3,
                3,
                None,
                DeltaEffect::Configuration(ConfigurationEffect::GhoDiscountPercentUpdated {
                    user_id: 1,
                    new_discount_percent: 500,
                }),
            )],
        ),
        (
            BASE + 4,
            vec![delta(
                BASE + 4,
                4,
                None,
                DeltaEffect::Configuration(ConfigurationEffect::ReserveDataUpdated {
                    asset_id: 1,
                    liquidity_rate: U256::from(11_u64),
                    variable_borrow_rate: U256::from(12_u64),
                    liquidity_index: U256::from(13_u64),
                    variable_borrow_index: U256::from(14_u64),
                    block_number: BASE + 4,
                }),
            )],
        ),
        (
            BASE + 5,
            vec![delta(
                BASE + 5,
                5,
                None,
                DeltaEffect::StkAaveBalanceObserved {
                    user_id: 1,
                    balance: U256::from(42_u64),
                },
            )],
        ),
    ];
    for (number, deltas) in &canonical_blocks {
        commit_block(&mut writer, *number, deltas, observation);
    }
    let expected = state(&row(&path));

    let divergent_blocks: Vec<(u64, Vec<CanonicalDelta>)> = (ancestor + 1..=ancestor + 3)
        .map(|number| {
            (
                number,
                vec![delta(
                    number,
                    1,
                    None,
                    DeltaEffect::Configuration(ConfigurationEffect::UserEModeSet {
                        user_id: 1,
                        e_mode: i64::try_from(number - ancestor + 8).unwrap(),
                    }),
                )],
            )
        })
        .collect();
    for (number, deltas) in &divergent_blocks {
        commit_block(&mut writer, *number, deltas, observation);
    }
    writer
        .advance(
            ObservationRound::Canonical(
                CanonicalRound::new(observation, i64::try_from(ancestor + 3).unwrap()).unwrap(),
            ),
            NOW_MS,
        )
        .unwrap();
    writer
        .advance(ObservationRound::Noncanonical, NOW_MS)
        .unwrap();
    assert_eq!(
        writer.driver().lifecycle(),
        degenbot_db::sync::Lifecycle::Recovering
    );
    assert_ne!(
        state(&row(&path)),
        expected,
        "the divergent branch changed rows"
    );

    let mut anchors = Vec::new();
    for number in ancestor + 1..=ancestor + 4 {
        let parent = anchors
            .last()
            .map_or_else(|| hash_at(ancestor), |anchor: &ChainAnchor| anchor.hash());
        anchors.push(replacement_anchor(number, parent));
    }
    let segment = CanonicalSegment::new(anchors).unwrap();
    let input = RecoveryInput::new(observation, segment, writer.branch()).unwrap();

    let outcome = writer
        .recover(&input, apply_continuous_recovery, NOW_MS)
        .unwrap_or_else(|error| panic!("the recovery commits: {error}"));
    assert_eq!(outcome.branch().height(), ancestor);
    assert_eq!(outcome.replayed_frames(), 5);
    assert_eq!(outcome.replayed_deltas(), 5);
    assert_eq!(
        outcome.removed().frames(),
        3,
        "the divergent frames are abandoned"
    );
    let report = outcome.output();
    assert_eq!(report.frames(), 5);
    assert_eq!(report.deltas(), 5);
    assert_eq!(report.writes().scaled_balance, 1);
    assert_eq!(report.writes().reserve_data_updated, 1);
    assert_eq!(report.writes().user_e_mode_set, 1);
    assert_eq!(report.writes().gho_discount_percent_updated, 1);
    assert_eq!(report.writes().stk_aave_balance_observed, 1);

    let conn = row(&path);
    assert_eq!(
        state(&conn),
        expected,
        "exact natural-key and surrogate-id parity"
    );
    assert_eq!(
        branch(&conn),
        (
            i64::try_from(ancestor).unwrap(),
            rendered(hash_at(ancestor))
        )
    );
    assert_eq!(
        frame_heights(&conn),
        (i64::try_from(BASE + 1).unwrap()..=i64::try_from(ancestor).unwrap()).collect::<Vec<_>>()
    );
    let checkpoints: Vec<i64> = {
        let mut statement = conn
            .prepare(
                "SELECT block_number FROM aave_v3_continuous_checkpoints WHERE market_id = ?1 \
                 ORDER BY block_number ASC",
            )
            .unwrap();
        statement
            .query_map(params![MARKET], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    };
    assert_eq!(checkpoints, vec![i64::try_from(BASE).unwrap()]);
    let lifecycle: String = conn
        .query_row(
            "SELECT lifecycle FROM updater_run_registry WHERE projection_key = ?1",
            params!["aave-market:1"],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(lifecycle, "catching_up");
}

/// One block's identity work: the preparation window's interning, which commits
/// its creations before the chunk's own transaction opens exactly as the block
/// engine's prepare phase does.
fn prepare_identities(
    writer: &mut ContinuousWriter<'_>,
    users: &[&str],
    positions: &[(degenbot_db::ScaledTokenPosition, i64, i64)],
) -> Vec<i64> {
    writer
        .prepare(|preparation| {
            let mut ids = Vec::new();
            for address in users {
                ids.push(preparation.intern_user(MARKET, address)?);
            }
            for (position, user_id, asset_id) in positions {
                ids.push(preparation.intern_position(*position, *user_id, *asset_id)?);
            }
            Ok::<Vec<i64>, DbError>(ids)
        })
        .unwrap()
}

/// Commit one block whose chunk also runs the forward path's zero-balance
/// cleanup at its end.
fn commit_block_cleaning(
    writer: &mut ContinuousWriter<'_>,
    number: u64,
    deltas: &[CanonicalDelta],
    observation: Observation,
) {
    let frame = BlockFrame::new(MARKET, anchor(number)).unwrap();
    let encodings = deltas
        .iter()
        .map(|delta| CanonicalDeltaEncoding::new(DELTA_ENCODING_VERSION, delta.encode()).unwrap())
        .collect();
    let evidence =
        ContinuousChunkEvidence::new(writer.branch(), frame, encodings, None, observation).unwrap();
    let chunk = writer.chunk(evidence).unwrap();
    let outcome = chunk
        .commit_with(
            |apply| {
                let mut substrate = ChunkSubstrate::lazy(i64::try_from(CHAIN).unwrap());
                apply_canonical_deltas(apply, deltas, &mut substrate)?;
                substrate.flush_reserve_data_updates(apply)?;
                apply.delete_zero_balance_positions(MARKET)?;
                Ok::<(), DbError>(())
            },
            NOW_MS,
        )
        .unwrap();
    assert!(
        outcome.committed().is_some(),
        "block {number} commits inside the evidence policy"
    );
}

/// Recover the branch back to `ancestor` over a replacement segment, through
/// the run's one recovery transaction and the shipped apply.
fn recover_to(
    writer: &mut ContinuousWriter<'_>,
    observation: Observation,
    ancestor: u64,
    span: u64,
) -> RecoveryOutcome<RecoveryApplyReport> {
    let mut anchors = Vec::new();
    for number in ancestor + 1..=ancestor + span {
        let parent = anchors
            .last()
            .map_or_else(|| hash_at(ancestor), |anchor: &ChainAnchor| anchor.hash());
        anchors.push(replacement_anchor(number, parent));
    }
    let segment = CanonicalSegment::new(anchors).unwrap();
    let input = RecoveryInput::new(observation, segment, writer.branch()).unwrap();
    writer
        .advance(ObservationRound::Noncanonical, NOW_MS)
        .unwrap();
    writer
        .recover(&input, apply_continuous_recovery, NOW_MS)
        .unwrap_or_else(|error| panic!("the recovery commits: {error}"))
}

/// Open the run's writer over a fresh baseline, as the multi-block test does.
fn baseline_writer(
    path: &std::path::Path,
    observation: Observation,
) -> (&'static AaveUpdaterDb<'static>, ContinuousWriter<'static>) {
    let handle: &'static AaveUpdaterDb<'static> =
        Box::leak(Box::new(AaveUpdaterDb::open(path).unwrap().0));
    let registry: &'static RunRegistry = Box::leak(Box::new(RunRegistry::new(path).unwrap()));
    let projection = ProjectionId::aave_market(path, MARKET).unwrap();
    let guard = ProjectionWriterGuard::acquire(path, &[projection]).unwrap();
    let starting = StartingWriter::acquire(handle, registry, guard, &request()).unwrap();
    let startup =
        StartupObservation::new(observation, anchor(FINALIZED), ResumeVerdict::Canonical).unwrap();
    let StartupOutcome::CatchUp(catch_up) = starting.start(startup, NOW_MS).unwrap() else {
        panic!("the forward cursor at its finalized block catches up");
    };
    let mut writer = catch_up.finish_baseline(NOW_MS).unwrap();
    writer
        .advance(
            ObservationRound::Canonical(
                CanonicalRound::new(observation, i64::try_from(BASE).unwrap()).unwrap(),
            ),
            NOW_MS,
        )
        .unwrap();
    (handle, writer)
}

/// Recovery has no separate preparation window, so its substrate seeds the
/// restored market families through the recovery apply transaction itself
/// before any retained delta replays.
#[test]
fn a_recovery_apply_seeds_the_restored_market_assets_for_recreation_replay() {
    let dir = TempDir::new().unwrap();
    let path = seed(&dir.path().join("recovery-seed.db"));
    let ancestor = BASE;
    let observation = observed(BASE + 2);
    let (_handle, mut writer) = baseline_writer(&path, observation);

    commit_block(&mut writer, BASE + 1, &[], observation);
    writer
        .advance(
            ObservationRound::Canonical(
                CanonicalRound::new(observation, i64::try_from(BASE + 1).unwrap()).unwrap(),
            ),
            NOW_MS,
        )
        .unwrap();
    let segment = CanonicalSegment::new(vec![replacement_anchor(BASE + 1, hash_at(BASE))]).unwrap();
    let input = RecoveryInput::new(observation, segment, writer.branch()).unwrap();
    writer
        .advance(ObservationRound::Noncanonical, NOW_MS)
        .unwrap();

    let outcome = writer
        .recover(
            &input,
            |recovery| {
                recovery.restore()?;
                let chain = i64::try_from(recovery.chain_id()).unwrap();
                let mut substrate = ChunkSubstrate::lazy(chain);
                substrate.load_market_families(&**recovery, recovery.market_id(), chain)?;
                let assets = substrate.asset_ids();
                let row = substrate
                    .lookup_asset_row("underlying", "0x0000000000000000000000000000000000000001")
                    .map_err(|error| DbError::Decode(error.to_string()))?;
                assert!(row.is_some(), "the restored asset row is seeded");
                Ok::<Vec<i64>, RecoveryApplyError>(assets)
            },
            NOW_MS,
        )
        .unwrap_or_else(|error| panic!("the recovery commits: {error}"));
    assert_eq!(outcome.branch().height(), ancestor);
    let assets = outcome.output();
    assert!(
        assets.contains(&1),
        "the recovery substrate seed holds the restored market asset: {assets:?}"
    );
}

/// The LPRXIO production shape: a checkpoint that predates a chunk which creates
/// identities, retained deltas that name them, a zero-balance deletion, and a
/// recreation whose id must be a NEW identity — replayed from the base to exact
/// relational parity.
#[test]
#[expect(clippy::too_many_lines)]
fn identities_created_after_the_base_replay_to_exact_parity_across_deletion_and_recreation() {
    let dir = TempDir::new().unwrap();
    let path = seed(&dir.path().join("identities.db"));
    let ancestor = BASE + 3;
    let observation = observed(ancestor + 2);
    let (handle, mut writer) = baseline_writer(&path, observation);

    let user = "0x00000000000000000000000000000000000000c1";
    let other = "0x00000000000000000000000000000000000000c2";
    // BASE + 1 interns two users and both position families in one chunk, and
    // the chunk's deltas name every id the interning assigned.
    let users = prepare_identities(&mut writer, &[user, other], &[]);
    let (new_user, transfer_user) = (users[0], users[1]);
    let positions = prepare_identities(
        &mut writer,
        &[],
        &[
            (degenbot_db::ScaledTokenPosition::Collateral, new_user, 1),
            (degenbot_db::ScaledTokenPosition::Debt, new_user, 1),
        ],
    );
    let (collateral, debt) = (positions[0], positions[1]);
    assert!(
        collateral > 1 && debt > 0,
        "fresh identities: collateral {collateral}, debt {debt}"
    );
    commit_block_cleaning(
        &mut writer,
        BASE + 1,
        &[
            delta(
                BASE + 1,
                1,
                None,
                DeltaEffect::ScaledBalance {
                    subject: PositionSubject {
                        position: degenbot_db::ScaledTokenPosition::Collateral,
                        position_id: collateral,
                    },
                    balance_delta: I256::try_from(100_i64).unwrap(),
                    index: U256::from(7_u64),
                },
            ),
            delta(
                BASE + 1,
                2,
                None,
                DeltaEffect::ScaledBalance {
                    subject: PositionSubject {
                        position: degenbot_db::ScaledTokenPosition::Debt,
                        position_id: debt,
                    },
                    balance_delta: I256::try_from(40_i64).unwrap(),
                    index: U256::from(7_u64),
                },
            ),
            delta(
                BASE + 1,
                3,
                None,
                DeltaEffect::StkAaveBalanceObserved {
                    user_id: transfer_user,
                    balance: U256::from(5_u64),
                },
            ),
        ],
        observation,
    );

    // BASE + 2 moves the collateral position back to zero and lets the chunk's
    // cleanup delete it: the deletion half of the id-ambiguity the card fixes.
    commit_block_cleaning(
        &mut writer,
        BASE + 2,
        &[delta(
            BASE + 2,
            1,
            None,
            DeltaEffect::ScaledBalance {
                subject: PositionSubject {
                    position: degenbot_db::ScaledTokenPosition::Collateral,
                    position_id: collateral,
                },
                balance_delta: I256::try_from(-100_i64).unwrap(),
                index: U256::from(8_u64),
            },
        )],
        observation,
    );

    // BASE + 3 recreates the same logical position for the same user and asset:
    // the id must be a new identity, never the deleted one.
    let recreated = prepare_identities(
        &mut writer,
        &[],
        &[
            (degenbot_db::ScaledTokenPosition::Collateral, new_user, 1),
            (
                degenbot_db::ScaledTokenPosition::Collateral,
                transfer_user,
                1,
            ),
        ],
    );
    let (recreated, recipient) = (recreated[0], recreated[1]);
    assert_ne!(
        recreated, collateral,
        "a recreated position is a new logical identity, never the dead id"
    );
    commit_block_cleaning(
        &mut writer,
        BASE + 3,
        &[
            delta(
                BASE + 3,
                1,
                None,
                DeltaEffect::ScaledBalance {
                    subject: PositionSubject {
                        position: degenbot_db::ScaledTokenPosition::Collateral,
                        position_id: recreated,
                    },
                    balance_delta: I256::try_from(25_i64).unwrap(),
                    index: U256::from(9_u64),
                },
            ),
            delta(
                BASE + 3,
                2,
                None,
                DeltaEffect::ScaledTransfer {
                    from: PositionSubject {
                        position: degenbot_db::ScaledTokenPosition::Collateral,
                        position_id: recreated,
                    },
                    to: Some(PositionSubject {
                        position: degenbot_db::ScaledTokenPosition::Collateral,
                        position_id: recipient,
                    }),
                    scaled_amount: U256::from(5_u64),
                    index: U256::from(9_u64),
                },
            ),
        ],
        observation,
    );

    let conn = row(&path);
    let forward = state(&conn);
    let forward_digest = handle
        .market_digest(i64::try_from(CHAIN).unwrap(), Some("market"))
        .unwrap();
    drop(conn);

    let outcome = recover_to(&mut writer, observation, ancestor, 1);
    assert_eq!(outcome.branch().height(), ancestor);
    assert!(outcome.replayed_creations() >= 4, "the creations replay");
    let report = outcome.output();
    assert!(report.creations() >= 4);

    let conn = row(&path);
    assert_eq!(
        state(&conn),
        forward,
        "exact row and surrogate-id parity across deletion and recreation"
    );
    assert_eq!(
        handle
            .market_digest(i64::try_from(CHAIN).unwrap(), Some("market"))
            .unwrap(),
        forward_digest,
        "the ten-relation relational digest is identical"
    );
}

/// A chunk whose preparation is retried after a restart still carries the
/// identities its deltas name: the journal rows survive the process, and the
/// committing frame drains them.
#[test]
fn a_restart_between_preparation_and_commit_keeps_the_creation_evidence() {
    let dir = TempDir::new().unwrap();
    let path = seed(&dir.path().join("restart.db"));
    let ancestor = BASE + 1;
    let observation = observed(ancestor + 2);
    let (_handle, mut writer) = baseline_writer(&path, observation);

    let user = "0x00000000000000000000000000000000000000c3";
    let new_user = prepare_identities(&mut writer, &[user], &[])[0];
    let position = prepare_identities(
        &mut writer,
        &[],
        &[(degenbot_db::ScaledTokenPosition::Collateral, new_user, 1)],
    )[0];

    let frame = BlockFrame::new(MARKET, anchor(BASE + 1)).unwrap();
    let deltas = vec![delta(
        BASE + 1,
        1,
        None,
        DeltaEffect::ScaledBalance {
            subject: PositionSubject {
                position: degenbot_db::ScaledTokenPosition::Collateral,
                position_id: position,
            },
            balance_delta: I256::try_from(30_i64).unwrap(),
            index: U256::from(11_u64),
        },
    )];
    let encodings = deltas
        .iter()
        .map(|delta| CanonicalDeltaEncoding::new(DELTA_ENCODING_VERSION, delta.encode()).unwrap())
        .collect();
    let evidence =
        ContinuousChunkEvidence::new(writer.branch(), frame, encodings, None, observation).unwrap();
    let chunk = writer.chunk(evidence).unwrap();
    let outcome = chunk
        .commit_with(
            |apply| {
                let mut substrate = ChunkSubstrate::lazy(i64::try_from(CHAIN).unwrap());
                apply_canonical_deltas(apply, &deltas, &mut substrate)?;
                substrate.flush_reserve_data_updates(apply)?;
                apply.delete_zero_balance_positions(MARKET)?;
                Ok::<(), DbError>(())
            },
            NOW_MS,
        )
        .unwrap();
    assert!(outcome.committed().is_some());
    drop(writer);

    let conn = row(&path);
    let journaled: Vec<(String, i64)> = {
        let mut statement = conn
            .prepare(
                "SELECT table_name, row_id FROM aave_v3_identity_creations \
                 WHERE market_id = ?1 AND frame_hash IS NOT NULL ORDER BY creation_order ASC",
            )
            .unwrap();
        statement
            .query_map(params![MARKET], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    };
    assert!(
        journaled.contains(&("aave_v3_users".to_string(), new_user)),
        "the frame carries the user its deltas name: {journaled:?}"
    );
    assert!(
        journaled.contains(&("aave_v3_collateral_positions".to_string(), position)),
        "the frame carries the position its deltas name: {journaled:?}"
    );
}

/// The crash+reorg regression (card LPRXIO): a preparation over one branch
/// journals its identities and the process dies before the frame commits; a
/// reorg then replaces the branch. The stale pending creations must never reach
/// a replacement frame's evidence, and the recovered state must equal the
/// canonical one exactly.
#[test]
fn a_crash_after_preparation_leaves_no_stale_creation_on_the_replacement_frame() {
    let dir = TempDir::new().unwrap();
    let path = seed(&dir.path().join("crash-reorg.db"));
    let ancestor = BASE + 3;
    let observation = observed(ancestor + 4);
    let (_handle, mut writer) = baseline_writer(&path, observation);

    let canonical_blocks: Vec<(u64, Vec<CanonicalDelta>)> = vec![
        (
            BASE + 1,
            vec![delta(
                BASE + 1,
                1,
                None,
                DeltaEffect::ScaledBalance {
                    subject: PositionSubject {
                        position: degenbot_db::ScaledTokenPosition::Collateral,
                        position_id: 1,
                    },
                    balance_delta: I256::try_from(5_i64).unwrap(),
                    index: U256::from(9_u64),
                },
            )],
        ),
        (
            BASE + 2,
            vec![delta(
                BASE + 2,
                2,
                None,
                DeltaEffect::Configuration(ConfigurationEffect::GhoDiscountPercentUpdated {
                    user_id: 1,
                    new_discount_percent: 500,
                }),
            )],
        ),
        (
            BASE + 3,
            vec![delta(
                BASE + 3,
                3,
                None,
                DeltaEffect::StkAaveBalanceObserved {
                    user_id: 1,
                    balance: U256::from(42_u64),
                },
            )],
        ),
    ];
    for (number, deltas) in &canonical_blocks {
        commit_block(&mut writer, *number, deltas, observation);
    }
    let expected = state(&row(&path));

    for number in ancestor + 1..=ancestor + 2 {
        commit_block(
            &mut writer,
            number,
            &[delta(
                number,
                1,
                None,
                DeltaEffect::Configuration(ConfigurationEffect::UserEModeSet {
                    user_id: 1,
                    e_mode: 1,
                }),
            )],
            observation,
        );
    }
    let residue_user = "0x00000000000000000000000000000000000000c5";
    prepare_identities(&mut writer, &[residue_user], &[]);
    assert_eq!(
        pending_creations(&path),
        1,
        "the crashed preparation left its creation pending"
    );

    writer
        .advance(
            ObservationRound::Canonical(
                CanonicalRound::new(observation, i64::try_from(ancestor + 2).unwrap()).unwrap(),
            ),
            NOW_MS,
        )
        .unwrap();
    recover_to(&mut writer, observation, ancestor, 3);

    assert_eq!(
        pending_creations(&path),
        0,
        "no stale pending creation reaches a replacement frame"
    );
    assert_eq!(
        state(&row(&path)),
        expected,
        "the reorg's recovered state is the canonical one exactly"
    );
}

/// A retained span whose creation evidence cannot name one logical row refuses
/// before it writes, and the whole recovery rolls back: rows, evidence, cursors,
/// and the run record stay exactly as they were.
#[test]
fn an_ambiguous_creation_refuses_and_rolls_the_whole_recovery_back() {
    let dir = TempDir::new().unwrap();
    let path = seed(&dir.path().join("ambiguous.db"));
    let ancestor = BASE + 1;
    let observation = observed(ancestor + 2);
    let (_handle, mut writer) = baseline_writer(&path, observation);
    commit_block(
        &mut writer,
        BASE + 1,
        &[delta(
            BASE + 1,
            1,
            None,
            DeltaEffect::GhoRefreshDiscount { position_id: 1 },
        )],
        observation,
    );
    let before = state(&row(&path));
    let before_branch = branch(&row(&path));

    let conn = row(&path);
    conn.execute(
        "INSERT INTO aave_v3_identity_creations \
             (market_id, creation_order, table_name, row_id, row_encoding, branch_parent, frame_hash) \
         VALUES (?1, 0, 'aave_v3_users', 999, ?2, ?3, ?4)",
        params![
            MARKET,
            r#"{"encoding":"aave.identity-creation/v1","row":[999,1,"0x00000000000000000000000000000000000000a1",0,0,null,null,"0"]}"#,
            rendered(hash_at(BASE)),
            rendered(hash_at(BASE + 1)),
        ],
    )
    .unwrap();
    drop(conn);

    let anchors = vec![replacement_anchor(BASE + 2, hash_at(BASE + 1))];
    let segment = CanonicalSegment::new(anchors).unwrap();
    let input = RecoveryInput::new(observation, segment, writer.branch()).unwrap();
    writer
        .advance(ObservationRound::Noncanonical, NOW_MS)
        .unwrap();
    let error = writer
        .recover(&input, apply_continuous_recovery, NOW_MS)
        .unwrap_err();
    assert!(
        matches!(
            error,
            RecoveryError::Apply(RecoveryApplyError::Apply(DbError::IdentityAmbiguity { .. }))
        ),
        "the ambiguous identity is a typed refusal, not a write of the wrong row: {error}"
    );

    let conn = row(&path);
    assert_eq!(state(&conn), before, "the failed recovery wrote no row");
    assert_eq!(branch(&conn), before_branch, "the branch cursor stands");
    let lifecycle: String = conn
        .query_row(
            "SELECT lifecycle FROM updater_run_registry WHERE projection_key = ?1",
            params!["aave-market:1"],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(lifecycle, "recovering", "the run is left recovering");
}

/// A retained delta from the vocabulary before the identity cut-over is refused
/// with the typed reset outcome: its ids cannot name one logical row, so it is
/// never replayed under old assumptions.
#[test]
fn a_retained_pre_identity_delta_is_refused_with_the_typed_reset_outcome() {
    let dir = TempDir::new().unwrap();
    let path = seed(&dir.path().join("retired-version.db"));
    let ancestor = BASE + 1;
    let observation = observed(ancestor + 2);
    let (_handle, mut writer) = baseline_writer(&path, observation);
    commit_block(
        &mut writer,
        BASE + 1,
        &[delta(
            BASE + 1,
            1,
            None,
            DeltaEffect::GhoRefreshDiscount { position_id: 1 },
        )],
        observation,
    );

    let conn = row(&path);
    conn.execute(
        "UPDATE aave_v3_continuous_deltas SET encoding_version = 'aave.canonical-delta/v1' \
         WHERE market_id = ?1",
        params![MARKET],
    )
    .unwrap();
    drop(conn);

    let anchors = vec![replacement_anchor(BASE + 2, hash_at(BASE + 1))];
    let segment = CanonicalSegment::new(anchors).unwrap();
    let input = RecoveryInput::new(observation, segment, writer.branch()).unwrap();
    writer
        .advance(ObservationRound::Noncanonical, NOW_MS)
        .unwrap();
    let error = writer
        .recover(&input, apply_continuous_recovery, NOW_MS)
        .unwrap_err();
    assert!(
        matches!(
            error,
            RecoveryError::Apply(RecoveryApplyError::Decode(
                ProjectionError::DeltaEncodingVersion { .. }
            ))
        ),
        "{error}"
    );
    assert_eq!(
        error.stop_reason(),
        StopReason::ResetRequired,
        "a retired vocabulary is the typed reset outcome"
    );
}

/// A fault in the middle of a replay rolls the whole recovery back: the rows the
/// replay had already recreated — and the base its restore deleted — are all
/// back exactly as they were when the transaction drops.
#[test]
fn a_replay_fault_rolls_back_every_row_it_already_wrote() {
    let dir = TempDir::new().unwrap();
    let path = seed(&dir.path().join("fault.db"));
    let ancestor = BASE + 1;
    let observation = observed(ancestor + 2);
    let (_handle, mut writer) = baseline_writer(&path, observation);

    let user = "0x00000000000000000000000000000000000000c4";
    let new_user = prepare_identities(&mut writer, &[user], &[])[0];
    let position = prepare_identities(
        &mut writer,
        &[],
        &[(degenbot_db::ScaledTokenPosition::Collateral, new_user, 1)],
    )[0];
    commit_block_cleaning(
        &mut writer,
        BASE + 1,
        &[delta(
            BASE + 1,
            1,
            None,
            DeltaEffect::ScaledBalance {
                subject: PositionSubject {
                    position: degenbot_db::ScaledTokenPosition::Collateral,
                    position_id: position,
                },
                balance_delta: I256::try_from(30_i64).unwrap(),
                index: U256::from(11_u64),
            },
        )],
        observation,
    );
    let before = state(&row(&path));

    let conn = row(&path);
    let faulted = delta(
        BASE + 1,
        1,
        None,
        DeltaEffect::DebtPositionReset {
            position_id: 4242,
            index: U256::from(11_u64),
        },
    );
    conn.execute(
        "UPDATE aave_v3_continuous_deltas SET delta_encoding = ?2 WHERE market_id = ?1",
        params![MARKET, faulted.encode()],
    )
    .unwrap();
    drop(conn);

    let anchors = vec![replacement_anchor(BASE + 2, hash_at(BASE + 1))];
    let segment = CanonicalSegment::new(anchors).unwrap();
    let input = RecoveryInput::new(observation, segment, writer.branch()).unwrap();
    writer
        .advance(ObservationRound::Noncanonical, NOW_MS)
        .unwrap();
    let error = writer
        .recover(&input, apply_continuous_recovery, NOW_MS)
        .unwrap_err();
    assert!(
        matches!(
            error,
            RecoveryError::Apply(RecoveryApplyError::Apply(DbError::MissingRow(_)))
        ),
        "{error}"
    );
    assert_eq!(
        state(&row(&path)),
        before,
        "the replayed creations and the restore are rolled back with the fault"
    );
}

/// Every identity-bearing canonical delta applied over identities the window
/// itself created, replayed from the base to exact parity: positions, users,
/// configs, asset configs, e-mode categories, contracts, and the asset a
/// `ReserveInitialized` creates mid-apply.
#[test]
#[expect(clippy::too_many_lines)]
fn every_identity_bearing_delta_type_replays_over_rows_the_window_created() {
    let dir = TempDir::new().unwrap();
    let path = seed(&dir.path().join("vocabulary.db"));
    let ancestor = BASE + 1;
    let observation = observed(ancestor + 2);
    let (_handle, mut writer) = baseline_writer(&path, observation);

    let user = "0x00000000000000000000000000000000000000c5";
    let other = "0x00000000000000000000000000000000000000c6";
    let users = prepare_identities(&mut writer, &[user, other], &[]);
    let (new_user, other_user) = (users[0], users[1]);
    let positions = prepare_identities(
        &mut writer,
        &[],
        &[
            (degenbot_db::ScaledTokenPosition::Collateral, new_user, 1),
            (degenbot_db::ScaledTokenPosition::Debt, new_user, 1),
        ],
    );
    let (collateral, debt) = (positions[0], positions[1]);

    // The reserve the window initializes owns three token rows the fixture
    // states, so the apply's asset creation is a creation of THIS window.
    {
        let conn = row(&path);
        conn.execute_batch(
            "INSERT INTO erc20_tokens (id, chain, address, name, symbol, decimals) VALUES \
               (5, 1, '0x0000000000000000000000000000000000000005', 'Other', 'OTH2', 18), \
               (6, 1, '0x0000000000000000000000000000000000000006', 'Aave Other', 'aOTH2', 18), \
               (7, 1, '0x0000000000000000000000000000000000000007', 'Debt Other', 'vOTH2', 18); \
             INSERT INTO aave_gho_tokens (id, token_id) VALUES (1, 4);",
        )
        .unwrap();
    }
    let new_asset = 2;

    let contract = ConfigurationEffect::ContractInserted {
        market_id: MARKET,
        name: "POOL".to_string(),
        address: "0x00000000000000000000000000000000000000d1".to_string(),
        revision: Some(3),
    };
    let deltas = vec![
        delta(
            BASE + 1,
            1,
            Some(contract_generation()),
            DeltaEffect::Configuration(contract.clone()),
        ),
        delta(
            BASE + 1,
            2,
            Some(contract_generation()),
            DeltaEffect::Configuration(ConfigurationEffect::ReserveInitialized {
                market_id: MARKET,
                underlying_asset_id: 5,
                a_token_id: 6,
                a_token_revision: 1,
                v_token_id: 7,
                v_token_revision: 1,
                price_source: Some("0x00000000000000000000000000000000000000d2".to_string()),
                gho_link_token_id: None,
            }),
        ),
        delta(
            BASE + 1,
            3,
            None,
            DeltaEffect::Configuration(ConfigurationEffect::EModeCategoryAdded {
                market_id: MARKET,
                category_id: 1,
                ltv: 9000,
                liquidation_threshold: 9500,
                liquidation_bonus: 10100,
                price_source: Some("0x00000000000000000000000000000000000000d3".to_string()),
                label: "stable".to_string(),
            }),
        ),
        delta(
            BASE + 1,
            4,
            None,
            DeltaEffect::Configuration(ConfigurationEffect::CollateralConfigurationChanged {
                asset_id: new_asset,
                config_bitmap: U256::from(1_u64),
            }),
        ),
        delta(
            BASE + 1,
            5,
            None,
            DeltaEffect::Configuration(ConfigurationEffect::EModeAssetCategoryChanged {
                asset_id: new_asset,
                new_category_id: 1,
            }),
        ),
        delta(
            BASE + 1,
            6,
            None,
            DeltaEffect::Configuration(ConfigurationEffect::AssetCollateralInEModeChanged {
                asset_id: new_asset,
                category_id: 1,
                is_collateral: true,
            }),
        ),
        delta(
            BASE + 1,
            7,
            None,
            DeltaEffect::Configuration(ConfigurationEffect::ReserveUsedAsCollateral {
                user_id: new_user,
                asset_id: new_asset,
                enabled: true,
            }),
        ),
        delta(
            BASE + 1,
            8,
            None,
            DeltaEffect::Configuration(ConfigurationEffect::UserEModeSet {
                user_id: new_user,
                e_mode: 1,
            }),
        ),
        delta(
            BASE + 1,
            9,
            None,
            DeltaEffect::Configuration(ConfigurationEffect::PriceOracleUpdated {
                market_id: MARKET,
                new_oracle_address: "0x00000000000000000000000000000000000000d4".to_string(),
            }),
        ),
        delta(
            BASE + 1,
            10,
            None,
            DeltaEffect::Configuration(ConfigurationEffect::AssetSourceUpdated {
                asset_id: new_asset,
                source_address: "0x00000000000000000000000000000000000000d5".to_string(),
            }),
        ),
        delta(
            BASE + 1,
            11,
            None,
            DeltaEffect::Configuration(ConfigurationEffect::ReserveDataUpdated {
                asset_id: new_asset,
                liquidity_rate: U256::from(21_u64),
                variable_borrow_rate: U256::from(22_u64),
                liquidity_index: U256::from(23_u64),
                variable_borrow_index: U256::from(24_u64),
                block_number: BASE + 1,
            }),
        ),
        delta(
            BASE + 1,
            12,
            None,
            DeltaEffect::Configuration(ConfigurationEffect::GhoDiscountPercentUpdated {
                user_id: new_user,
                new_discount_percent: 300,
            }),
        ),
        delta(
            BASE + 1,
            13,
            None,
            DeltaEffect::Configuration(ConfigurationEffect::GhoDiscountRateStrategyUpdated {
                gho_token_id: 1,
                new_strategy: Some("0x00000000000000000000000000000000000000d6".to_string()),
            }),
        ),
        delta(
            BASE + 1,
            14,
            None,
            DeltaEffect::Configuration(ConfigurationEffect::GhoDiscountTokenUpdated {
                gho_token_id: 1,
                new_discount_token: Some("0x00000000000000000000000000000000000000d7".to_string()),
            }),
        ),
        delta(
            BASE + 1,
            15,
            None,
            DeltaEffect::Configuration(ConfigurationEffect::StkAaveTransfer {
                from_user_id: None,
                to_user_id: Some(new_user),
                amount: U256::from(9_u64),
            }),
        ),
        delta(
            BASE + 1,
            16,
            None,
            DeltaEffect::Configuration(ConfigurationEffect::RewardsClaimed {
                user_id: new_user,
                reward_token_id: 4,
                claimer_id: other_user,
                claimed_amount: U256::from(2_u64),
            }),
        ),
        delta(
            BASE + 1,
            17,
            Some(GenerationRef::activated_at(
                GenerationEntity::ScaledToken {
                    asset_id: new_asset,
                    position: degenbot_db::ScaledTokenPosition::Collateral,
                },
                Some(2),
                source_at(BASE + 1, 17),
            )),
            DeltaEffect::Configuration(ConfigurationEffect::Upgraded {
                asset_id: new_asset,
                market_id: MARKET,
                is_a_token: true,
                new_revision: 2,
                deprecated_gho_token_id: None,
            }),
        ),
        delta(
            BASE + 1,
            18,
            Some(contract_generation()),
            DeltaEffect::Configuration(ConfigurationEffect::ContractRevisionUpdated {
                market_id: MARKET,
                contract_name: "POOL".to_string(),
                new_revision: 4,
            }),
        ),
        delta(
            BASE + 1,
            19,
            None,
            DeltaEffect::Configuration(ConfigurationEffect::PoolDataProviderUpdated {
                market_id: MARKET,
                old_address: None,
                new_address: "0x00000000000000000000000000000000000000d8".to_string(),
            }),
        ),
        delta(
            BASE + 1,
            20,
            None,
            DeltaEffect::Configuration(ConfigurationEffect::PoolDataProviderUpdated {
                market_id: MARKET,
                old_address: Some("0x00000000000000000000000000000000000000d8".to_string()),
                new_address: "0x00000000000000000000000000000000000000d9".to_string(),
            }),
        ),
        delta(
            BASE + 1,
            21,
            None,
            DeltaEffect::Configuration(ConfigurationEffect::ContractAddressChanged {
                market_id: MARKET,
                name: "POOL".to_string(),
                old_address: "0x00000000000000000000000000000000000000d1".to_string(),
                new_address: "0x00000000000000000000000000000000000000da".to_string(),
            }),
        ),
        delta(
            BASE + 1,
            22,
            None,
            DeltaEffect::ScaledBalance {
                subject: PositionSubject {
                    position: degenbot_db::ScaledTokenPosition::Collateral,
                    position_id: collateral,
                },
                balance_delta: I256::try_from(50_i64).unwrap(),
                index: U256::from(12_u64),
            },
        ),
        delta(
            BASE + 1,
            23,
            None,
            DeltaEffect::ScaledBalance {
                subject: PositionSubject {
                    position: degenbot_db::ScaledTokenPosition::Debt,
                    position_id: debt,
                },
                balance_delta: I256::try_from(20_i64).unwrap(),
                index: U256::from(12_u64),
            },
        ),
        delta(
            BASE + 1,
            24,
            None,
            DeltaEffect::ScaledTransfer {
                from: PositionSubject {
                    position: degenbot_db::ScaledTokenPosition::Collateral,
                    position_id: collateral,
                },
                to: None,
                scaled_amount: U256::from(5_u64),
                index: U256::from(12_u64),
            },
        ),
        delta(
            BASE + 1,
            25,
            None,
            DeltaEffect::DebtPositionReset {
                position_id: debt,
                index: U256::from(12_u64),
            },
        ),
        delta(
            BASE + 1,
            26,
            None,
            DeltaEffect::GhoRefreshDiscount { position_id: debt },
        ),
        delta(
            BASE + 1,
            27,
            None,
            DeltaEffect::StkAaveBalanceObserved {
                user_id: other_user,
                balance: U256::from(7_u64),
            },
        ),
        delta(
            BASE + 1,
            28,
            None,
            DeltaEffect::GhoDiscountRefreshed {
                user_id: other_user,
                gho_discount: 125,
            },
        ),
    ];
    commit_block_cleaning(&mut writer, BASE + 1, &deltas, observation);

    let conn = row(&path);
    let forward = state(&conn);
    let forward_digest = handle_digest(&path);
    drop(conn);

    let outcome = recover_to(&mut writer, observation, ancestor, 1);
    let report = outcome.output();
    assert_eq!(report.deltas(), deltas.len());
    assert_eq!(report.writes().scaled_balance, 2);
    assert_eq!(report.writes().scaled_transfer, 1);
    assert_eq!(report.writes().debt_position_reset, 1);
    assert_eq!(report.writes().gho_refresh_discount, 1);
    assert_eq!(report.writes().stk_aave_balance_observed, 1);
    assert_eq!(report.writes().gho_discount_refreshed, 1);
    assert_eq!(report.writes().collateral_configuration_changed, 1);
    assert_eq!(report.writes().e_mode_category_added, 1);
    assert_eq!(report.writes().e_mode_asset_category_changed, 1);
    assert_eq!(report.writes().asset_collateral_in_emode_changed, 1);
    assert_eq!(report.writes().reserve_used_as_collateral, 1);
    assert_eq!(report.writes().user_e_mode_set, 1);
    assert_eq!(report.writes().price_oracle_updated, 1);
    assert_eq!(report.writes().asset_source_updated, 1);
    assert_eq!(report.writes().reserve_data_updated, 1);
    assert_eq!(report.writes().reserve_initialized, 1);
    assert_eq!(report.writes().gho_discount_percent_updated, 1);
    assert_eq!(report.writes().gho_discount_rate_strategy_updated, 1);
    assert_eq!(report.writes().gho_discount_token_updated, 1);
    assert_eq!(report.writes().stk_aave_transfer, 1);
    assert_eq!(report.writes().rewards_claimed, 1);
    assert_eq!(report.writes().upgraded, 1);
    assert_eq!(report.writes().contract_revision_updated, 1);
    assert_eq!(report.writes().pool_data_provider_updated, 2);
    assert_eq!(report.writes().contract_inserted, 1);
    assert_eq!(report.writes().contract_address_changed, 1);

    let conn = row(&path);
    assert_eq!(
        state(&conn),
        forward,
        "every identity-bearing delta replays to exact parity"
    );
    assert_eq!(
        handle_digest(&path),
        forward_digest,
        "the ten-relation relational digest is identical"
    );
}

/// The market digest over the opened database, as the completed-market record
/// computes it.
fn handle_digest(path: &std::path::Path) -> degenbot_db::MarketDigest {
    let handle = AaveUpdaterDb::open(path).unwrap().0;
    handle
        .market_digest(i64::try_from(CHAIN).unwrap(), Some("market"))
        .unwrap()
}

#[test]
fn a_malformed_retained_delta_refuses_before_the_restore() {
    let dir = TempDir::new().unwrap();
    let path = seed(&dir.path().join("malformed.db"));
    let ancestor = BASE + 1;
    let observation = observed(ancestor + 2);
    let handle = AaveUpdaterDb::open(&path).unwrap().0;
    let registry = RunRegistry::new(&path).unwrap();
    let projection = ProjectionId::aave_market(&path, MARKET).unwrap();
    let guard = ProjectionWriterGuard::acquire(&path, &[projection]).unwrap();
    let starting = StartingWriter::acquire(&handle, &registry, guard, &request()).unwrap();
    let startup =
        StartupObservation::new(observation, anchor(FINALIZED), ResumeVerdict::Canonical).unwrap();
    let StartupOutcome::CatchUp(catch_up) = starting.start(startup, NOW_MS).unwrap() else {
        panic!("the forward cursor at its finalized block catches up");
    };
    let mut writer = catch_up.finish_baseline(NOW_MS).unwrap();
    writer
        .advance(
            ObservationRound::Canonical(
                CanonicalRound::new(observation, i64::try_from(BASE).unwrap()).unwrap(),
            ),
            NOW_MS,
        )
        .unwrap();
    let delta = delta(
        BASE + 1,
        1,
        None,
        DeltaEffect::Configuration(ConfigurationEffect::UserEModeSet {
            user_id: 1,
            e_mode: 1,
        }),
    );
    commit_block(
        &mut writer,
        BASE + 1,
        std::slice::from_ref(&delta),
        observation,
    );
    // Corrupt the retained encoding after the commit: the replay decoder must
    // refuse it before the checkpoint restore writes anything.
    {
        let conn = row(&path);
        conn.execute(
            "UPDATE aave_v3_continuous_deltas SET delta_encoding = 'garbage' \
             WHERE market_id = ?1 AND frame_hash = ?2",
            params![MARKET, rendered(hash_at(BASE + 1))],
        )
        .unwrap();
    }
    writer
        .advance(ObservationRound::Noncanonical, NOW_MS)
        .unwrap();
    let before = state(&row(&path));
    let segment =
        CanonicalSegment::new(vec![replacement_anchor(ancestor + 1, hash_at(ancestor))]).unwrap();
    let input = RecoveryInput::new(observation, segment, writer.branch()).unwrap();
    let error = writer
        .recover(&input, apply_continuous_recovery, NOW_MS)
        .unwrap_err();
    assert!(
        matches!(error, RecoveryError::Apply(RecoveryApplyError::Decode(_))),
        "{error:?}"
    );
    assert_eq!(
        state(&row(&path)),
        before,
        "nothing was restored or replayed"
    );
    assert_eq!(
        writer.branch().height(),
        ancestor,
        "the writer keeps its branch"
    );
}

#[test]
#[expect(clippy::too_many_lines)]
fn a_cross_block_generation_is_reseeded_and_retained_as_seed() {
    let dir = TempDir::new().unwrap();
    let path = seed(&dir.path().join("reseed.db"));
    let observation = observed(BASE + 2);
    let handle = AaveUpdaterDb::open(&path).unwrap().0;
    let registry = RunRegistry::new(&path).unwrap();
    let projection = ProjectionId::aave_market(&path, MARKET).unwrap();
    let guard = ProjectionWriterGuard::acquire(&path, &[projection]).unwrap();
    let starting = StartingWriter::acquire(&handle, &registry, guard, &request()).unwrap();
    let startup =
        StartupObservation::new(observation, anchor(FINALIZED), ResumeVerdict::Canonical).unwrap();
    let StartupOutcome::CatchUp(catch_up) = starting.start(startup, NOW_MS).unwrap() else {
        panic!("the forward cursor at its finalized block catches up");
    };
    let mut writer = catch_up.finish_baseline(NOW_MS).unwrap();
    writer
        .advance(
            ObservationRound::Canonical(
                CanonicalRound::new(observation, i64::try_from(BASE).unwrap()).unwrap(),
            ),
            NOW_MS,
        )
        .unwrap();

    let chain = i64::try_from(CHAIN).unwrap();
    let entity = GenerationEntity::ScaledToken {
        asset_id: 1,
        position: degenbot_db::ScaledTokenPosition::Collateral,
    };
    let activation = source_at(BASE + 1, 1);
    let upgrade = ConfigurationEffect::Upgraded {
        asset_id: 1,
        market_id: MARKET,
        is_a_token: true,
        new_revision: 2,
        deprecated_gho_token_id: None,
    };
    let generation = upgrade
        .generation(chain, activation)
        .unwrap()
        .expect("an upgrade activates its scaled-token generation");
    assert_eq!(
        generation.activation(),
        GenerationActivation::Event(activation)
    );
    let upgrade_delta = delta(
        BASE + 1,
        1,
        Some(generation),
        DeltaEffect::Configuration(upgrade),
    );
    commit_block(
        &mut writer,
        BASE + 1,
        std::slice::from_ref(&upgrade_delta),
        observation,
    );

    let seeded = writer
        .prepare(|transaction| {
            let mut substrate = ChunkSubstrate::lazy(chain);
            substrate.load_market_families(transaction, MARKET, chain)?;
            let mut view = ProjectionView::new();
            substrate.observe_seed_generations(&mut view, MARKET, chain);
            Ok::<_, DbError>(view.generation(entity))
        })
        .unwrap()
        .expect("the committed revision seeds the generation");
    assert_eq!(seeded, GenerationRef::new(entity, 2));
    assert_eq!(seeded.activation(), GenerationActivation::Seed);

    let operation = delta(BASE + 2, 2, Some(seeded), scaled(1, 3, 13));
    commit_block(
        &mut writer,
        BASE + 2,
        std::slice::from_ref(&operation),
        observation,
    );

    let conn = row(&path);
    let retained = |at: u64| -> (String, String) {
        conn.query_row(
            "SELECT encoding_version, delta_encoding FROM aave_v3_continuous_deltas \
             WHERE market_id = ?1 AND frame_hash = ?2 AND delta_sequence = 0",
            params![MARKET, rendered(hash_at(at))],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap()
    };

    let (version, event_encoding) = retained(BASE + 1);
    let event_decoded = CanonicalDelta::decode_continuous(&ContinuousDeltaRow {
        market_id: MARKET,
        frame: anchor(BASE + 1),
        encoding_version: &version,
        encoding: &event_encoding,
    })
    .unwrap();
    assert_eq!(event_decoded, upgrade_delta);
    assert_eq!(
        event_decoded.generation().map(|held| held.activation()),
        Some(GenerationActivation::Event(activation)),
        "the activating block journals its own event position"
    );

    let (version, seed_encoding) = retained(BASE + 2);
    assert!(
        seed_encoding.contains("activated=seed"),
        "the later block reseeds from committed state: {seed_encoding}"
    );
    let seed_decoded = CanonicalDelta::decode_continuous(&ContinuousDeltaRow {
        market_id: MARKET,
        frame: anchor(BASE + 2),
        encoding_version: &version,
        encoding: &seed_encoding,
    })
    .unwrap();
    assert_eq!(seed_decoded, operation);
    assert_eq!(
        seed_decoded.generation().map(|held| held.activation()),
        Some(GenerationActivation::Seed),
        "the operation reads the generation as a seed, not the earlier activation"
    );
}
