use super::*;
use crate::bot_core::BlockState;

fn cutoff(bot: &Arc<Bot>) -> u64 {
    bot.state_arc()
        .read_at(degenbot_substrate::state_lock::LockSite::Pump)
        .concentrated_liquidity()
        .pump_complete_cutoff()
}

fn finalized_blocks(sink: &Arc<FakeStageEngine>) -> Vec<u64> {
    sink.finalized
        .lock()
        .unwrap()
        .iter()
        .map(|(block, _)| *block)
        .collect()
}

fn sync_event(pool_addr: Address, block: u64, removed: bool) -> WsEvent {
    WsEvent::Pool(PoolEvent::from_log(make_v2_sync_log(
        pool_addr,
        U256::from(1_000 + block),
        U256::from(2_000 + block),
        block,
        removed,
    )))
}

/// The live path's tombstone verdict closes the shared delivery cutoff exactly
/// once per verdict: the cutoff rests at the deepest tombstoned block and the
/// Finalized row fires once for each block the verdicts named.
#[tokio::test]
async fn a_live_tombstone_closes_the_delivery_cutoff_once() {
    let pool_addr = Address::from([0x61u8; 20]);
    let (bot, _pool_id) = bot_with_registered_v2(pool_addr, 5);
    let (mut pump, sink, _shutdown) = pump_for_test_with_bot(Arc::clone(&bot), Some(5));

    pump.run_test_loop(
        stream::iter(vec![
            sync_event(pool_addr, 7, false),
            sync_event(pool_addr, 8, false),
            sync_event(pool_addr, 9, false),
        ])
        .boxed(),
        5,
    )
    .await;

    assert_eq!(
        cutoff(&bot),
        8,
        "the cutoff rests at the deepest tombstoned block"
    );
    assert_eq!(
        finalized_blocks(&sink),
        vec![7, 8],
        "one Finalized row per verdict, no block finalized twice"
    );
}

/// The backfill path executes the same tombstone verdict but delivers state
/// only: it finalizes the block and closes no delivery cutoff.
#[tokio::test]
async fn a_backfill_tombstone_finalizes_without_closing_the_cutoff() {
    let pool_addr = Address::from([0x62u8; 20]);
    let bot = Arc::new(Bot::new(1));
    let (pump, sink, _shutdown, asserter) =
        pump_for_test_with_asserter(Arc::clone(&bot), Some(100));

    let header = |number: u64| {
        serde_json::json!({
            "number": format!("0x{number:x}"),
            "hash": format!("0x{}", "aa".repeat(32)),
            "parentHash": format!("0x{}", "bb".repeat(32)),
        })
    };
    asserter.push_success(&vec![
        make_v3_burn_log_with_block(pool_addr, -100, 100, 500, 101),
        make_v3_burn_log_with_block(pool_addr, -100, 100, 500, 102),
    ]);
    asserter.push_success(&"0x1");
    asserter.push_success(&header(101));
    asserter.push_success(&"0x1");
    asserter.push_success(&header(102));

    let mut fsm = StageMachine::new(100, 0);
    pump.backfill_range(101, 102, &mut fsm)
        .await
        .expect("the mock backfill range is well formed");

    assert_eq!(
        finalized_blocks(&sink),
        vec![101],
        "the log for 102 finalizes 101 through the same tombstone operation"
    );
    assert_eq!(
        fsm.state_of(101),
        Some(BlockState::LogsApplied),
        "the backfilled block keeps the one per-block tombstoned mark"
    );
    assert_eq!(
        cutoff(&bot),
        0,
        "a state-only tombstone never advances the delivery cutoff"
    );
}

/// Both execution paths run one operation; the scope alone decides whether the
/// shared delivery cutoff closes. Same verdict, same finalize, one difference.
#[tokio::test]
async fn every_tombstone_execution_path_calls_the_same_operation() {
    let (pump, sink) = pump_for_test(Some(100));
    let bot = pump.bot_arc_for_test();
    let no_span = tracing::Span::none();

    let mut delivery = StageMachine::new(100, 0);
    delivery.on_log(100, false);
    assert_eq!(
        delivery.on_log(101, false),
        LogDecision::TombstonePrevious(100)
    );
    pump.execute_tombstone(&mut delivery, 100, TombstoneScope::Delivery, &no_span, None)
        .await;
    assert_eq!(cutoff(&bot), 100, "Delivery closes the shared cutoff");

    let mut state_only = StageMachine::new(100, 0);
    state_only.on_log(100, false);
    assert_eq!(
        state_only.on_log(101, false),
        LogDecision::TombstonePrevious(100)
    );
    pump.execute_tombstone(
        &mut state_only,
        100,
        TombstoneScope::StateOnly,
        &no_span,
        None,
    )
    .await;
    assert_eq!(
        cutoff(&bot),
        100,
        "StateOnly executes the tombstone without closing the cutoff"
    );

    assert_eq!(
        finalized_blocks(&sink),
        vec![100, 100],
        "both scopes execute the same operation: one Finalized row per verdict"
    );
    assert_eq!(
        delivery.state_of(100),
        state_only.state_of(100),
        "the scope decides the cutoff, not the block's tombstoned mark"
    );
}

/// A reorg taints a tombstoned block without reopening the delivery cutoff: the
/// rewind replays the block as a live window again (a later successor log
/// tombstones it a second time), while I7 keeps the cutoff monotone at the
/// deepest block any verdict closed.
#[tokio::test]
async fn a_reorg_taints_a_tombstoned_block_without_reopening_the_cutoff() {
    let pool_addr = Address::from([0x63u8; 20]);
    let (bot, _pool_id) = bot_with_registered_v2(pool_addr, 5);
    let (mut pump, sink, _shutdown) = pump_for_test_with_bot(Arc::clone(&bot), Some(5));

    pump.run_test_loop(
        stream::iter(vec![
            sync_event(pool_addr, 7, false),
            sync_event(pool_addr, 8, false),
            sync_event(pool_addr, 8, true),
            sync_event(pool_addr, 7, true),
            sync_event(pool_addr, 7, false),
            sync_event(pool_addr, 8, false),
        ])
        .boxed(),
        5,
    )
    .await;

    assert_eq!(
        cutoff(&bot),
        7,
        "the rewind and the replay never reopen the closed cutoff"
    );
    assert_eq!(
        finalized_blocks(&sink),
        vec![7, 7],
        "the tainted block is re-tracked and its second tombstone is a real verdict"
    );
}
