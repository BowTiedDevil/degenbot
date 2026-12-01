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
    BlockFrame, CanonicalDeltaEncoding, CanonicalRound, CanonicalSegment, ContinuousChunkEvidence,
    ContinuousWriter, Mode, ObservationRound, ProjectionId, ProjectionWriterGuard, RecoveryError,
    RecoveryInput, ResumeVerdict, RunRegistry, RunStart, StartingWriter, StartupObservation,
    StartupOutcome,
};
use degenbot_db::{create_new_database, AaveUpdaterDb, DbError};
use degenbot_rpc::observation::AlloyObservationProvider;
use rusqlite::{params, Connection};
use tempfile::TempDir;

use super::*;
use crate::projection::{
    CanonicalDelta, ConfigurationEffect, ContinuousDeltaRow, ContractRole, DeltaEffect,
    GenerationActivation, GenerationEntity, GenerationRef, PositionSubject, ProjectionView,
    DELTA_ENCODING_VERSION,
};
use crate::updater::run::apply::apply_canonical_deltas;
use crate::updater::run::substrate::ChunkSubstrate;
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

const TABLES: [&str; 6] = [
    "aave_v3_assets",
    "aave_v3_users",
    "aave_v3_collateral_positions",
    "aave_v3_asset_configs",
    "aave_v3_contracts",
    "erc20_tokens",
];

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

fn state(conn: &Connection) -> Vec<(String, Vec<String>)> {
    TABLES
        .iter()
        .map(|table| ((*table).to_string(), dump(conn, table)))
        .collect()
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
