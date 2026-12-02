//! Red-first acceptance for the forward-only Aave backfill driver (ADR-111
//! D1-D4/D7/D8, ADR-112 D5).
//!
//! Every test drives the driver's real provider path (a real [`AlloyProvider`]
//! over an alloy `Transport`, exactly as production builds it) against a real
//! file-backed SQLite database created by the production head: the market cursor
//! triple and the run registry come from that schema, and the activation and reset
//! arms run the production functions themselves. Only the node's answers are
//! scripted.

#![expect(clippy::unwrap_used, clippy::panic)]

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use alloy::network::Ethereum;
use alloy::primitives::{Address, Bytes, B256, U256};
use alloy::providers::{Provider, ProviderBuilder};
use alloy::rpc::client::ClientBuilder;
use degenbot_core::address_utils::address_to_checksum_string;
use degenbot_core::canonical_head::ChainAnchor;
use degenbot_core::errors::ProviderError;
use degenbot_db::fixture::FixtureDb;
use degenbot_db::sync::{
    AbandonedError, BaselineError, ChunkRefusal, CoverageError, CursorOrigin, DriverError,
    EvidenceError, Lifecycle, ProjectionId, PruneError, RecordOrigin, RecoveryError,
    RecoveryPlanError, RefusedRequest, RoundRefusal, RunRecord, RunRegistry, StopReason, SyncError,
    TerminalDisposition, WriterError,
};
use degenbot_db::AaveUpdaterDb;
use degenbot_db::DbError;
use degenbot_rpc::block_target::{BlockTargetError, BlockTargetRequest, DEFAULT_REORG_HORIZON};
use rusqlite::{params, Connection};
use tempfile::TempDir;

use super::*;
use crate::updater::run::RecoveryApplyError;
use crate::updater::test_chain::{Answer, ScriptedChain, TagAnswer};
use crate::updater::{AaveChunkProgress, NoProgress};

const MARKET_ID: i64 = 1;
const CHAIN: i64 = 1;

/// The first block a cold-boot run processes: the deployment block itself, one
/// past the parent block the activation row is stamped with.
const DEPLOY_BLOCK: u64 = 16_291_071;

/// The stored cursor height an unknown/continuous fixture carries (the
/// activation stamp), stated as plain SQL digits.
const STAMPED_HEIGHT: i64 = 16_291_060;

const POOL: Address = Address::repeat_byte(0x11);
const CONFIGURATOR: Address = Address::repeat_byte(0x22);
const ADDRESS_PROVIDER: Address = Address::repeat_byte(0x33);
const ORACLE: Address = Address::repeat_byte(0x44);
const STK_AAVE: Address = Address::repeat_byte(0x55);
const USER: Address = Address::repeat_byte(0x66);

/// The tag heights every run observes: far enough above the processed window that
/// the horizon-bounded ceiling never refuses an ordinary target.
const HEAD_BLOCK: u64 = 16_300_000;

/// The cursor state one fixture market starts from.
#[derive(Debug, Clone, Copy)]
enum Cursor {
    ColdBoot,
    Forward { height: u64, hash: B256 },
    Unknown,
    Continuous,
}

/// A real file-backed post-cutover database.
struct Fixture {
    db: FixtureDb,
    path: PathBuf,
    _dir: TempDir,
}

impl Fixture {
    fn create(name: &str, cursor: Cursor) -> Self {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join(name);
        let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
        {
            let conn = db.lock();
            conn.execute(
                "INSERT INTO aave_v3_markets (id, chain_id, name, active, last_update_block) \
                 VALUES (?1, ?2, 'market', 1, NULL)",
                params![MARKET_ID, CHAIN],
            )
            .unwrap();
            for (name, address) in [
                ("POOL", POOL),
                ("POOL_CONFIGURATOR", CONFIGURATOR),
                ("POOL_ADDRESS_PROVIDER", ADDRESS_PROVIDER),
                ("PRICE_ORACLE", ORACLE),
            ] {
                FixtureDb::apply_contract_inserted_if_absent_on_conn(
                    &conn,
                    MARKET_ID,
                    name,
                    &address_to_checksum_string(&address),
                    Some(1),
                )
                .unwrap();
            }
            match cursor {
                Cursor::ColdBoot => {
                    // A cold-boot row carries NO numeric claim: its start is the
                    // deployment block, and it claims no completeness.
                    conn.execute(
                        "UPDATE aave_v3_markets SET last_update_block = NULL, \
                         cursor_origin = 'cold_boot' WHERE id = ?1",
                        params![MARKET_ID],
                    )
                    .unwrap();
                }
                Cursor::Forward { height, hash } => {
                    conn.execute(
                        "UPDATE aave_v3_markets SET last_update_block = ?2, \
                         last_update_block_hash = ?3, cursor_origin = 'forward' WHERE id = ?1",
                        params![
                            MARKET_ID,
                            i64::try_from(height).unwrap(),
                            alloy::hex::encode_prefixed(hash)
                        ],
                    )
                    .unwrap();
                }
                Cursor::Unknown => {
                    conn.execute(
                        "UPDATE aave_v3_markets SET last_update_block = ?2, \
                         cursor_origin = 'unknown' WHERE id = ?1",
                        params![MARKET_ID, STAMPED_HEIGHT],
                    )
                    .unwrap();
                }
                Cursor::Continuous => {
                    conn.execute(
                        "UPDATE aave_v3_markets SET last_update_block = ?2, \
                         last_update_block_hash = ?3, cursor_origin = 'continuous' \
                         WHERE id = ?1",
                        params![
                            MARKET_ID,
                            STAMPED_HEIGHT,
                            alloy::hex::encode_prefixed(hash_at(
                                u64::try_from(STAMPED_HEIGHT).unwrap()
                            ))
                        ],
                    )
                    .unwrap();
                }
            }
        }
        Self {
            db,
            path,
            _dir: dir,
        }
    }

    /// Add the GHO row and one user whose stored stkAAVE balance the market-wide
    /// verification compares against the chain.
    fn with_stk_aave_user(self, stored: u64) -> Self {
        {
            let conn = self.db.lock();
            let token_id = FixtureDb::get_or_create_erc20_token_on_conn(
                &conn,
                CHAIN,
                &address_to_checksum_string(&STK_AAVE),
                None,
                None,
                None,
            )
            .unwrap();
            conn.execute(
                "INSERT INTO aave_gho_tokens (id, token_id, v_token_id, v_gho_discount_token) \
                 VALUES (1, ?1, NULL, ?2)",
                params![token_id, address_to_checksum_string(&STK_AAVE)],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO aave_v3_users (market_id, address, e_mode, gho_discount, \
                 stk_aave_balance, isolation_mode_debt) VALUES (?1, ?2, 0, 0, ?3, '0')",
                params![
                    MARKET_ID,
                    address_to_checksum_string(&USER),
                    i64::try_from(stored).unwrap()
                ],
            )
            .unwrap();
        }
        self
    }

    fn projection(&self) -> ProjectionId {
        ProjectionId::aave_market(&self.path, MARKET_ID).unwrap()
    }

    fn cursor_row(&self) -> (Option<i64>, Option<String>, String) {
        let conn = self.db.lock();
        conn.query_row(
            "SELECT last_update_block, last_update_block_hash, cursor_origin \
             FROM aave_v3_markets WHERE id = ?1",
            params![MARKET_ID],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap()
    }

    fn record(&self) -> Option<RunRecord> {
        let registry = RunRegistry::new(&self.path).unwrap();
        let conn = self.db.lock();
        registry.load(&conn, &self.projection()).unwrap()
    }
}

fn hash_at(number: u64) -> B256 {
    B256::from(U256::from(number))
}

/// The `eth_chainId` observations a run issued: the wire's own count, not a
/// cache-internal one.
fn chain_id_reads(chain: &ScriptedChain) -> usize {
    chain
        .issued()
        .iter()
        .filter(|issued| issued.method == "eth_chainId")
        .count()
}

/// The scripted chain every run reads: the tag heights above the processed
/// window and a coherent header identity across it.
fn chain(over: u64) -> ScriptedChain {
    ScriptedChain::new()
        .head(HEAD_BLOCK, HEAD_BLOCK)
        .headers_over(0, over)
}

/// The erased provider the target API resolves over: the production wiring over
/// the scripted transport.
fn provider(chain: &ScriptedChain) -> Arc<dyn Provider<Ethereum>> {
    let client = ClientBuilder::default().transport(chain.clone(), true);
    Arc::new(ProviderBuilder::new().connect_client(client).erased())
}

fn spec(
    provider: Arc<dyn Provider<Ethereum>>,
    target: u64,
    verify: VerifyPolicy,
    cancel: bool,
) -> BackfillSpec {
    BackfillSpec {
        chain_id: CHAIN,
        market_id: MARKET_ID,
        target: BlockTargetRequest::parse(Some(&target.to_string())).unwrap(),
        target_text: Some(target.to_string()),
        chunk_size: 5,
        max_block_range: 10_000,
        max_chunks: None,
        verify,
        cancel: Arc::new(AtomicBool::new(cancel)),
        progress: Arc::new(NoProgress),
        provider,
        now_ms: 1_000,
    }
}

fn run(
    fixture: &Fixture,
    chain: &ScriptedChain,
    target: u64,
    verify: VerifyPolicy,
) -> Result<AaveBackfillReport, RunError> {
    run_aave_backfill(
        &AaveUpdaterDb::borrow_fixture(&fixture.db),
        spec(provider(chain), target, verify, false),
    )
}

/// The market row's committed cursor triple at `height`.
fn triple(height: u64) -> (Option<i64>, Option<String>, String) {
    (
        Some(i64::try_from(height).unwrap()),
        Some(alloy::hex::encode_prefixed(hash_at(height))),
        "forward".to_string(),
    )
}

#[test]
fn a_two_chunk_cold_boot_run_commits_only_the_range_end_triple_and_its_mirror() {
    let fixture = Fixture::create("cold-boot.db", Cursor::ColdBoot);
    let end = DEPLOY_BLOCK + 9;
    let chain = chain(end);

    let report = run(&fixture, &chain, end, VerifyPolicy::default()).unwrap();

    assert_eq!(report.from_block, DEPLOY_BLOCK);
    assert_eq!(report.to_block, end);
    assert_eq!(report.chunks_committed, 2, "two five-block chunks");
    assert_eq!(report.outcome, StopReason::TargetComplete);
    let terminal = report
        .terminal
        .unwrap_or_else(|| panic!("a run that committed a chunk reports the anchor it committed"));
    assert_eq!(terminal.number(), end);
    assert_eq!(*terminal.hash(), hash_at(end));
    assert_eq!(*terminal.parent_hash(), hash_at(end - 1));
    assert_eq!(
        terminal,
        ChainAnchor::new(
            u64::try_from(CHAIN).unwrap(),
            end,
            hash_at(end),
            hash_at(end - 1)
        )
        .unwrap()
    );
    assert_eq!(fixture.cursor_row(), triple(end));

    let record = fixture.record().unwrap();
    assert_eq!(record.cursor, Some(i64::try_from(end).unwrap()));
    assert_eq!(
        record.cursor_hash,
        Some(alloy::hex::encode_prefixed(hash_at(end)))
    );
    assert_eq!(record.cursor_origin, Some(CursorOrigin::Forward));
    assert_eq!(record.lifecycle, Lifecycle::Stopped);
    assert_eq!(record.stop_reason, Some(StopReason::TargetComplete));
    assert_eq!(record.disposition, TerminalDisposition::Clean);
}

/// The run-scoped chain binding: the driver binds its own provider after startup and
/// before any chunk work, so every later lineage read inherits the observation instead
/// of paying `eth_chainId` per header. A `ColdBoot` start has proved nothing over RPC
/// before the binding (one observation); a Forward start resolves its claim's anchor
/// first, then binds (two). A multi-chunk run over the scripted window would otherwise
/// pay one observation per header, which is the surface a replayed corpus measured as
/// one read per candidate block.
#[test]
fn a_multi_chunk_run_binds_its_chain_once_and_never_per_header() {
    let cold_end = DEPLOY_BLOCK + 10;
    let cold = Fixture::create("cold-boot-binding.db", Cursor::ColdBoot);
    let cold_chain = chain(cold_end);
    let cold_report = run(&cold, &cold_chain, cold_end, VerifyPolicy::default()).unwrap();
    assert_eq!(cold_report.chunks_committed, 3, "three five-block chunks");
    assert_eq!(
        chain_id_reads(&cold_chain),
        1,
        "a ColdBoot start reads no anchor before the binding: one eth_chainId serves the run"
    );

    let height = DEPLOY_BLOCK + 5;
    let forward_end = height + 10;
    let forward = Fixture::create(
        "forward-binding.db",
        Cursor::Forward {
            height,
            hash: hash_at(height),
        },
    );
    let forward_chain = chain(forward_end);
    let forward_report = run(
        &forward,
        &forward_chain,
        forward_end,
        VerifyPolicy::default(),
    )
    .unwrap();
    assert_eq!(forward_report.chunks_committed, 2, "two five-block chunks");
    assert!(
        chain_id_reads(&forward_chain) <= 2,
        "a Forward start pays its claim's anchor observation and the binding's, and no \
         later lineage read pays another: got {}",
        chain_id_reads(&forward_chain)
    );
}

#[test]
fn a_forward_cursor_resumes_at_the_stored_terminal() {
    let height = DEPLOY_BLOCK + 5;
    let fixture = Fixture::create(
        "forward.db",
        Cursor::Forward {
            height,
            hash: hash_at(height),
        },
    );
    let end = height + 5;
    let chain = chain(end);

    let report = run(&fixture, &chain, end, VerifyPolicy::default()).unwrap();

    assert_eq!(
        report.from_block,
        height + 1,
        "a forward run resumes one block past the stored range end"
    );
    assert_eq!(report.chunks_committed, 1);
    assert_eq!(report.outcome, StopReason::TargetComplete);
    assert_eq!(fixture.cursor_row(), triple(end));
}

#[test]
fn an_already_advanced_target_acquires_no_chunk_evidence() {
    let height = DEPLOY_BLOCK + 5;
    let fixture = Fixture::create(
        "already-advanced.db",
        Cursor::Forward {
            height,
            hash: hash_at(height),
        },
    );
    let chain = chain(height);

    let report = run(&fixture, &chain, height, VerifyPolicy::default()).unwrap();

    assert_eq!(report.outcome, StopReason::AlreadyAdvanced);
    assert_eq!(report.chunks_committed, 0);
    assert!(
        report.terminal.is_none(),
        "a no-op acquires no chunk evidence, so it reports no terminal anchor"
    );
    assert_eq!(
        fixture.cursor_row().0,
        Some(i64::try_from(height).unwrap()),
        "the stored cursor is untouched"
    );
    let issued = chain.issued();
    assert!(
        issued.iter().all(|request| matches!(
            request.method.as_str(),
            "eth_chainId" | "eth_getBlockByNumber"
        )),
        "a no-op run pays the stored-anchor and ceiling reads and no chunk evidence: {:?}",
        issued
            .iter()
            .map(|request| request.method.as_str())
            .collect::<Vec<_>>()
    );
    assert!(!issued.is_empty(), "the stored anchor is still checked");
    assert_eq!(
        fixture.record().unwrap().stop_reason,
        Some(StopReason::AlreadyAdvanced)
    );
}

#[test]
fn a_noncanonical_stored_cursor_requires_a_reset() {
    let height = DEPLOY_BLOCK + 5;
    let fixture = Fixture::create(
        "noncanonical.db",
        Cursor::Forward {
            height,
            hash: B256::repeat_byte(0x99),
        },
    );
    let chain = chain(height + 5);

    let error = run(&fixture, &chain, height + 5, VerifyPolicy::default()).unwrap_err();

    assert!(
        matches!(error, RunError::ResetRequired),
        "a stored anchor the chain does not state is a reset, got {error:?}"
    );
    assert_eq!(
        fixture.cursor_row().0,
        Some(i64::try_from(height).unwrap()),
        "a reset refusal moves nothing"
    );
    let record = fixture.record().unwrap();
    assert_eq!(record.stop_reason, Some(StopReason::ResetRequired));
    assert_eq!(
        record.disposition,
        TerminalDisposition::InterventionRequired
    );
    assert_eq!(record.lifecycle, Lifecycle::Stopped);
}

#[test]
fn an_unknown_origin_requires_a_reset() {
    let fixture = Fixture::create("unknown.db", Cursor::Unknown);
    let chain = chain(DEPLOY_BLOCK + 5);

    let error = run(&fixture, &chain, DEPLOY_BLOCK + 5, VerifyPolicy::default()).unwrap_err();

    assert!(matches!(error, RunError::ResetRequired), "got {error:?}");
    assert_eq!(
        fixture.record().unwrap().stop_reason,
        Some(StopReason::ResetRequired)
    );
    assert!(
        chain.issued().is_empty(),
        "the origin is decided before any chain observation"
    );
}

#[test]
fn a_continuous_origin_is_a_mode_mismatch_that_never_resets() {
    let fixture = Fixture::create("continuous.db", Cursor::Continuous);
    let chain = chain(DEPLOY_BLOCK + 5);

    let error = run(&fixture, &chain, DEPLOY_BLOCK + 5, VerifyPolicy::default()).unwrap_err();

    assert!(matches!(error, RunError::ModeMismatch), "got {error:?}");
    let record = fixture.record().unwrap();
    assert_eq!(record.stop_reason, Some(StopReason::ModeMismatch));
    assert_eq!(
        record.disposition,
        TerminalDisposition::OperatorActionRequired
    );
    assert_eq!(
        fixture.cursor_row().2,
        "continuous",
        "continuous progress is never adopted, and never reset implicitly"
    );
}

#[test]
fn a_target_above_the_fresh_ceiling_is_refused() {
    let fixture = Fixture::create("above-ceiling.db", Cursor::ColdBoot);
    let chain = chain(HEAD_BLOCK);
    let above = HEAD_BLOCK - 10;
    let ceiling = HEAD_BLOCK - DEFAULT_REORG_HORIZON;
    assert!(above > ceiling);

    let error = run(&fixture, &chain, above, VerifyPolicy::default()).unwrap_err();

    match error {
        RunError::Target(BlockTargetError::TargetAboveAllowedCeiling {
            target,
            ceiling: refused,
        }) => {
            assert_eq!(target, above);
            assert_eq!(refused, ceiling);
        }
        other => panic!("an above-ceiling target is a typed refusal, got {other:?}"),
    }
    let record = fixture.record().unwrap();
    assert_eq!(
        record.stop_reason,
        Some(StopReason::TargetAboveAllowedCeiling)
    );
    assert_eq!(
        record.disposition,
        TerminalDisposition::OperatorActionRequired
    );
    assert_eq!(fixture.cursor_row().0, None, "nothing was written");
}

#[test]
fn a_finalized_tag_the_node_cannot_answer_is_typed_unsupported() {
    let fixture = Fixture::create("finalized-unsupported.db", Cursor::ColdBoot);
    let chain = chain(DEPLOY_BLOCK + 5).finalized(TagAnswer::Unsupported);

    let error = run(&fixture, &chain, DEPLOY_BLOCK + 5, VerifyPolicy::default()).unwrap_err();

    assert!(
        matches!(
            error,
            RunError::Target(BlockTargetError::FinalizedUnsupported(_))
        ),
        "got {error:?}"
    );
    let record = fixture.record().unwrap();
    assert_eq!(record.stop_reason, Some(StopReason::FinalizedUnsupported));
    assert_eq!(
        record.disposition,
        TerminalDisposition::InterventionRequired
    );
}

#[test]
fn a_null_finalized_observation_is_a_failed_observation() {
    let fixture = Fixture::create("finalized-null.db", Cursor::ColdBoot);
    let chain = chain(DEPLOY_BLOCK + 5).finalized(TagAnswer::Null);

    let error = run(&fixture, &chain, DEPLOY_BLOCK + 5, VerifyPolicy::default()).unwrap_err();

    assert!(
        matches!(
            error,
            RunError::Target(BlockTargetError::FinalizedObservationFailed(_))
        ),
        "a null finalized answer has no fallback, got {error:?}"
    );
    assert_eq!(
        fixture.record().unwrap().stop_reason,
        Some(StopReason::FinalizedObservationFailed)
    );
}

#[test]
fn a_full_verification_divergence_rolls_the_chunk_back_with_its_own_error() {
    let fixture = Fixture::create("verify.db", Cursor::ColdBoot).with_stk_aave_user(7);
    let chain = chain(DEPLOY_BLOCK).answer(
        STK_AAVE,
        balance_of_selector(),
        Answer::Return(Bytes::from(U256::from(5_u64).to_be_bytes::<32>().to_vec())),
    );
    let verify = VerifyPolicy {
        verify_chunk: false,
        verify_all_interval: None,
        verify_all_at_completion: true,
    };

    let sink = Arc::new(CollectSink::default());
    let mut diverging = spec(provider(&chain), DEPLOY_BLOCK, verify, false);
    diverging.progress = sink.clone();
    let error =
        run_aave_backfill(&AaveUpdaterDb::borrow_fixture(&fixture.db), diverging).unwrap_err();

    match error {
        RunError::FullVerification {
            chunk_start,
            chunk_end,
            divergences,
        } => {
            assert_eq!(chunk_start, DEPLOY_BLOCK);
            assert_eq!(chunk_end, DEPLOY_BLOCK);
            assert!(!divergences.is_empty(), "the stkAAVE balance diverged");
        }
        other => panic!("a verification failure keeps its own error, got {other:?}"),
    }
    assert_eq!(
        fixture.cursor_row().0,
        None,
        "the refused chunk rolled its cursor back"
    );
    let record = fixture.record().unwrap();
    assert_eq!(record.cursor, None, "the mirror never advanced either");
    assert_eq!(record.stop_reason, Some(StopReason::InternalFailure));
    let reported = sink.0.lock().unwrap();
    assert_eq!(reported.len(), 1, "the refused chunk reports once");
    assert!(!reported[0].committed);
    assert!(
        reported[0].verify_time > std::time::Duration::ZERO,
        "a rolled-back chunk keeps the verify time its comparison accrued, got {:?}",
        reported[0].verify_time
    );
}

#[test]
fn an_administrative_cancel_stops_before_the_first_chunk() {
    let fixture = Fixture::create("cancelled.db", Cursor::ColdBoot);
    let chain = chain(DEPLOY_BLOCK + 5);
    let cancelled = spec(
        provider(&chain),
        DEPLOY_BLOCK + 5,
        VerifyPolicy::default(),
        true,
    );

    let report = run_aave_backfill(&AaveUpdaterDb::borrow_fixture(&fixture.db), cancelled).unwrap();

    assert_eq!(report.outcome, StopReason::AdministrativeStop);
    assert_eq!(report.chunks_committed, 0);
    assert!(
        report.terminal.is_none(),
        "a stop before the first chunk committed no anchor to report"
    );
    assert!(chain.issued().is_empty(), "a cancelled run starts no chunk");
    let record = fixture.record().unwrap();
    assert_eq!(record.stop_reason, Some(StopReason::AdministrativeStop));
    assert_eq!(record.disposition, TerminalDisposition::Clean);
}

#[test]
fn a_max_chunks_cap_below_the_target_stops_administratively() {
    let fixture = Fixture::create("cap.db", Cursor::ColdBoot);
    let end = DEPLOY_BLOCK + 20;
    let chain = chain(end);
    let mut capped = spec(provider(&chain), end, VerifyPolicy::default(), false);
    capped.max_chunks = Some(1);

    let report = run_aave_backfill(&AaveUpdaterDb::borrow_fixture(&fixture.db), capped).unwrap();

    assert_eq!(report.chunks_committed, 1);
    assert_eq!(report.to_block, DEPLOY_BLOCK + 4);
    assert_eq!(
        report.outcome,
        StopReason::AdministrativeStop,
        "a cap that lands short of the request is not a completion"
    );
    assert_eq!(
        report.terminal.map(|anchor| anchor.number()),
        Some(DEPLOY_BLOCK + 4),
        "the reported anchor is the last chunk this run actually committed"
    );
    assert_eq!(fixture.cursor_row(), triple(DEPLOY_BLOCK + 4));
}

#[test]
fn a_max_chunks_cap_exactly_on_target_completes() {
    let fixture = Fixture::create("cap-exact.db", Cursor::ColdBoot);
    let end = DEPLOY_BLOCK + 4;
    let chain = chain(end);
    let mut capped = spec(provider(&chain), end, VerifyPolicy::default(), false);
    capped.max_chunks = Some(1);

    let report = run_aave_backfill(&AaveUpdaterDb::borrow_fixture(&fixture.db), capped).unwrap();

    assert_eq!(report.chunks_committed, 1);
    assert_eq!(report.to_block, end);
    assert_eq!(
        report.outcome,
        StopReason::TargetComplete,
        "the cap landing exactly on the target completes the request"
    );
    assert_eq!(report.terminal.map(|anchor| anchor.number()), Some(end));
    assert_eq!(fixture.cursor_row(), triple(end));
}

fn balance_of_selector() -> [u8; 4] {
    alloy::primitives::keccak256("balanceOf(address)").0[..4]
        .try_into()
        .unwrap()
}

#[test]
fn the_processed_span_starts_at_the_deployment_block() {
    let fixture = Fixture::create("stamp.db", Cursor::ColdBoot);
    let chain = chain(DEPLOY_BLOCK);

    let report = run(&fixture, &chain, DEPLOY_BLOCK, VerifyPolicy::default()).unwrap();

    assert_eq!(report.from_block, DEPLOY_BLOCK);
    assert_eq!(report.chunks_committed, 1);
    assert_eq!(fixture.cursor_row(), triple(DEPLOY_BLOCK));
}

#[test]
fn the_fixture_ddl_states_the_post_cutover_shape() {
    let fixture = Fixture::create("shape.db", Cursor::ColdBoot);
    let conn = fixture.db.lock();
    let mut statement = conn.prepare("PRAGMA table_info(aave_v3_markets)").unwrap();
    let columns: Vec<String> = statement
        .query_map([], |row| row.get::<_, String>(1))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    for column in [
        "last_update_block_hash",
        "cursor_origin",
        "continuous_eligibility",
        "continuous_observed_finalized",
        "continuous_observed_at_ms",
    ] {
        assert!(
            columns.iter().any(|present| present == column),
            "the market row carries {column}"
        );
    }
    let registry: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master \
             WHERE type = 'table' AND name = 'updater_run_registry'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(registry, 1, "the fixture carries the run registry");
}

/// Collects every reported chunk, so a rollback's own report can be inspected.
#[derive(Default)]
struct CollectSink(std::sync::Mutex<Vec<AaveChunkProgress>>);

impl ProgressSink for CollectSink {
    fn report_chunk(&self, progress: &AaveChunkProgress) {
        self.0.lock().unwrap().push(progress.clone());
    }
}

/// The stop reason a refused recovery records.
fn recovery_reason(error: RecoveryError<RecoveryApplyError>) -> StopReason {
    RunError::Recovery(Box::new(error)).stop_reason()
}

/// A typed reset, a lost fence, and a moved cursor keep their own classes, and a
/// malformed retained plan is a structural defect no retry repairs.
#[test]
fn recovery_refusals_keep_their_typed_classes() {
    assert_eq!(
        recovery_reason(RecoveryError::ResetRequired(
            degenbot_db::sync::ResetRequired::FinalizedBoundary {
                finalized: 10,
                replaced: 10
            }
        )),
        StopReason::ResetRequired
    );
    assert_eq!(
        recovery_reason(RecoveryError::Sync(SyncError::FenceCompromised {
            projection: "aave-market:1".to_string(),
            fault: "the fence moved".to_string(),
        })),
        StopReason::FenceCompromised
    );
    assert_eq!(
        recovery_reason(RecoveryError::Sync(SyncError::cursor_moved(
            "aave-market:1",
            degenbot_db::sync::error::CursorClaim {
                chain: None,
                height: Some(10),
                hash: None,
                origin: None,
            },
            degenbot_db::sync::error::CursorClaim {
                chain: None,
                height: Some(11),
                hash: None,
                origin: None,
            },
        ))),
        StopReason::CursorMoved
    );
    assert_eq!(
        recovery_reason(RecoveryError::Plan(RecoveryPlanError::Evidence(
            EvidenceError::NotFinalized
        ))),
        StopReason::InternalFailure,
        "a malformed retained plan is not a retryable fault"
    );
}

/// The operational faults — including a held fence and a superseded writer — are
/// retryable because the recovery rolled back whole and the fenced run kept its
/// old branch, so the supervisor's restart is the same action.
#[test]
fn recovery_operational_faults_are_retryable() {
    let mut fault = vec![
        RecoveryError::Db(DbError::Sqlite(rusqlite::Error::InvalidQuery)),
        RecoveryError::Db(DbError::Io(std::io::Error::other("the file is gone"))),
        RecoveryError::Db(DbError::MaintenanceHeld {
            lock_path: "market.lock".to_string(),
        }),
        RecoveryError::Apply(RecoveryApplyError::Apply(DbError::Sqlite(
            rusqlite::Error::InvalidQuery,
        ))),
        RecoveryError::Prune(PruneError::Sync(SyncError::from(
            rusqlite::Error::InvalidQuery,
        ))),
        RecoveryError::Abandoned(AbandonedError::Frames(rusqlite::Error::InvalidQuery)),
        RecoveryError::Sync(SyncError::from(rusqlite::Error::InvalidQuery)),
    ];
    fault.push(RecoveryError::Sync(SyncError::MarketHeld {
        projection: "aave-market:1".to_string(),
        lock_path: "market.lock".to_string(),
    }));
    fault.push(RecoveryError::Sync(SyncError::StaleWriter {
        projection: "aave-market:1".to_string(),
        expected_run: 1,
        expected_epoch: 1,
    }));

    for operational in fault {
        assert_eq!(
            recovery_reason(operational),
            StopReason::AnchorUnavailable,
            "an operational recovery fault keeps its fenced run and is retryable"
        );
        assert_eq!(
            StopReason::AnchorUnavailable.disposition(),
            TerminalDisposition::Retryable
        );
    }
}

/// A structural defect — a retained-evidence defect, a decode, or a row that must
/// exist and does not — re-reads the same wrong rows on a retry.
#[test]
fn recovery_structural_defects_are_not_retryable() {
    for structural in [
        RecoveryError::Prune(PruneError::Coverage(CoverageError::FrameMissing {
            height: 11,
        })),
        RecoveryError::Db(DbError::Decode("malformed balance".to_string())),
        RecoveryError::Db(DbError::MissingRow("aave_v3_users".to_string())),
        RecoveryError::Apply(RecoveryApplyError::Apply(DbError::Decode(
            "malformed balance".to_string(),
        ))),
        RecoveryError::Sync(SyncError::Evidence(EvidenceError::NotFinalized)),
    ] {
        assert_eq!(
            recovery_reason(structural),
            StopReason::InternalFailure,
            "a structural recovery defect re-reads the same rows on a retry"
        );
        assert_eq!(
            StopReason::InternalFailure.disposition(),
            TerminalDisposition::InterventionRequired
        );
    }
}

#[test]
fn chunk_refusals_map_to_their_own_stop_reasons() {
    let refused = |refusal| {
        RunError::Sync(SyncError::Refused {
            projection: "aave-market:1".to_string(),
            refusal,
        })
        .stop_reason()
    };

    assert_eq!(
        refused(ChunkRefusal::AlreadyAdvanced {
            terminal: 10,
            stored: 10
        }),
        StopReason::AlreadyAdvanced
    );
    assert_eq!(
        refused(ChunkRefusal::ResetRequired),
        StopReason::ResetRequired
    );
    assert_eq!(
        refused(ChunkRefusal::ModeMismatch),
        StopReason::ModeMismatch
    );
    assert_eq!(
        refused(ChunkRefusal::NotForward {
            first: 5,
            stored: 9
        }),
        StopReason::InternalFailure,
        "a straddling chunk is not an already-advanced one"
    );
}

/// A stored parent the chain no longer states is the noncanonical claim
/// backfill's detect-and-reset contract names, and the coordination substrate —
/// not this driver — is what states the class.
#[test]
fn a_noncanonical_stored_parent_is_the_substrates_reset_class() {
    let refusal = ChunkRefusal::ParentMismatch {
        parent: hash_at(11),
        expected: hash_at(10),
    };
    assert_eq!(
        RunError::Sync(SyncError::Refused {
            projection: "aave-market:1".to_string(),
            refusal,
        })
        .stop_reason(),
        refusal.stop_reason(),
        "the run adopts the refusal's own class rather than re-deriving it"
    );
    assert_eq!(refusal.stop_reason(), StopReason::ResetRequired);
    assert_eq!(
        StopReason::ResetRequired.disposition(),
        TerminalDisposition::InterventionRequired
    );
}

/// Every coordination refusal a run can record is classified by the substrate
/// that owns it, so the driver's own classifier holds no second copy: a held
/// market and a superseded writer are the supervisor's next acquisition (the
/// disposition the console's acquisition arms already state), and a lost fence
/// and a moved cursor keep their own reasons.
#[test]
fn coordination_refusals_keep_the_substrates_classes() {
    for (error, reason) in [
        (
            SyncError::MarketHeld {
                projection: "aave-market:1".to_string(),
                lock_path: "market.lock".to_string(),
            },
            StopReason::AnchorUnavailable,
        ),
        (
            SyncError::StaleWriter {
                projection: "aave-market:1".to_string(),
                expected_run: 1,
                expected_epoch: 1,
            },
            StopReason::AnchorUnavailable,
        ),
        (
            SyncError::FenceCompromised {
                projection: "aave-market:1".to_string(),
                fault: "the fence moved".to_string(),
            },
            StopReason::FenceCompromised,
        ),
        (
            SyncError::RecordChanged {
                projection: "aave-market:1".to_string(),
                expected_version: None,
                current_version: Some(2),
            },
            StopReason::InternalFailure,
        ),
    ] {
        assert_eq!(
            RunError::Sync(error).stop_reason(),
            reason,
            "the driver publishes the substrate's own class"
        );
    }
    assert_eq!(
        StopReason::AnchorUnavailable.disposition(),
        TerminalDisposition::Retryable,
        "a held market is retryable, as the console's mid-update arm already states"
    );
}

/// A progress sink that damages the run's own registry record after the first
/// committed chunk, so the run's terminal write can no longer land.
struct BreaksRecordAfterChunk {
    path: PathBuf,
    projection: ProjectionId,
}

impl ProgressSink for BreaksRecordAfterChunk {
    fn report_chunk(&self, _progress: &AaveChunkProgress) {
        let conn = Connection::open(&self.path).unwrap();
        conn.execute(
            "DELETE FROM updater_run_registry WHERE projection_key = ?1",
            params![self.projection.key()],
        )
        .unwrap();
    }
}

#[test]
fn a_preview_refusal_records_a_run_less_diagnostic() {
    let fixture = Fixture::create("preview-diagnostic.db", Cursor::ColdBoot);
    let chain = chain(DEPLOY_BLOCK + 5);
    let refused = spec(
        provider(&chain),
        DEPLOY_BLOCK + 5,
        VerifyPolicy::default(),
        false,
    );
    let mut tagged = refused;
    tagged.target = BlockTargetRequest::parse(Some("latest")).unwrap();
    tagged.target_text = Some("latest".to_string());

    let error = run_aave_backfill(&AaveUpdaterDb::borrow_fixture(&fixture.db), tagged).unwrap_err();

    match error {
        RunError::Target(BlockTargetError::TargetAboveAllowedCeiling { target, ceiling }) => {
            assert_eq!(target, HEAD_BLOCK);
            assert_eq!(ceiling, HEAD_BLOCK - DEFAULT_REORG_HORIZON);
        }
        other => panic!("a tag above the ceiling is a typed refusal, got {other:?}"),
    }
    let record = fixture.record().unwrap();
    assert_eq!(record.origin, RecordOrigin::Diagnostic);
    assert_eq!(record.run_id, None, "a diagnostic fabricates no run");
    assert_eq!(record.writer_epoch, None);
    assert_eq!(record.mode, None);
    assert_eq!(
        record.stop_reason,
        Some(StopReason::TargetAboveAllowedCeiling)
    );
    assert_eq!(
        record.disposition,
        TerminalDisposition::OperatorActionRequired
    );
    assert_eq!(
        record.refused,
        Some(RefusedRequest {
            target_spec: "latest".to_string(),
            family: BACKFILL_FAMILY.to_string(),
        })
    );
    assert_eq!(record.lifecycle, Lifecycle::Stopped);
    assert_eq!(record.cursor, None);
    assert!(record.last_error.is_some(), "the refusal text is recorded");
    assert!(
        chain
            .issued()
            .iter()
            .all(|issued| issued.method != "eth_getLogs"),
        "a refused preview acquires no chunk evidence"
    );
}

#[test]
fn a_default_request_records_its_canonical_identity() {
    let fixture = Fixture::create("default-identity.db", Cursor::ColdBoot);
    let chain = chain(DEPLOY_BLOCK + 5).finalized(TagAnswer::Unsupported);
    let mut request = spec(
        provider(&chain),
        DEPLOY_BLOCK + 5,
        VerifyPolicy::default(),
        false,
    );
    request.target = BlockTargetRequest::parse(None).unwrap();
    request.target_text = None;

    let error =
        run_aave_backfill(&AaveUpdaterDb::borrow_fixture(&fixture.db), request).unwrap_err();

    assert!(
        matches!(
            error,
            RunError::Target(BlockTargetError::FinalizedUnsupported(_))
        ),
        "got {error:?}"
    );
    let record = fixture.record().unwrap();
    assert_eq!(
        record.refused,
        Some(RefusedRequest {
            target_spec: "default".to_string(),
            family: BACKFILL_FAMILY.to_string(),
        }),
        "an absent target is one canonical request, never a wildcard"
    );
    assert_eq!(record.origin, RecordOrigin::Diagnostic);
    assert_eq!(record.run_id, None);
    assert_eq!(record.stop_reason, Some(StopReason::FinalizedUnsupported));
    assert_eq!(
        record.disposition,
        TerminalDisposition::InterventionRequired
    );
}

#[test]
fn a_repeated_above_ceiling_request_proceeds_once_finality_admits_it() {
    let fixture = Fixture::create("repeat-numeric.db", Cursor::ColdBoot);
    let above = DEPLOY_BLOCK + 3;
    let first = ScriptedChain::new()
        .head(above + 100, DEPLOY_BLOCK)
        .headers_over(0, above);
    assert!(above > DEPLOY_BLOCK);

    let refused = run(&fixture, &first, above, VerifyPolicy::default()).unwrap_err();
    assert!(matches!(
        refused,
        RunError::Target(BlockTargetError::TargetAboveAllowedCeiling { .. })
    ));
    let refused_record = fixture.record().unwrap();
    assert_eq!(
        refused_record.disposition,
        TerminalDisposition::OperatorActionRequired
    );
    assert_eq!(
        refused_record.refused,
        Some(RefusedRequest {
            target_spec: above.to_string(),
            family: BACKFILL_FAMILY.to_string(),
        })
    );

    let advanced = first.head(above + 100, above).headers_over(0, above);
    let report = run(&fixture, &advanced, above, VerifyPolicy::default()).unwrap();

    assert_eq!(report.outcome, StopReason::TargetComplete);
    assert_eq!(report.to_block, above);
    assert_eq!(fixture.cursor_row(), triple(above));
    let record = fixture.record().unwrap();
    assert_eq!(record.disposition, TerminalDisposition::Clean);
    assert_eq!(record.stop_reason, Some(StopReason::TargetComplete));
    assert_eq!(
        record.predecessor_run_id, refused_record.run_id,
        "the eligible repeat supersedes the refused run"
    );
}

#[test]
fn a_still_ineligible_repeat_records_a_diagnostic_instead_of_a_run() {
    let fixture = Fixture::create("repeat-still-above.db", Cursor::ColdBoot);
    let above = DEPLOY_BLOCK + 3;
    let first = ScriptedChain::new()
        .head(above + 100, DEPLOY_BLOCK)
        .headers_over(0, above);
    let refused = run(&fixture, &first, above, VerifyPolicy::default()).unwrap_err();
    assert!(matches!(
        refused,
        RunError::Target(BlockTargetError::TargetAboveAllowedCeiling { .. })
    ));

    let second = run(&fixture, &first, above, VerifyPolicy::default()).unwrap_err();

    assert!(
        matches!(
            second,
            RunError::Target(BlockTargetError::TargetAboveAllowedCeiling { .. })
        ),
        "an unchanged chain refuses the same request again, got {second:?}"
    );
    let record = fixture.record().unwrap();
    assert_eq!(record.origin, RecordOrigin::Diagnostic);
    assert_eq!(record.run_id, None);
    assert_eq!(
        record.stop_reason,
        Some(StopReason::TargetAboveAllowedCeiling)
    );
    assert_eq!(
        record.refused,
        Some(RefusedRequest {
            target_spec: above.to_string(),
            family: BACKFILL_FAMILY.to_string(),
        })
    );
}

#[test]
fn a_successful_run_whose_terminal_write_fails_is_not_a_success() {
    let fixture = Fixture::create("stop-fails.db", Cursor::ColdBoot);
    let end = DEPLOY_BLOCK;
    let chain = chain(end);
    let mut breaking = spec(provider(&chain), end, VerifyPolicy::default(), false);
    breaking.progress = Arc::new(BreaksRecordAfterChunk {
        path: fixture.path.clone(),
        projection: fixture.projection(),
    });

    let error =
        run_aave_backfill(&AaveUpdaterDb::borrow_fixture(&fixture.db), breaking).unwrap_err();

    assert!(
        matches!(error, RunError::Sync(SyncError::RecordMissing { .. })),
        "the terminal write's own failure is the run's outcome, got {error:?}"
    );
    assert_eq!(
        fixture.cursor_row(),
        triple(end),
        "the chunk itself had already committed"
    );
    assert_eq!(
        fixture.record(),
        None,
        "no terminal record could be written"
    );
}
/// A freshly activated market: created through the production activation
/// substrate (`create_new_database` then the lifecycle capability's seed body),
/// stamped at the deployment block with a cold-boot origin and no hash, then
/// advanced by the live driver from the deployment block itself.
#[test]
fn a_fresh_activation_is_a_cold_boot_the_live_run_advances() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("activated.db");
    degenbot_db::create_new_database(&path).unwrap();
    let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
    let gho = Address::repeat_byte(0x77);
    {
        let conn = db.lock();
        let market_id = FixtureDb::seed_market_activation_on_conn(
            &conn,
            &degenbot_db::aave_lifecycle::AaveActivationSeed {
                chain_id: CHAIN,
                market_name: "market",
                pool_address_provider: &address_to_checksum_string(&ADDRESS_PROVIDER),
                gho_token_address: &address_to_checksum_string(&gho),
                gho_name: None,
                gho_symbol: None,
                gho_decimals: None,
                bootstrap_block: i64::try_from(DEPLOY_BLOCK - 1).unwrap(),
            },
        )
        .unwrap();
        assert_eq!(market_id, MARKET_ID);
        // The cold-boot substrate the activated market has not fetched yet: the
        // fetch spec cannot be built without these rows.
        for (name, address) in [
            ("POOL", POOL),
            ("POOL_CONFIGURATOR", CONFIGURATOR),
            ("PRICE_ORACLE", ORACLE),
        ] {
            FixtureDb::apply_contract_inserted_if_absent_on_conn(
                &conn,
                market_id,
                name,
                &address_to_checksum_string(&address),
                Some(1),
            )
            .unwrap();
        }

        let triple: (Option<i64>, Option<String>, String) = conn
            .query_row(
                "SELECT last_update_block, last_update_block_hash, cursor_origin \
                 FROM aave_v3_markets WHERE id = ?1",
                params![MARKET_ID],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(
            triple,
            (
                Some(i64::try_from(DEPLOY_BLOCK - 1).unwrap()),
                None,
                "cold_boot".to_string()
            ),
            "activation states the deployment stamp and the cold-boot origin, never a hash"
        );
    }

    let end = DEPLOY_BLOCK + 4;
    let chain = chain(end);
    let report = run_aave_backfill(
        &AaveUpdaterDb::borrow_fixture(&db),
        spec(provider(&chain), end, VerifyPolicy::default(), false),
    )
    .unwrap();

    assert_eq!(
        report.from_block, DEPLOY_BLOCK,
        "the run starts at the deployment block, not at the activation stamp"
    );
    assert_eq!(report.to_block, end);
    assert_eq!(report.chunks_committed, 1);
    assert_eq!(report.outcome, StopReason::TargetComplete);

    let conn = db.lock();
    let triple: (Option<i64>, Option<String>, String) = conn
        .query_row(
            "SELECT last_update_block, last_update_block_hash, cursor_origin \
             FROM aave_v3_markets WHERE id = ?1",
            params![MARKET_ID],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        triple,
        triple_of(end),
        "the first chunk advances the cursor"
    );
}

/// The market row's committed cursor triple at `height` in raw column form.
fn triple_of(height: u64) -> (Option<i64>, Option<String>, String) {
    (
        Some(i64::try_from(height).unwrap()),
        Some(alloy::hex::encode_prefixed(hash_at(height))),
        "forward".to_string(),
    )
}

/// A reset leaves a market the live driver can start: the whole triple moves to the
/// cold-boot shape, whatever the previous runs left behind.
#[test]
fn a_reset_leaves_a_usable_cold_boot_triple() {
    let fixture = Fixture::create(
        "reset.db",
        Cursor::Forward {
            height: DEPLOY_BLOCK,
            hash: hash_at(DEPLOY_BLOCK),
        },
    );
    {
        let mut conn = fixture.db.lock();
        let tx = conn.transaction().unwrap();
        FixtureDb::reset_aave_market_on_conn(
            &tx,
            MARKET_ID,
            i64::try_from(DEPLOY_BLOCK - 1).unwrap(),
        )
        .unwrap();
        tx.commit().unwrap();
    }
    assert_eq!(
        fixture.cursor_row(),
        (
            Some(i64::try_from(DEPLOY_BLOCK - 1).unwrap()),
            None,
            "cold_boot".to_string()
        ),
        "the reset rewinds the origin and clears the hash beside the deployment stamp"
    );

    // The purge removed the substrate the reset re-seeds only for the address
    // provider; the cold-boot bootstrap is what fetches the rest.
    {
        let conn = fixture.db.lock();
        for (name, address) in [
            ("POOL", POOL),
            ("POOL_CONFIGURATOR", CONFIGURATOR),
            ("PRICE_ORACLE", ORACLE),
        ] {
            FixtureDb::apply_contract_inserted_if_absent_on_conn(
                &conn,
                MARKET_ID,
                name,
                &address_to_checksum_string(&address),
                Some(1),
            )
            .unwrap();
        }
    }

    let end = DEPLOY_BLOCK + 4;
    let chain = chain(end);
    let report = run(&fixture, &chain, end, VerifyPolicy::default()).unwrap();
    assert_eq!(report.from_block, DEPLOY_BLOCK, "the reset run cold-boots");
    assert_eq!(fixture.cursor_row(), triple(end));
}
/// A sink that replaces the committed chunk's own block once that chunk lands: the
/// chain reorgs between two chunks of ONE run, which is the only way a stored
/// parent stops being canonical mid-run.
struct ReorgsAfterFirstChunk {
    chain: ScriptedChain,
    fork: u64,
    reorged: AtomicBool,
}

impl ProgressSink for ReorgsAfterFirstChunk {
    fn report_chunk(&self, progress: &AaveChunkProgress) {
        if progress.committed && !self.reorged.swap(true, Ordering::SeqCst) {
            self.chain.clone().reorg(self.fork);
        }
    }
}

/// A stored parent the chain no longer states is the one conflict a forward-only
/// run answers by refusing: backfill's detect-and-reset contract (ADR-111 D4)
/// records the typed reset and writes nothing, so no continuous recovery and no
/// in-place rebase ever moves a numeric claim.
#[test]
fn a_mid_run_replacement_is_a_typed_reset_that_never_recovers_in_place() {
    let height = DEPLOY_BLOCK + 5;
    let fixture = Fixture::create(
        "mid-run-replacement.db",
        Cursor::Forward {
            height,
            hash: hash_at(height),
        },
    );
    let end = height + 10;
    let chain = chain(end);
    let mut spec = spec(provider(&chain), end, VerifyPolicy::default(), false);
    spec.progress = Arc::new(ReorgsAfterFirstChunk {
        chain: chain.clone(),
        fork: height + 5,
        reorged: AtomicBool::new(false),
    });

    let error = run_aave_backfill(&AaveUpdaterDb::borrow_fixture(&fixture.db), spec).unwrap_err();

    assert!(
        matches!(
            &error,
            RunError::Sync(SyncError::Refused {
                refusal: ChunkRefusal::ParentMismatch { .. },
                ..
            })
        ),
        "the second chunk's first block builds on a block the chain replaced: {error:?}"
    );
    assert_eq!(error.stop_reason(), StopReason::ResetRequired);
    let record = fixture.record().unwrap();
    assert_eq!(record.stop_reason, Some(StopReason::ResetRequired));
    assert_eq!(
        record.disposition,
        TerminalDisposition::InterventionRequired
    );
    assert_eq!(record.lifecycle, Lifecycle::Stopped);
    assert!(!record.is_active(), "the refusal released the fence");
    assert!(
        record
            .last_error
            .as_deref()
            .is_some_and(|message| message.contains("not the stored terminal hash")),
        "the record states the conflict the refusal names: {:?}",
        record.last_error
    );
    assert_eq!(
        fixture.cursor_row(),
        triple(height + 5),
        "the committed chunk stands and the refused chunk wrote nothing"
    );
    let conn = fixture.db.lock();
    for table in [
        "aave_v3_continuous_frames",
        "aave_v3_continuous_deltas",
        "aave_v3_continuous_checkpoints",
        "aave_v3_continuous_cursor",
    ] {
        let rows: i64 = conn
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(rows, 0, "a backfill run writes no {table} row");
    }
}

/// One classification table over the refusals a run records: each physical
/// refusal is stated at every wrapper depth it can reach, so a class can never
/// degrade to a structural failure inside a wrapper.
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one row per refusal and wrapper depth is intrinsic to the table"
)]
fn every_run_refusal_states_its_class_at_every_wrapper_depth() {
    let projection = || "aave-market:1".to_string();
    let held = || SyncError::MarketHeld {
        projection: projection(),
        lock_path: "market.lock".to_string(),
    };
    let stale = || SyncError::StaleWriter {
        projection: projection(),
        expected_run: 2,
        expected_epoch: 1,
    };
    let retryable_sql = || DbError::Sqlite(rusqlite::Error::InvalidQuery);
    let structural_row = || DbError::MissingRow("aave_v3_markets 1".to_string());

    let rows: Vec<(RunError, StopReason)> = vec![
        (RunError::Sync(held()), StopReason::AnchorUnavailable),
        (
            RunError::ContinuousWriter(WriterError::Sync(held())),
            StopReason::AnchorUnavailable,
        ),
        (
            RunError::ContinuousWriter(WriterError::Driver(DriverError::Transition(held()))),
            StopReason::AnchorUnavailable,
        ),
        (RunError::Sync(stale()), StopReason::AnchorUnavailable),
        (
            RunError::ContinuousWriter(WriterError::Sync(stale())),
            StopReason::AnchorUnavailable,
        ),
        (RunError::Db(retryable_sql()), StopReason::AnchorUnavailable),
        (
            RunError::Sync(SyncError::Db(retryable_sql())),
            StopReason::AnchorUnavailable,
        ),
        (
            RunError::ContinuousWriter(WriterError::Sync(SyncError::Db(retryable_sql()))),
            StopReason::AnchorUnavailable,
        ),
        (RunError::Db(structural_row()), StopReason::InternalFailure),
        (
            RunError::Sync(SyncError::Db(structural_row())),
            StopReason::InternalFailure,
        ),
        (
            RunError::ContinuousWriter(WriterError::Sync(SyncError::Db(structural_row()))),
            StopReason::InternalFailure,
        ),
        (
            RunError::ContinuousWriter(WriterError::Sync(SyncError::FenceCompromised {
                projection: projection(),
                fault: "the fence moved".to_string(),
            })),
            StopReason::FenceCompromised,
        ),
        (
            RunError::ContinuousWriter(WriterError::Terminal {
                lifecycle: Lifecycle::Stopped,
            }),
            StopReason::InternalFailure,
        ),
        (
            RunError::ContinuousWriter(WriterError::Driver(DriverError::NotStopping {
                lifecycle: Lifecycle::Following,
            })),
            StopReason::InternalFailure,
        ),
        (
            RunError::Provider(ProviderError::Timeout {
                message: "the endpoint stopped answering".to_string(),
            }),
            StopReason::ObservationExhausted,
        ),
        (
            RunError::TerminalAnchor(ChainEvidenceError::UnboundedFilter),
            StopReason::AnchorUnavailable,
        ),
        (
            RunError::ExactRead(ExactReadError::Unsupported {
                method: "eth_call",
                block_hash: B256::ZERO,
                cause: ProviderError::InvalidParams {
                    message: "no EIP-1898 lane".to_string(),
                },
            }),
            StopReason::ObservationUnavailable,
        ),
        (
            RunError::Round(RoundRefusal::NotFinalized),
            StopReason::FinalizedUnsupported,
        ),
        (
            RunError::Round(RoundRefusal::CursorNotHeight { cursor: -1 }),
            StopReason::InternalFailure,
        ),
        (
            RunError::Baseline(BaselineError::Sync(held())),
            StopReason::AnchorUnavailable,
        ),
        (
            RunError::Baseline(BaselineError::BranchPresent),
            StopReason::InternalFailure,
        ),
        (
            RunError::Baseline(BaselineError::NotAtTarget {
                height: Some(9),
                hash: Some(hash_at(9)),
                target: 10,
            }),
            StopReason::InternalFailure,
        ),
        (
            RunError::Dormant {
                lifecycle: Lifecycle::Starting,
            },
            StopReason::InternalFailure,
        ),
        (
            RunError::Segment(degenbot_db::sync::SegmentError::Empty),
            StopReason::AnchorUnavailable,
        ),
        (RunError::Cancelled, StopReason::AdministrativeStop),
        (RunError::ResetRequired, StopReason::ResetRequired),
        (RunError::ModeMismatch, StopReason::ModeMismatch),
        (
            RunError::Target(BlockTargetError::TargetAboveAllowedCeiling {
                target: 500,
                ceiling: 400,
            }),
            StopReason::TargetAboveAllowedCeiling,
        ),
        (
            RunError::ContinuousEvidence(EvidenceError::NotFinalized),
            StopReason::InternalFailure,
        ),
    ];
    for (error, reason) in rows {
        assert_eq!(error.stop_reason(), reason, "{error}");
        assert_eq!(
            error.stop_reason().disposition(),
            reason.disposition(),
            "the disposition derives from the class the run records: {error}"
        );
    }
}

/// The one routine non-fatal decision: a run whose lifecycle admits no reap yet
/// is not a failure, and the answer is the capability's own typed refusal read
/// through every wrapper rather than a match over four levels here.
#[test]
fn only_a_dormant_lifecycle_refusal_means_no_reap_yet() {
    let dormant = || {
        RunError::ContinuousWriter(WriterError::Sync(SyncError::Refused {
            projection: "aave-market:1".to_string(),
            refusal: ChunkRefusal::Dormant {
                lifecycle: Lifecycle::Starting,
            },
        }))
    };
    assert!(
        dormant().admits_no_reap(),
        "a run with no established lifecycle skips the reap instead of failing"
    );
    assert_eq!(
        dormant().stop_reason(),
        StopReason::InternalFailure,
        "if a dormant refusal ever ends a run it is still a structural record"
    );
    for refusal in [
        RunError::ContinuousWriter(WriterError::Sync(SyncError::Refused {
            projection: "aave-market:1".to_string(),
            refusal: ChunkRefusal::AlreadyAdvanced {
                terminal: 10,
                stored: 10,
            },
        })),
        RunError::ContinuousWriter(WriterError::Terminal {
            lifecycle: Lifecycle::Paused,
        }),
        RunError::Dormant {
            lifecycle: Lifecycle::Starting,
        },
    ] {
        assert!(
            !refusal.admits_no_reap(),
            "a refusal outside the dormant class stands: {refusal}"
        );
    }
}
