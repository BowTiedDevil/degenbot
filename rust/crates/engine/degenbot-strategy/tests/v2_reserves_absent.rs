//! A V2 post-state with no reserves word never becomes an admitted pool.
//!
//! The extractor reports an absent V2 reserves slot as `PoolPostKind::Unsupported`
//! (never a fabricated zero-reserve pair), and the strategy seam declines it with
//! a family-named skip. This pins both halves: no `AffectedPool`, and the trace says
//! why in the V2 family's own words rather than a generic or V4 cause.
//!
//! Kept in its own test binary so the process-global typed `logging.trace_jsonl`
//! override cannot race another test file's trace assertions.

#![expect(clippy::unwrap_used, clippy::expect_used)]

mod common;

use alloy::primitives::{address, Address};

use degenbot_core::fee::V2FeePair;
use degenbot_db::fixture::FixtureDb;
use degenbot_simulation::sim::journal_pools::{PoolFamily, PoolPostKind, PoolPostState};
use degenbot_strategy::backrun_engine::BackrunSolver;
use degenbot_strategy::backrun_strategy::admit_extracted;
use degenbot_strategy::frame_pipeline::MarketContext;
use degenbot_strategy::ETHEREUM_WETH as WETH;
use degenbot_substrate::connector_index::{V2ConnectorIndex, V2Edge};

fn v2_fee_pair() -> V2FeePair {
    V2FeePair::from_discovered(Some(3), Some(3), Some(1_000))
}

struct NoBackfill;

impl degenbot_substrate::pool_ingress::LiquidityLogSource for NoBackfill {
    fn fetch_v3_liquidity_events(
        &self,
        _pool: Address,
        _from: u64,
        _to: u64,
    ) -> Result<Vec<degenbot_db::LiquidityDelta>, String> {
        Err("this fixture wires no backfill transport".into())
    }

    fn fetch_v4_liquidity_events(
        &self,
        _manager: Address,
        _pool_id: alloy::primitives::B256,
        _from: u64,
        _to: u64,
    ) -> Result<Vec<degenbot_db::LiquidityDelta>, String> {
        Err("this fixture wires no backfill transport".into())
    }
}

fn market_context(
    registry: Option<std::sync::Arc<degenbot_substrate::RouteRegistry>>,
    db: Option<FixtureDb>,
) -> MarketContext {
    let tokens = db
        .as_ref()
        .map(|db| std::sync::Arc::new(db.token_catalog(1).expect("the fixture's token catalog")));
    let db_arm = db.map(|db| {
        degenbot_substrate::pool_ingress::DbArm::new(
            std::sync::Arc::new(common::PerCallTickMaps::new(db.into_handle())),
            std::sync::Arc::new(NoBackfill),
        )
    });
    let kit = degenbot_strategy::strategy_kit::StrategyKit::resolve(
        registry,
        db_arm,
        None,
        None,
        degenbot_substrate::pool_ingress::VerifyLevel::default(),
        None,
    );
    MarketContext::new(1, tokens, kit, 8, 4)
}

const TOK: Address = address!("0000000000000000000000000000000000000aa1");
const P: Address = address!("000000000000000000000000000000000000b001");

fn runtime_fixture() -> MarketContext {
    let (db, _state) = FixtureDb::open_in_memory_for_writes().unwrap();
    let tok_id = db
        .get_or_create_erc20_token(1, &TOK.to_checksum(None), None, None, None)
        .unwrap();
    let weth_id = db
        .get_or_create_erc20_token(1, &WETH.to_checksum(None), None, None, None)
        .unwrap();
    let mut index = V2ConnectorIndex::default();
    index.push_edge(V2Edge {
        pool_id: 101,
        token0_id: u64::try_from(tok_id).unwrap(),
        token1_id: u64::try_from(weth_id).unwrap(),
        address: P,
        fees: v2_fee_pair(),
        variant: degenbot_pools::DexVariant::UniswapV2,
        factory: alloy::primitives::Address::ZERO,
        stable_swap: false,
    });
    market_context(
        Some(std::sync::Arc::new(degenbot_substrate::RouteRegistry::new(
            index,
        ))),
        Some(db),
    )
}

#[test]
fn a_v2_post_state_without_a_reserves_word_is_never_an_affected_pool() {
    let dir = std::env::temp_dir().join(format!("degenbot-v2absent-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let trace = dir.join("trace.jsonl");
    let mut boot = degenbot_config::BotConfig::default();
    boot.logging.trace_jsonl = Some(trace.clone());
    let _ = degenbot_config::holder::install(std::sync::Arc::new(boot));

    let rt = runtime_fixture();
    let mut solver = BackrunSolver::new();
    let states = vec![PoolPostState {
        address: P,
        family: PoolFamily::V2Pair,
        kind: PoolPostKind::Unsupported,
    }];

    let mut stage_trace = degenbot_strategy::frame_pipeline::StageTrace::default();
    let affected = admit_extracted(&rt, &mut solver, &states, 7, &mut stage_trace);
    stage_trace.render("0xtest");

    assert!(
        affected.is_empty(),
        "an absent reserves word carries no post-state to admit: {affected:?}"
    );

    let text = std::fs::read_to_string(&trace).expect("read trace");
    assert!(
        text.contains("\"stage\":\"v2-reserves-absent\""),
        "the V2 half must be witnessed in the family's own words: {text}"
    );
    assert!(
        !text.contains("\"stage\":\"v4-half-unobserved\""),
        "a V2 frame must never be recorded with a V4 cause: {text}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
