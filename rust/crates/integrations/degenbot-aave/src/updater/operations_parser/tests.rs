use super::liquidation::{CallOwnership, LiquidationCallScope};
use super::util::{CompanionSide, EventDisposition, EventOwnership};
use super::*;
use crate::operations::{LiquidationGroup, LiquidationPattern, TOKEN_AMOUNT_MATCH_TOLERANCE};
use crate::updater::revision::RevisionChange;
use alloy::primitives::B256;
use degenbot_core::canonical_head::{CallRef, ChainAnchor, TxRef};
use degenbot_db::fixture::FixtureDb;

// ── the call-census fixtures ──────────────────────────────────────────────

/// The transaction the call-census fixtures describe.
fn call_fixture_tx() -> TxRef {
    let anchor = ChainAnchor::new(1, 100, B256::repeat_byte(0xAA), B256::repeat_byte(0xBB))
        .expect("the fixture anchor is a complete identity");
    TxRef::new(anchor, B256::repeat_byte(0xCC), 0).expect("the fixture transaction is complete")
}

/// A call census in which the frame at `path` emitted every `log_indices` entry.
fn call_census(path: &[u64], log_indices: impl IntoIterator<Item = u64>) -> CallOwnership {
    let call = CallRef::new(call_fixture_tx(), path.to_vec());
    CallOwnership::stating(log_indices.into_iter().map(|index| (index, call.clone())))
}

/// A census in which every scaled event of `events` and the `anchor` were emitted by
/// the transaction's root call: one liquidation sub-call holding them all.
fn root_call_census(events: &[ScaledTokenEvent<'_>], anchor: u64) -> CallOwnership {
    call_census(
        &[],
        events
            .iter()
            .map(|event| event.log_index)
            .chain(std::iter::once(anchor)),
    )
}

/// The scope the `LiquidationCall` at `anchor` closes in `census`.
fn scope_at(anchor: u64, census: &CallOwnership) -> LiquidationCallScope {
    LiquidationCallScope::closing_at(anchor, census)
        .expect("the census names the call that emitted the anchor")
}

#[test]
fn amounts_match_exact_below_threshold() {
    let below = RevisionChange::ScaledAmountFlooring.introduced_at() - 1;
    assert!(TransactionOperationsParser::amounts_match(
        U256::from(100),
        U256::from(100),
        below
    ));
    assert!(!TransactionOperationsParser::amounts_match(
        U256::from(99),
        U256::from(100),
        below
    ));
}

#[test]
fn amounts_match_tolerance_at_or_above_threshold() {
    let at = RevisionChange::ScaledAmountFlooring.introduced_at();
    let tolerance = TOKEN_AMOUNT_MATCH_TOLERANCE;
    assert!(TransactionOperationsParser::amounts_match(
        U256::from(100),
        U256::from(100 + tolerance),
        at
    ));
    assert!(TransactionOperationsParser::amounts_match(
        U256::from(100),
        U256::from(100 - tolerance),
        at
    ));
    assert!(!TransactionOperationsParser::amounts_match(
        U256::from(100),
        U256::from(101 + tolerance),
        at
    ));
}

#[test]
fn are_compatible_transfer_types_pairings() {
    use ScaledTokenEventType::*;
    assert!(TransactionOperationsParser::are_compatible_transfer_types(
        CollateralTransfer,
        Erc20CollateralTransfer,
    ));
    assert!(TransactionOperationsParser::are_compatible_transfer_types(
        DebtTransfer,
        Erc20DebtTransfer,
    ));
    // cross-token kinds are NOT compatible.
    assert!(!TransactionOperationsParser::are_compatible_transfer_types(
        CollateralTransfer,
        Erc20DebtTransfer,
    ));
}

#[test]
fn scaled_token_event_type_predicates() {
    use ScaledTokenEventType::*;
    assert!(CollateralMint.is_collateral());
    assert!(CollateralBurn.is_burn());
    assert!(DebtMint.is_debt());
    assert!(Erc20CollateralTransfer.is_collateral());
    assert!(!Erc20CollateralTransfer.is_burn());
    assert!(GhoDebtMint.is_debt());
    assert!(CollateralInterestBurn.is_collateral());
}

/// `claim_into` claims every vector an operation owns: the pool event, the
/// scaled events, the transfer events and the balance-transfer events, adding
/// to the set it is given rather than replacing it.
#[test]
fn claim_into_claims_every_owned_vector() {
    let logs = TestLogs::new();
    let pool_log = test_log(1, &aave_event_decoder::AAVE_SUPPLY_TOPIC);
    let shared_log = test_log(3, &aave_event_decoder::AAVE_BALANCE_TRANSFER_TOPIC);
    let transfer_log = test_log(4, &aave_event_decoder::AAVE_MINT_TOPIC);
    let balance_transfer_log = test_log(5, &aave_event_decoder::AAVE_BALANCE_TRANSFER_TOPIC);
    let op = Operation {
        operation_id: 0,
        operation_type: OperationType::DeficitCoverage,
        pool_revision: 9,
        pool_event: Some(&pool_log),
        scaled_events: vec![scaled_event(
            &logs,
            2,
            ScaledTokenEventType::CollateralBurn,
            Address::from([0x11; 20]),
            Address::from([0x22; 20]),
            U256::from(7),
            TEST_INDEX,
        )],
        transfer_events: vec![&shared_log, &transfer_log],
        balance_transfer_events: vec![&shared_log, &balance_transfer_log],
        minted_to_treasury_amount: None,
        debt_to_cover: None,
        validation_errors: Vec::new(),
    };

    let mut claimed: HashSet<u64> = HashSet::from([99]);
    op.claim_into(&mut claimed)
        .expect("owned logs carry indices");
    let mut claimed: Vec<u64> = claimed.into_iter().collect();
    claimed.sort_unstable();

    assert_eq!(claimed, vec![1, 2, 3, 4, 5, 99]);
}

// helper: construct a minimal Log for tests.
fn test_log(idx: u64, topic0: &alloy::primitives::B256) -> Log {
    use alloy::primitives::{Bytes, Log as AlloyLog};
    let inner = AlloyLog::new_unchecked(Address::ZERO, vec![*topic0], Bytes::default());
    Log {
        inner,
        block_hash: None,
        block_number: None,
        block_timestamp: None,
        transaction_hash: None,
        transaction_index: None,
        log_index: Some(idx),
        removed: false,
    }
}

/// Explicit default liquidity index for synthetic semantic Mint/Burn fixtures
/// whose test does not care which non-zero ray value rides the wrap.
const TEST_INDEX: U256 = U256::from_limbs([1_000_000_000, 0, 0, 0]);

/// Per-test log arena: owns every synthetic Log an event fixture borrows so
/// the fixture drops with the test body instead of leaking one allocation per
/// call for the process lifetime.
struct TestLogs {
    #[expect(
        clippy::vec_box,
        reason = "each arena Log must keep a stable heap address across Vec growth"
    )]
    logs: std::cell::RefCell<Vec<Box<Log>>>,
}

impl TestLogs {
    fn new() -> Self {
        Self {
            logs: std::cell::RefCell::new(Vec::new()),
        }
    }

    fn log(&self, idx: u64, topic0: &alloy::primitives::B256) -> &Log {
        let mut logs = self.logs.borrow_mut();
        logs.push(Box::new(test_log(idx, topic0)));
        let ptr: *const Log = &raw const **logs.last().expect("the log was just pushed");
        // SAFETY: every arena element is a boxed Log whose heap allocation stays
        // stable until the arena drops; callers only hold the reference inside
        // the test that owns the arena, and nothing removes an element.
        unsafe { &*ptr }
    }
}

/// A standard ERC20 `Transfer` log (emitter = the token contract) — the
/// classification seam's input shape.
fn erc20_transfer_log(idx: u64, token: Address, from: Address, to: Address, value: U256) -> Log {
    use alloy::primitives::{Bytes, Log as AlloyLog, B256};
    let topics = vec![
        aave_event_decoder::ERC20_TRANSFER_TOPIC,
        B256::left_padding_from(from.as_slice()),
        B256::left_padding_from(to.as_slice()),
    ];
    let mut data = vec![0u8; 32];
    value
        .to_be_bytes::<32>()
        .iter()
        .enumerate()
        .for_each(|(i, b)| data[i] = *b);
    let inner = AlloyLog::new_unchecked(token, topics, Bytes::from(data));
    Log {
        inner,
        block_hash: None,
        block_number: Some(100),
        block_timestamp: None,
        transaction_hash: None,
        transaction_index: None,
        log_index: Some(idx),
        removed: false,
    }
}

/// One reserve row a fixture seeds through the typed fixture doors.
struct ReserveSeed {
    underlying: Address,
    a_token: Address,
    v_token: Address,
    a_token_revision: i64,
    v_token_revision: i64,
    liquidity_index: Option<&'static str>,
    borrow_index: Option<&'static str>,
}

/// A market + POOL contract row (valid address) — the minimum the parser's
/// constructor resolves (`pool_revision`) before any classification lookup runs.
fn fresh_db_with_market(pool_revision: i64) -> FixtureDb {
    let (db, _state) = FixtureDb::open_in_memory_for_writes().unwrap();
    let conn = db.lock();
    conn.execute(
        "INSERT INTO aave_v3_markets (id, chain_id, name, active, last_update_block) \
         VALUES (1, 1, 'm', 1, NULL)",
        [],
    )
    .unwrap();
    FixtureDb::apply_contract_inserted_if_absent_on_conn(
        &conn,
        1,
        "POOL",
        &liquidation_fixture_pool().to_checksum(None),
        Some(pool_revision),
    )
    .unwrap();
    drop(conn);
    db
}

/// A market + POOL contract row plus typed ERC-20 and reserve rows.
fn fresh_db_with_market_and_reserves(pool_revision: i64, reserves: &[ReserveSeed]) -> FixtureDb {
    let db = fresh_db_with_market(pool_revision);
    {
        let conn = db.lock();
        for reserve in reserves {
            let underlying_id = FixtureDb::get_or_create_erc20_token_on_conn(
                &conn,
                1,
                &reserve.underlying.to_checksum(None),
                None,
                None,
                None,
            )
            .unwrap();
            let a_token_id = FixtureDb::get_or_create_erc20_token_on_conn(
                &conn,
                1,
                &reserve.a_token.to_checksum(None),
                None,
                None,
                None,
            )
            .unwrap();
            let v_token_id = FixtureDb::get_or_create_erc20_token_on_conn(
                &conn,
                1,
                &reserve.v_token.to_checksum(None),
                None,
                None,
                None,
            )
            .unwrap();
            let asset_id = FixtureDb::apply_reserve_initialized_on_conn(
                &conn,
                1,
                underlying_id,
                a_token_id,
                reserve.a_token_revision,
                v_token_id,
                reserve.v_token_revision,
                None,
                None,
            )
            .unwrap();
            if let Some(liquidity_index) = reserve.liquidity_index {
                conn.execute(
                    "UPDATE aave_v3_assets SET liquidity_index = ?1, borrow_index = ?2 \
                     WHERE id = ?3",
                    rusqlite::params![
                        liquidity_index,
                        reserve.borrow_index.unwrap_or("0"),
                        asset_id
                    ],
                )
                .unwrap();
            }
        }
    }
    db
}

/// A market + POOL contract row — the minimum the parser's constructor
/// resolves (`pool_revision`) before any classification lookup runs.
fn fresh_db_for_classification() -> FixtureDb {
    fresh_db_with_market(9)
}

/// The `Ok(None)` contract: the transfer is skipped ONLY after every
/// classification lookup succeeds and proves the emitter unrelated.
#[test]
fn unrelated_transfer_skips_only_after_successful_classification() {
    let db = fresh_db_for_classification();
    let conn = db.lock();
    let log = erc20_transfer_log(
        0,
        Address::repeat_byte(0x77),
        Address::repeat_byte(0x01),
        Address::repeat_byte(0x02),
        U256::from(5),
    );
    let events = vec![&log];
    let mut substrate =
        crate::updater::run::seed::ChunkSeed::for_tests(&conn, 1, 1, &events).into_substrate();
    let mut parser = TransactionOperationsParser::new(
        1,
        1,
        Address::repeat_byte(0x99),
        None,
        None,
        &mut substrate,
    )
    .unwrap();
    let parsed = parser.parse(&events, [0u8; 32]).unwrap();
    assert!(
        parsed.operations.is_empty(),
        "a proven-unrelated transfer is skipped, never parsed into an operation"
    );
}

/// A classification the seed cannot answer must abort the whole parse (the
/// chunk rolls back) — never degrade into the unrelated-token skip and silently
/// drop the transfer.
#[test]
fn parse_aborts_when_classification_is_outside_the_seed() {
    let db = fresh_db_for_classification();
    let conn = db.lock();
    let log = erc20_transfer_log(
        0,
        Address::repeat_byte(0x77),
        Address::repeat_byte(0x01),
        Address::repeat_byte(0x02),
        U256::from(5),
    );
    let events = vec![&log];
    let mut substrate = crate::updater::run::seed::ChunkSeed::load(&*conn, 1, 1, &[], &[])
        .expect("the classification fixture seed loads")
        .into_substrate();
    let mut parser = TransactionOperationsParser::new(
        1,
        1,
        Address::repeat_byte(0x99),
        None,
        None,
        &mut substrate,
    )
    .unwrap();
    let Err(err) = parser.parse(&events, [0u8; 32]) else {
        panic!("a classification outside the seed must fail the parse, never skip the event")
    };
    assert!(
        matches!(
            err,
            ParseError::IncompleteSeed(_) | ParseError::Substrate(_)
        ),
        "got {err:?}"
    );
}

// ── liquidation engine tests (parity-gate zero-drift surface) ──────────────

/// Construct a LiquidationCall-shape Log for tests: 4 topics
/// (`AAVE_LIQUIDATION_CALL_TOPIC`, `collateralAsset`, `debtAsset`, `user`) + a 4-word
/// data payload whose first word is `debt_to_cover`.
fn liquidation_call_log(
    idx: u64,
    collateral: Address,
    debt: Address,
    user: Address,
    debt_to_cover: U256,
) -> Log {
    use alloy::primitives::{Bytes, Log as AlloyLog, B256};
    let topics = vec![
        aave_event_decoder::AAVE_LIQUIDATION_CALL_TOPIC,
        B256::left_padding_from(collateral.as_slice()),
        B256::left_padding_from(debt.as_slice()),
        B256::left_padding_from(user.as_slice()),
    ];
    let mut data = vec![0u8; 128];
    debt_to_cover
        .to_be_bytes::<32>()
        .iter()
        .enumerate()
        .for_each(|(i, b)| {
            data[32 + i] = *b;
        });
    let inner = AlloyLog::new_unchecked(Address::ZERO, topics, Bytes::from(data));
    Log {
        inner,
        block_hash: None,
        block_number: None,
        block_timestamp: None,
        transaction_hash: None,
        transaction_index: None,
        log_index: Some(idx),
        removed: false,
    }
}

/// Construct a minimal `ScaledTokenEvent` for the liquidation tests. The
/// `token_address` discriminator (= `debt_v_token` / `collateral_a_token`)
/// drives the asset-specific filtering.
fn scaled_event(
    logs: &TestLogs,
    log_idx: u64,
    event_type: ScaledTokenEventType,
    user: Address,
    token_address: Address,
    amount: U256,
    index: U256,
) -> ScaledTokenEvent<'_> {
    let log = logs.log(log_idx, &aave_event_decoder::AAVE_SUPPLY_TOPIC);
    let scaled_index = index;
    let (decoded, from_address, target_address, caller_address) = match event_type {
        ScaledTokenEventType::CollateralMint
        | ScaledTokenEventType::DebtMint
        | ScaledTokenEventType::GhoDebtMint => (
            ScaledTokenEventData::Mint {
                caller: Address::ZERO,
                on_behalf_of: user,
                value: amount,
                balance_increase: U256::ZERO,
                index: scaled_index,
            },
            None,
            None,
            Some(Address::ZERO),
        ),
        ScaledTokenEventType::CollateralBurn
        | ScaledTokenEventType::CollateralInterestBurn
        | ScaledTokenEventType::DebtBurn
        | ScaledTokenEventType::GhoDebtBurn => (
            ScaledTokenEventData::Burn {
                from: user,
                target: Address::ZERO,
                value: amount,
                balance_increase: U256::ZERO,
                index: scaled_index,
            },
            Some(user),
            Some(Address::ZERO),
            None,
        ),
        other => panic!(
            "scaled_event builds semantic Mint/Burn fixtures only; use \
             balance_transfer_event/transfer_to_event for {other:?}"
        ),
    };
    ScaledTokenEvent {
        log,
        decoded,
        event_type,
        token_address,
        user_address: user,
        caller_address,
        from_address,
        target_address,
        amount,
        balance_increase: Some(U256::ZERO),
        index: Some(index),
        log_index: log_idx,
    }
}

/// Variant of `scaled_event` for a Transfer whose `target_address` is NOT
/// the ZERO address — i.e. a collateral movement to a liquidator (not the
/// burn-side pair ERC20 Transfer-to-ZERO). Used by `collect_collateral_events`
/// tests to assert the pair-Transfer filter distinguishes the two cases.
fn transfer_to_event(
    logs: &TestLogs,
    log_idx: u64,
    event_type: ScaledTokenEventType,
    from: Address,
    target: Address,
    token_address: Address,
    amount: U256,
) -> ScaledTokenEvent<'_> {
    let log = logs.log(log_idx, &aave_event_decoder::AAVE_SUPPLY_TOPIC);
    ScaledTokenEvent {
        log,
        decoded: ScaledTokenEventData::Transfer {
            from,
            to: target,
            value: amount,
        },
        event_type,
        token_address,
        user_address: from,
        caller_address: None,
        from_address: Some(from),
        target_address: Some(target),
        amount,
        balance_increase: None,
        index: None,
        log_index: log_idx,
    }
}

/// Construct an index-bearing `BalanceTransfer` fixture — the SCALED report of
/// a balance movement. The same movement's underlying-unit report is
/// [`transfer_to_event`] (the index-less ERC20 `Transfer`).
#[expect(
    clippy::too_many_arguments,
    reason = "fixture constructor names every decoded BalanceTransfer field"
)]
fn balance_transfer_event(
    logs: &TestLogs,
    log_idx: u64,
    event_type: ScaledTokenEventType,
    from: Address,
    to: Address,
    token_address: Address,
    value: U256,
    index: U256,
) -> ScaledTokenEvent<'_> {
    let log = logs.log(log_idx, &aave_event_decoder::AAVE_SUPPLY_TOPIC);
    ScaledTokenEvent {
        log,
        decoded: ScaledTokenEventData::BalanceTransfer {
            from,
            to,
            value,
            index,
        },
        event_type,
        token_address,
        user_address: from,
        caller_address: None,
        from_address: Some(from),
        target_address: Some(to),
        amount: value,
        balance_increase: Some(U256::ZERO),
        index: Some(index),
        log_index: log_idx,
    }
}

// ── per-log ownership classification ──────────────────────────────────────
//
// `EventOwnership::classify` resolves each decoded log's role ONCE: semantic
// Mint/Burn, zero-address companion, or a movement report (the index-less ERC20
// carrier + the scaled `BalanceTransfer`). The operation builders consume those
// dispositions; the tests here pin the decisions themselves.

/// Classification owns the log-index ordering: the same events in reverse
/// order resolve to the same dispositions.
#[test]
fn classify_is_independent_of_input_order() {
    let logs = TestLogs::new();
    let user = Address::from([0xA0; 20]);
    let a_token = Address::from([0xC0; 20]);
    let ray = U256::from(1_000_000_000_u64);
    let ordered = vec![
        transfer_to_event(
            &logs,
            9,
            ScaledTokenEventType::Erc20CollateralTransfer,
            Address::ZERO,
            user,
            a_token,
            U256::from(5),
        ),
        transfer_to_event(
            &logs,
            10,
            ScaledTokenEventType::Erc20CollateralTransfer,
            Address::ZERO,
            user,
            a_token,
            U256::from(5),
        ),
        scaled_event(
            &logs,
            11,
            ScaledTokenEventType::CollateralMint,
            user,
            a_token,
            U256::from(5),
            ray,
        ),
    ];
    let mut reversed = ordered.clone();
    reversed.reverse();
    let from_ordered = EventOwnership::classify(&ordered).expect("ordered events classify");
    let from_reversed =
        EventOwnership::classify(&reversed).expect("reversed events classify the same");
    for event in &ordered {
        assert_eq!(
            from_ordered.disposition(event.log_index),
            from_reversed.disposition(event.log_index),
            "log {} disposition depends only on log order, not slice order",
            event.log_index
        );
    }
    assert_eq!(
        from_reversed.disposition(9),
        Some(EventDisposition::Companion {
            owner: 11,
            side: CompanionSide::Mint
        }),
        "the earliest log claims the semantic companion regardless of slice order"
    );
}

/// One disposition per decoded log: the semantic event, the zero-address
/// companion mirroring it, or the two reports of a movement.
#[test]
#[expect(clippy::too_many_lines)]
fn classify_assigns_one_disposition_per_decoded_log() {
    let logs = TestLogs::new();
    let user = Address::from([0xA0; 20]);
    let recipient = Address::from([0xB0; 20]);
    let a_token = Address::from([0xC0; 20]);
    let ray = U256::from(1_000_000_000_u64);

    let events = vec![
        // Mint: Aave emits the companion ERC20 Transfer BEFORE the Mint.
        transfer_to_event(
            &logs,
            10,
            ScaledTokenEventType::Erc20CollateralTransfer,
            Address::ZERO,
            user,
            a_token,
            U256::from(5),
        ),
        scaled_event(
            &logs,
            11,
            ScaledTokenEventType::CollateralMint,
            user,
            a_token,
            U256::from(5),
            ray,
        ),
        // A standalone movement: ERC20 report + its scaled BalanceTransfer.
        transfer_to_event(
            &logs,
            12,
            ScaledTokenEventType::Erc20CollateralTransfer,
            user,
            recipient,
            a_token,
            U256::from(7),
        ),
        balance_transfer_event(
            &logs,
            13,
            ScaledTokenEventType::CollateralTransfer,
            user,
            recipient,
            a_token,
            U256::from(7),
            ray,
        ),
        // Burn: the companion ERC20 Transfer(user→0x0) PRECEDES the Burn.
        transfer_to_event(
            &logs,
            14,
            ScaledTokenEventType::Erc20CollateralTransfer,
            user,
            Address::ZERO,
            a_token,
            U256::from(5),
        ),
        scaled_event(
            &logs,
            15,
            ScaledTokenEventType::CollateralBurn,
            user,
            a_token,
            U256::from(5),
            TEST_INDEX,
        ),
    ];

    let ownership = EventOwnership::classify(&events).expect("the fixture events classify");

    assert_eq!(
        ownership.len(),
        events.len(),
        "every decoded log has exactly one disposition"
    );
    assert_eq!(
        ownership.disposition(10),
        Some(EventDisposition::Companion {
            owner: 11,
            side: CompanionSide::Mint
        }),
        "the from-0x0 ERC20 Transfer is a typed benign companion of the Mint"
    );
    assert_eq!(
        ownership.disposition(11),
        Some(EventDisposition::SemanticMint)
    );
    assert_eq!(
        ownership.disposition(12),
        Some(EventDisposition::StandaloneTransfer {
            scaled_partner: Some(13)
        }),
        "the ERC20 report carries the movement and names its scaled report"
    );
    assert_eq!(
        ownership.disposition(13),
        Some(EventDisposition::BalanceTransfer {
            underpinned_by: Some(12)
        }),
        "the scaled report is underpinned by the ERC20 report of the same movement"
    );
    assert_eq!(
        ownership.disposition(14),
        Some(EventDisposition::Companion {
            owner: 15,
            side: CompanionSide::Burn
        })
    );
    assert_eq!(
        ownership.disposition(15),
        Some(EventDisposition::SemanticBurn)
    );
}

/// Two movements on the same route can sit in reversed log order relative to
/// their scaled reports; the scaled report's index conversion must tie each
/// underlying report to its own movement, not to the first unpaired report.
#[test]
fn classify_pairs_same_route_movements_by_converted_amount_not_log_order() {
    let logs = TestLogs::new();
    let user = Address::from([0xA0; 20]);
    let treasury = Address::from([0xC0; 20]);
    let a_token = Address::from([0xB0; 20]);
    let two_ray = U256::from(2u32) * U256::from(10).pow(U256::from(27u8));
    let underlying_first = transfer_to_event(
        &logs,
        10,
        ScaledTokenEventType::Erc20CollateralTransfer,
        user,
        treasury,
        a_token,
        U256::from(100u64),
    );
    let underlying_second = transfer_to_event(
        &logs,
        11,
        ScaledTokenEventType::Erc20CollateralTransfer,
        user,
        treasury,
        a_token,
        U256::from(200u64),
    );
    // Reversed log order: the scaled report of the SECOND movement (100 * 2RAY
    // / RAY = 200) comes first, then the scaled report of the FIRST (50 * 2RAY
    // / RAY = 100).
    let scaled_second = balance_transfer_event(
        &logs,
        12,
        ScaledTokenEventType::CollateralTransfer,
        user,
        treasury,
        a_token,
        U256::from(100u64),
        two_ray,
    );
    let scaled_first = balance_transfer_event(
        &logs,
        13,
        ScaledTokenEventType::CollateralTransfer,
        user,
        treasury,
        a_token,
        U256::from(50u64),
        two_ray,
    );
    let events = vec![
        underlying_first,
        underlying_second,
        scaled_second,
        scaled_first,
    ];
    let ownership = EventOwnership::classify(&events).expect("the fixture events classify");
    assert_eq!(
        ownership.disposition(10),
        Some(EventDisposition::StandaloneTransfer {
            scaled_partner: Some(13)
        }),
        "the first underlying report pairs with its own scaled report"
    );
    assert_eq!(
        ownership.disposition(11),
        Some(EventDisposition::StandaloneTransfer {
            scaled_partner: Some(12)
        }),
        "the second underlying report pairs with its own scaled report"
    );
    assert_eq!(
        ownership.disposition(13),
        Some(EventDisposition::BalanceTransfer {
            underpinned_by: Some(10)
        })
    );
    assert_eq!(
        ownership.disposition(12),
        Some(EventDisposition::BalanceTransfer {
            underpinned_by: Some(11)
        })
    );
}

/// Multiple burns in one transaction: every companion names its own burn, so a
/// liquidation's collateral debit can never be confused with a debt burn.
#[test]
fn classify_multiple_burns_each_own_their_companion() {
    let logs = TestLogs::new();
    let user = Address::from([0xA0; 20]);
    let a_token = Address::from([0xB0; 20]);
    let v_token = Address::from([0xC0; 20]);
    let ray = U256::from(1_000_000_000_u64);

    let events = vec![
        transfer_to_event(
            &logs,
            10,
            ScaledTokenEventType::Erc20CollateralTransfer,
            user,
            Address::ZERO,
            a_token,
            U256::from(500),
        ),
        scaled_event(
            &logs,
            11,
            ScaledTokenEventType::CollateralBurn,
            user,
            a_token,
            U256::from(500),
            TEST_INDEX,
        ),
        transfer_to_event(
            &logs,
            12,
            ScaledTokenEventType::Erc20DebtTransfer,
            user,
            Address::ZERO,
            v_token,
            U256::from(2_000),
        ),
        scaled_event(
            &logs,
            13,
            ScaledTokenEventType::DebtBurn,
            user,
            v_token,
            U256::from(2_000),
            ray,
        ),
    ];

    let ownership = EventOwnership::classify(&events).expect("the fixture events classify");

    assert_eq!(
        ownership.disposition(10),
        Some(EventDisposition::Companion {
            owner: 11,
            side: CompanionSide::Burn
        })
    );
    assert_eq!(
        ownership.disposition(12),
        Some(EventDisposition::Companion {
            owner: 13,
            side: CompanionSide::Burn
        })
    );
}

/// Two burns of the SAME user and token each get their own companion: companion
/// assignment is injective, so the second companion can never name a burn that
/// is already owned.
#[test]
fn classify_same_token_burns_claim_distinct_companions() {
    let logs = TestLogs::new();
    let user = Address::from([0xA0; 20]);
    let a_token = Address::from([0xB0; 20]);

    let events = vec![
        transfer_to_event(
            &logs,
            10,
            ScaledTokenEventType::Erc20CollateralTransfer,
            user,
            Address::ZERO,
            a_token,
            U256::from(500),
        ),
        scaled_event(
            &logs,
            11,
            ScaledTokenEventType::CollateralBurn,
            user,
            a_token,
            U256::from(500),
            TEST_INDEX,
        ),
        transfer_to_event(
            &logs,
            12,
            ScaledTokenEventType::Erc20CollateralTransfer,
            user,
            Address::ZERO,
            a_token,
            U256::from(500),
        ),
        scaled_event(
            &logs,
            13,
            ScaledTokenEventType::CollateralBurn,
            user,
            a_token,
            U256::from(500),
            TEST_INDEX,
        ),
    ];

    let ownership = EventOwnership::classify(&events).expect("the fixture events classify");

    assert_eq!(
        ownership.disposition(10),
        Some(EventDisposition::Companion {
            owner: 11,
            side: CompanionSide::Burn
        })
    );
    assert_eq!(
        ownership.disposition(12),
        Some(EventDisposition::Companion {
            owner: 13,
            side: CompanionSide::Burn
        }),
        "the second companion must claim the second burn, never the already-owned first burn"
    );
}

/// stkAAVE (the GHO discount token) emits a single ERC20 `Transfer` and no
/// scaled report: the movement is an unpaired standalone carrier.
#[test]
fn classify_discount_transfer_is_an_unpaired_standalone_carrier() {
    let logs = TestLogs::new();
    let sender = Address::from([0xA0; 20]);
    let recipient = Address::from([0xB0; 20]);
    let stk_aave = Address::from([0xC0; 20]);

    let events = vec![transfer_to_event(
        &logs,
        10,
        ScaledTokenEventType::DiscountTransfer,
        sender,
        recipient,
        stk_aave,
        U256::from(42),
    )];

    let ownership = EventOwnership::classify(&events).expect("the fixture events classify");

    assert_eq!(
        ownership.disposition(10),
        Some(EventDisposition::StandaloneTransfer {
            scaled_partner: None
        })
    );
}

/// Same-value distinct movements are independently owned: ownership keys on the
/// movement's addresses, never on its amount.
#[test]
fn classify_same_value_distinct_movements_stay_independent() {
    let logs = TestLogs::new();
    let user = Address::from([0xA0; 20]);
    let recipient = Address::from([0xB0; 20]);
    let a_token = Address::from([0xC0; 20]);
    let amount = U256::from(1_000);

    let events = vec![
        transfer_to_event(
            &logs,
            10,
            ScaledTokenEventType::Erc20CollateralTransfer,
            user,
            Address::ZERO,
            a_token,
            amount,
        ),
        scaled_event(
            &logs,
            11,
            ScaledTokenEventType::CollateralBurn,
            user,
            a_token,
            amount,
            TEST_INDEX,
        ),
        transfer_to_event(
            &logs,
            12,
            ScaledTokenEventType::Erc20CollateralTransfer,
            user,
            recipient,
            a_token,
            amount,
        ),
    ];

    let ownership = EventOwnership::classify(&events).expect("the fixture events classify");

    assert_eq!(
        ownership.disposition(10),
        Some(EventDisposition::Companion {
            owner: 11,
            side: CompanionSide::Burn
        }),
        "the zero-side report of the burn is the burn's companion"
    );
    assert_eq!(
        ownership.disposition(12),
        Some(EventDisposition::StandaloneTransfer {
            scaled_partner: None
        }),
        "an equal-valued transfer to a real recipient is its own movement"
    );
}

/// Duplicate ownership rejection: two identical ERC20 reports of one movement
/// share exactly one scaled report. The first log-order carrier owns it; the
/// second is a typed duplicate of that carrier and can never emit.
#[test]
fn classify_types_a_duplicate_carrier_and_keeps_one_owner() {
    let logs = TestLogs::new();
    let sender = Address::from([0xA0; 20]);
    let recipient = Address::from([0xB0; 20]);
    let a_token = Address::from([0xC0; 20]);
    let ray = U256::from(1_000_000_000_u64);

    let events = vec![
        transfer_to_event(
            &logs,
            10,
            ScaledTokenEventType::Erc20CollateralTransfer,
            sender,
            recipient,
            a_token,
            U256::from(7),
        ),
        transfer_to_event(
            &logs,
            11,
            ScaledTokenEventType::Erc20CollateralTransfer,
            sender,
            recipient,
            a_token,
            U256::from(7),
        ),
        balance_transfer_event(
            &logs,
            12,
            ScaledTokenEventType::CollateralTransfer,
            sender,
            recipient,
            a_token,
            U256::from(7),
            ray,
        ),
    ];

    let ownership = EventOwnership::classify(&events).expect("the fixture events classify");

    assert_eq!(
        ownership.disposition(10),
        Some(EventDisposition::StandaloneTransfer {
            scaled_partner: Some(12)
        })
    );
    assert_eq!(
        ownership.disposition(11),
        Some(EventDisposition::DuplicateCarrier { owner: 10 }),
        "the second report of the same movement names the first carrier and \
         never becomes a second carrier"
    );
    assert_eq!(
        ownership.disposition(12),
        Some(EventDisposition::BalanceTransfer {
            underpinned_by: Some(10)
        })
    );
}

/// A repeated underlying-unit report over the same route with a DIFFERENT
/// amount is still a typed duplicate of the carrier: it must not become an
/// unscaled standalone operation beside the real scaled report.
#[test]
fn classify_types_a_route_duplicate_carrier_even_when_the_amount_differs() {
    let logs = TestLogs::new();
    let sender = Address::from([0xA0; 20]);
    let recipient = Address::from([0xB0; 20]);
    let a_token = Address::from([0xC0; 20]);
    let ray = U256::from(1_000_000_000_u64);

    let events = vec![
        transfer_to_event(
            &logs,
            10,
            ScaledTokenEventType::Erc20CollateralTransfer,
            sender,
            recipient,
            a_token,
            U256::from(7),
        ),
        transfer_to_event(
            &logs,
            11,
            ScaledTokenEventType::Erc20CollateralTransfer,
            sender,
            recipient,
            a_token,
            U256::from(8),
        ),
        balance_transfer_event(
            &logs,
            12,
            ScaledTokenEventType::CollateralTransfer,
            sender,
            recipient,
            a_token,
            U256::from(7),
            ray,
        ),
    ];

    let ownership = EventOwnership::classify(&events).expect("the fixture events classify");

    assert_eq!(
        ownership.disposition(10),
        Some(EventDisposition::StandaloneTransfer {
            scaled_partner: Some(12)
        })
    );
    assert_eq!(
        ownership.disposition(11),
        Some(EventDisposition::DuplicateCarrier { owner: 10 }),
        "a second report over the same route is a duplicate even with another amount"
    );
    assert_eq!(
        ownership.disposition(12),
        Some(EventDisposition::BalanceTransfer {
            underpinned_by: Some(10)
        })
    );

    let ops = transfer_operations(&events, &HashSet::new());
    assert_eq!(
        ops.len(),
        1,
        "only the carrier emits a standalone operation"
    );
    assert_eq!(ops[0].scaled_events[0].log_index, 10);
    assert_eq!(ops[0].balance_transfer_events.len(), 1);
}

/// Log order is not the ownership key: a scaled report emitted BEFORE its ERC20
/// report still pairs into the one movement, with the ERC20 as the carrier.
#[test]
fn classify_pairs_scaled_report_emitted_before_its_erc20_report() {
    let logs = TestLogs::new();
    let sender = Address::from([0xA0; 20]);
    let recipient = Address::from([0xB0; 20]);
    let a_token = Address::from([0xC0; 20]);
    let ray = U256::from(1_000_000_000_u64);

    let events = vec![
        balance_transfer_event(
            &logs,
            10,
            ScaledTokenEventType::CollateralTransfer,
            sender,
            recipient,
            a_token,
            U256::from(7),
            ray,
        ),
        transfer_to_event(
            &logs,
            11,
            ScaledTokenEventType::Erc20CollateralTransfer,
            sender,
            recipient,
            a_token,
            U256::from(7),
        ),
    ];

    let ownership = EventOwnership::classify(&events).expect("the fixture events classify");

    assert_eq!(
        ownership.disposition(10),
        Some(EventDisposition::BalanceTransfer {
            underpinned_by: Some(11)
        })
    );
    assert_eq!(
        ownership.disposition(11),
        Some(EventDisposition::StandaloneTransfer {
            scaled_partner: Some(10)
        })
    );
}

// ── standalone-transfer operation ownership ───────────────────────────────

/// Build the standalone transfer operations for one fixture event set, with
/// event ownership derived from the same events and a fresh operation id.
fn transfer_operations<'a>(
    events: &[ScaledTokenEvent<'a>],
    assigned: &HashSet<u64>,
) -> Vec<Operation<'a>> {
    let ownership = EventOwnership::classify(events).expect("the fixture events classify");
    let mut next_op_id = 0;
    TransactionOperationsParser::create_transfer_operations(
        9,
        events,
        &ownership,
        assigned,
        &mut next_op_id,
    )
}

/// The standalone operation carries the movement's ERC20 report and rides the
/// scaled report as its scaling partner.
#[test]
fn standalone_transfer_builds_one_operation_from_the_paired_reports() {
    let logs = TestLogs::new();
    let sender = Address::from([0xA0; 20]);
    let recipient = Address::from([0xB0; 20]);
    let a_token = Address::from([0xC0; 20]);
    let ray = U256::from(1_000_000_000_u64);

    let events = vec![
        transfer_to_event(
            &logs,
            12,
            ScaledTokenEventType::Erc20CollateralTransfer,
            sender,
            recipient,
            a_token,
            U256::from(7),
        ),
        balance_transfer_event(
            &logs,
            13,
            ScaledTokenEventType::CollateralTransfer,
            sender,
            recipient,
            a_token,
            U256::from(7),
            ray,
        ),
    ];
    let ops = transfer_operations(&events, &HashSet::new());

    assert_eq!(ops.len(), 1, "one movement → exactly one operation");
    assert_eq!(ops[0].operation_type, OperationType::BalanceTransfer);
    assert_eq!(
        ops[0].scaled_events[0].log_index, 12,
        "the ERC20 report is the carrier"
    );
    assert_eq!(ops[0].balance_transfer_events.len(), 1);
    assert_eq!(
        log_idx_value(ops[0].balance_transfer_events[0]).expect("log carries an index"),
        13
    );
}

/// A movement whose scaled report is already claimed by an earlier operation
/// (the liquidation protocol-fee movement) belongs to that operation. Building
/// a standalone operation here would apply the fee a second time.
#[test]
fn standalone_transfer_skips_a_movement_owned_by_another_operation() {
    let logs = TestLogs::new();
    let user = Address::from([0xA0; 20]);
    let treasury = Address::from([0xB0; 20]);
    let a_token = Address::from([0xC0; 20]);
    let underlying = U256::from(5_815_314_991_815_639u64);
    let scaled = U256::from(5_812_238_924_384_490u64);
    let index = (U256::from(10u8).pow(U256::from(27u8)) * underlying) / scaled;

    let events = vec![
        transfer_to_event(
            &logs,
            11,
            ScaledTokenEventType::Erc20CollateralTransfer,
            user,
            treasury,
            a_token,
            underlying,
        ),
        balance_transfer_event(
            &logs,
            12,
            ScaledTokenEventType::CollateralTransfer,
            user,
            treasury,
            a_token,
            scaled,
            index,
        ),
    ];
    let assigned = HashSet::from([12_u64]); // collected by the liquidation operation

    let ops = transfer_operations(&events, &assigned);

    assert!(
        ops.is_empty(),
        "the liquidation owns the fee movement; a standalone op would double-apply it"
    );
}

/// Duplicate carriers of one movement emit exactly one operation: the repeat is
/// a typed benign ignore, never a second standalone carrier.
#[test]
fn standalone_transfer_emits_one_operation_for_duplicate_carriers() {
    let logs = TestLogs::new();
    let sender = Address::from([0xA0; 20]);
    let recipient = Address::from([0xB0; 20]);
    let a_token = Address::from([0xC0; 20]);
    let ray = U256::from(1_000_000_000_u64);

    let events = vec![
        transfer_to_event(
            &logs,
            10,
            ScaledTokenEventType::Erc20CollateralTransfer,
            sender,
            recipient,
            a_token,
            U256::from(7),
        ),
        transfer_to_event(
            &logs,
            11,
            ScaledTokenEventType::Erc20CollateralTransfer,
            sender,
            recipient,
            a_token,
            U256::from(7),
        ),
        balance_transfer_event(
            &logs,
            12,
            ScaledTokenEventType::CollateralTransfer,
            sender,
            recipient,
            a_token,
            U256::from(7),
            ray,
        ),
    ];
    let ops = transfer_operations(&events, &HashSet::new());

    assert_eq!(ops.len(), 1, "duplicate carriers describe one movement");
    assert_eq!(ops[0].scaled_events[0].log_index, 10);
    assert_eq!(ops[0].balance_transfer_events.len(), 1);
}

/// A duplicate carrier never emits, even when the movement's scaled report is
/// already claimed by another operation (the liquidation protocol-fee case):
/// the duplicate is ignored regardless of claim state, so the apply path never
/// sees the same movement twice.
#[test]
fn standalone_transfer_never_emits_a_duplicate_of_a_claimed_movement() {
    let logs = TestLogs::new();
    let sender = Address::from([0xA0; 20]);
    let recipient = Address::from([0xB0; 20]);
    let a_token = Address::from([0xC0; 20]);
    let ray = U256::from(1_000_000_000_u64);

    let events = vec![
        transfer_to_event(
            &logs,
            10,
            ScaledTokenEventType::Erc20CollateralTransfer,
            sender,
            recipient,
            a_token,
            U256::from(7),
        ),
        transfer_to_event(
            &logs,
            11,
            ScaledTokenEventType::Erc20CollateralTransfer,
            sender,
            recipient,
            a_token,
            U256::from(7),
        ),
        balance_transfer_event(
            &logs,
            12,
            ScaledTokenEventType::CollateralTransfer,
            sender,
            recipient,
            a_token,
            U256::from(7),
            ray,
        ),
    ];
    let assigned = HashSet::from([12_u64]); // collected by the liquidation operation

    let ops = transfer_operations(&events, &assigned);

    assert!(
        ops.is_empty(),
        "a claimed movement's duplicate must not emit; the apply path already saw the movement"
    );
}

/// A semantic Mint/Burn's zero-address companion never becomes a standalone
/// operation, even when no Pool-event builder claimed either event.
#[test]
fn standalone_transfer_never_applies_a_semantic_companion() {
    let logs = TestLogs::new();
    let user = Address::from([0xA0; 20]);
    let a_token = Address::from([0xC0; 20]);

    let events = vec![
        transfer_to_event(
            &logs,
            10,
            ScaledTokenEventType::Erc20CollateralTransfer,
            user,
            Address::ZERO,
            a_token,
            U256::from(500),
        ),
        scaled_event(
            &logs,
            11,
            ScaledTokenEventType::CollateralBurn,
            user,
            a_token,
            U256::from(500),
            TEST_INDEX,
        ),
    ];
    let ops = transfer_operations(&events, &HashSet::new());

    assert!(
        ops.is_empty(),
        "the Burn carries the debit; its companion Transfer is benign-ignored"
    );
}

/// stkAAVE transfers keep their dedicated operation type and have no scaling
/// partner.
#[test]
fn standalone_discount_transfer_builds_stk_aave_operation() {
    let logs = TestLogs::new();
    let sender = Address::from([0xA0; 20]);
    let recipient = Address::from([0xB0; 20]);
    let stk_aave = Address::from([0xC0; 20]);

    let events = vec![transfer_to_event(
        &logs,
        10,
        ScaledTokenEventType::DiscountTransfer,
        sender,
        recipient,
        stk_aave,
        U256::from(42),
    )];
    let ops = transfer_operations(&events, &HashSet::new());

    assert_eq!(ops.len(), 1);
    assert_eq!(ops[0].operation_type, OperationType::StkAaveTransfer);
    assert_eq!(ops[0].balance_transfer_events.len(), 0);
}

/// `SINGLE` pattern: one `LiquidationCall` → one debt Burn for the same user.
/// `collect_debt_movements` with `user_liquidation_count == 1` collects ALL
/// debt burns for the user (no asset filter) — handles bad-debt
/// multi-asset burns from `_burnBadDebt()`.
#[test]
fn collect_debt_movements_single_user_one_burn() {
    let logs = TestLogs::new();
    let user = Address::from([0xA0; 20]);
    let v_token = Address::from([0xB0; 20]);
    let burn = scaled_event(
        &logs,
        10,
        ScaledTokenEventType::DebtBurn,
        user,
        v_token,
        U256::from(1_000),
        U256::from(1_000_000_000u64),
    );
    let events = vec![burn];
    let mut assigned = HashSet::new();
    let analysis = HashMap::new();
    let calls = root_call_census(&events, 100);
    let scope = scope_at(100, &calls);
    let burns = TransactionOperationsParser::collect_debt_movements(
        user,
        Some(v_token),
        &events,
        &mut assigned,
        &analysis,
        1,
        &scope,
        &calls,
    )
    .expect("a positive-index DebtBurn parses");
    assert_eq!(burns.len(), 1);
    assert_eq!(burns[0].log_index, 10);
    assert!(assigned.contains(&10));
}

/// `COMBINED_BURN` pattern: N liquidations share 1 burn — the frame that
/// emitted the burn owns it; another liquidation frame with no movement owns
/// none.
#[test]
fn collect_debt_movements_combined_burn_pattern() {
    let logs = TestLogs::new();
    let user = Address::from([0xA0; 20]);
    let v_token = Address::from([0xB0; 20]);
    // 1 burn covering 2 liquidations (the COMBINED_BURN case).
    let combined_burn = scaled_event(
        &logs,
        100,
        ScaledTokenEventType::DebtBurn,
        user,
        v_token,
        U256::from(2_000),
        U256::from(1_000_000_000u64),
    );
    // An unrelated burn on a different vToken — must NOT be collected
    // (asset-specific filter for multi-liquidation users).
    let other_vtoken = Address::from([0xC0; 20]);
    let other_burn = scaled_event(
        &logs,
        200,
        ScaledTokenEventType::DebtBurn,
        user,
        other_vtoken,
        U256::from(999),
        U256::from(1_000_000_000u64),
    );
    let events = vec![combined_burn, other_burn];
    let mut assigned = HashSet::new();
    let mut analysis = HashMap::new();
    analysis.insert((user, v_token), 2usize); // 2 liquidations for this asset
    let calls = call_census(&[], [100, 200, 300]).stating_more(call_census(&[1], [400]));
    let first_scope = scope_at(300, &calls);
    let burns0 = TransactionOperationsParser::collect_debt_movements(
        user,
        Some(v_token),
        &events,
        &mut assigned,
        &analysis,
        2,
        &first_scope,
        &calls,
    )
    .expect("the combined burn parses");
    assert_eq!(
        burns0.len(),
        1,
        "COMBINED_BURN: the frame that emitted the burn owns it"
    );
    assert_eq!(burns0[0].log_index, 100);
    let second_scope = scope_at(400, &calls);
    let burns1 = TransactionOperationsParser::collect_debt_movements(
        user,
        Some(v_token),
        &events,
        &mut assigned,
        &analysis,
        2,
        &second_scope,
        &calls,
    )
    .expect("the second liquidation's pass parses");
    assert!(
        burns1.is_empty(),
        "the frame that emitted no movement owns none"
    );
    // Unrelated-vToken burn must NEVER have been touched.
    assert!(!assigned.contains(&200));
}

/// `SEPARATE_BURNS` pattern: N liquidations → N burns, one per liquidation.
/// `liquidation_count_for_asset == total_burn_count`; each burn belongs to the
/// `LiquidationCall` whose call frame emitted it, never to log order or amount.
#[test]
fn collect_debt_movements_separate_burns_pattern() {
    let logs = TestLogs::new();
    let user = Address::from([0xA0; 20]);
    let v_token = Address::from([0xB0; 20]);
    // Deliberately inverted amounts: the pairing must follow the call scope, not
    // the movement's amount or its log position.
    let b0 = scaled_event(
        &logs,
        10,
        ScaledTokenEventType::DebtBurn,
        user,
        v_token,
        U256::from(2000),
        U256::from(1_000_000_000u64),
    );
    let b1 = scaled_event(
        &logs,
        20,
        ScaledTokenEventType::DebtBurn,
        user,
        v_token,
        U256::from(1000),
        U256::from(1_000_000_000u64),
    );
    let events = vec![b1, b0];
    let mut assigned = HashSet::new();
    let mut analysis = HashMap::new();
    analysis.insert((user, v_token), 2usize);
    let calls = call_census(&[1], [10, 100]).stating_more(call_census(&[2], [20, 200]));
    // Call [1] closes at 100 and owns burn log 10.
    let scope0 = scope_at(100, &calls);
    let burns0 = TransactionOperationsParser::collect_debt_movements(
        user,
        Some(v_token),
        &events,
        &mut assigned,
        &analysis,
        2,
        &scope0,
        &calls,
    )
    .expect("the first separate burn parses");
    assert_eq!(burns0.len(), 1);
    assert_eq!(burns0[0].log_index, 10);
    // Call [2] closes at 200 and owns burn log 20.
    let scope1 = scope_at(200, &calls);
    let burns1 = TransactionOperationsParser::collect_debt_movements(
        user,
        Some(v_token),
        &events,
        &mut assigned,
        &analysis,
        2,
        &scope1,
        &calls,
    )
    .expect("the second separate burn parses");
    assert_eq!(burns1.len(), 1);
    assert_eq!(burns1[0].log_index, 20);
}

/// A `DebtBurn` whose ray-scale `index` is zero refuses at the parse, in
/// every build: the index is the event's own statement and the parse is its only
/// check, so a zero must never survive into a later position mismatch. The
/// refusal leaves the claim set untouched — a refused burn is never claimed.
#[test]
fn collect_debt_movements_refuses_a_zero_index_debt_burn() {
    let logs = TestLogs::new();
    let user = Address::from([0xA0; 20]);
    let v_token = Address::from([0xB0; 20]);
    let burn = scaled_event(
        &logs,
        10,
        ScaledTokenEventType::DebtBurn,
        user,
        v_token,
        U256::from(1_000),
        U256::ZERO,
    );
    let events = vec![burn];
    let mut assigned = HashSet::new();
    let analysis = HashMap::new();
    let calls = root_call_census(&events, 100);
    let scope = scope_at(100, &calls);

    let err = TransactionOperationsParser::collect_debt_movements(
        user,
        Some(v_token),
        &events,
        &mut assigned,
        &analysis,
        1,
        &scope,
        &calls,
    )
    .expect_err("a zero-index DebtBurn is a typed refusal, never a parsed burn");

    match err {
        ParseError::IllFormedEvent {
            log_index,
            event,
            detail,
        } => {
            assert_eq!(log_index, 10, "the refusal names the event's own log");
            assert_eq!(event, "DebtBurn");
            assert!(detail.contains("index"), "states the field: {detail}");
        }
        other => panic!("expected the typed event refusal, got {other:?}"),
    }
    assert!(
        assigned.is_empty(),
        "a refused burn is never entered in the claim set"
    );
}

/// The `SEPARATE_BURNS` branch carries its own assignment; a zero index there
/// is the same typed refusal, and the refusal precedes the claim.
#[test]
fn collect_debt_movements_separate_burns_refuses_a_zero_index_burn() {
    let logs = TestLogs::new();
    let user = Address::from([0xA0; 20]);
    let v_token = Address::from([0xB0; 20]);
    let first = scaled_event(
        &logs,
        10,
        ScaledTokenEventType::DebtBurn,
        user,
        v_token,
        U256::from(1000),
        U256::from(1_000_000_000u64),
    );
    let second = scaled_event(
        &logs,
        20,
        ScaledTokenEventType::DebtBurn,
        user,
        v_token,
        U256::from(2000),
        U256::ZERO,
    );
    let events = vec![first, second];
    let mut assigned = HashSet::new();
    let mut analysis = HashMap::new();
    analysis.insert((user, v_token), 2usize);
    let calls = call_census(&[1], [10, 100]).stating_more(call_census(&[2], [20, 200]));
    let scope = scope_at(200, &calls);

    let err = TransactionOperationsParser::collect_debt_movements(
        user,
        Some(v_token),
        &events,
        &mut assigned,
        &analysis,
        2,
        &scope,
        &calls,
    )
    .expect_err("the second liquidation's burn states no index");

    assert!(
        matches!(err, ParseError::IllFormedEvent { log_index: 20, .. }),
        "got {err:?}"
    );
    assert!(
        !assigned.contains(&20),
        "the refused burn is never entered in the claim set"
    );
}

/// `analyze_user_liquidation_count`: counts `LiquidationCall` events per
/// user (not per asset-pair). When `user_liquidation_count == 1`, ALL
/// debt burns for that user are collected (no asset filter — bad-debt
/// `_burnBadDebt()` across multiple debt positions).
#[test]
fn analyze_user_liquidation_count_counts_per_user() {
    let user_a = Address::from([0xA0; 20]);
    let user_b = Address::from([0xB0; 20]);
    let debt_weth = Address::from([0xC0; 20]);
    let debt_dai = Address::from([0xD0; 20]);
    let collateral = Address::from([0xE0; 20]);
    // User A: 2 liquidations (multi-asset pair).
    let a1 = liquidation_call_log(10, collateral, debt_weth, user_a, U256::from(1000));
    let a2 = liquidation_call_log(20, collateral, debt_dai, user_a, U256::from(2000));
    // User B: 1 liquidation (single, bad-debt path).
    let b1 = liquidation_call_log(30, collateral, debt_weth, user_b, U256::from(500));
    let events: Vec<&Log> = vec![&a1, &a2, &b1];
    let counts =
        TransactionOperationsParser::analyze_user_liquidation_count(&events, Address::ZERO);
    assert_eq!(counts.get(&user_a), Some(&2));
    assert_eq!(counts.get(&user_b), Some(&1));
}

/// `LiquidationCallScope` names the call frame that closed a liquidation: its
/// logs are the frame's whole execution subtree before the `LiquidationCall`,
/// so sibling calls own disjoint logs and a nested sub-call is inside its
/// parent's scope.
#[test]
fn liquidation_call_scopes_follow_the_execution_subtree() {
    let calls = call_census(&[0], [5, 10, 11])
        .stating_more(call_census(&[1], [20, 30]))
        .stating_more(call_census(&[1, 0], [21, 22]));

    let first = scope_at(10, &calls);
    let second = scope_at(30, &calls);

    assert!(
        first.owns(5, &calls),
        "the first liquidation owns the frame's opening logs"
    );
    assert!(!first.owns(10, &calls), "an anchor belongs to no scope");
    assert!(
        !first.owns(11, &calls),
        "a log after the anchor is outside it"
    );
    assert!(!first.owns(20, &calls), "a sibling frame is another scope");
    assert!(
        second.owns(20, &calls),
        "the second scope owns its own frame's logs"
    );
    assert!(
        second.owns(21, &calls),
        "a nested sub-call's logs are inside the frame that emitted the anchor"
    );
    assert!(!second.owns(30, &calls));
    assert!(
        !first.owns(21, &calls),
        "scopes never overlap across sibling frames"
    );
    assert!(
        !LiquidationCallScope::closing_at(10, &calls).is_some_and(|scope| scope.owns(20, &calls)),
        "a log the trace does not attribute is nobody's"
    );
}

/// `collect_collateral_events`: the `collateral_burn` vs `collateral_transfers`
/// split. A liquidator's credit arrives as the movement's scaled
/// `BalanceTransfer` report (or a `Mint` when `receiveAToken=true`); the
/// index-less ERC20 report of that movement is never an operation source inside
/// a liquidation.
#[test]
fn collect_collateral_events_burn_vs_transfers_split() {
    let logs = TestLogs::new();
    let user = Address::from([0xA0; 20]);
    let a_token = Address::from([0xB0; 20]);
    let other_atoken = Address::from([0xC0; 20]);
    let liquidator = Address::from([0xD0; 20]);
    // The burn for this liquidation's aToken.
    let burn = scaled_event(
        &logs,
        10,
        ScaledTokenEventType::CollateralBurn,
        user,
        a_token,
        U256::from(500),
        TEST_INDEX,
    );
    // The underlying-unit report of collateral moved to the liquidator. The
    // Burn carries the user's debit; an index-less report never carries a
    // liquidation movement (the scaled report does).
    let transfer = transfer_to_event(
        &logs,
        11,
        ScaledTokenEventType::Erc20CollateralTransfer,
        user,
        liquidator,
        a_token,
        U256::from(500),
    );
    // A burn on a different aToken (user multi-liquidated) — must NOT be collected.
    let other_burn = scaled_event(
        &logs,
        12,
        ScaledTokenEventType::CollateralBurn,
        user,
        other_atoken,
        U256::from(999),
        TEST_INDEX,
    );
    let events = vec![burn, transfer, other_burn];
    let ownership = EventOwnership::classify(&events).expect("the fixture events classify");
    let assigned = HashSet::new();
    let census = root_call_census(&events, 100);
    let scope = scope_at(100, &census);
    let scan = TransactionOperationsParser::collect_collateral_events(
        user, a_token, &events, &ownership, &scope, &census, &assigned,
    );
    assert!(
        scan.burn.is_some(),
        "collateral_burn found for this liquidation's aToken"
    );
    assert_eq!(scan.burn.unwrap().log_index, 10);
    assert_eq!(
        scan.transfers.len(),
        0,
        "the index-less ERC20 report of a collateral movement is not a \
         liquidation collateral event: the Burn carries the debit and the \
         scaled BalanceTransfer report carries the moved balance"
    );
    assert!(
        assigned.is_empty(),
        "the collector consumes the disposition; it never writes claims back"
    );
}

/// The Aave V3 protocol fee is one balance movement reported twice: the
/// standard ERC20 `Transfer(user→treasury, fee_underlying)` and Aave's native
/// `BalanceTransfer(user→treasury, fee_scaled, liquidity_index)`.
/// `collect_collateral_events` collects the scaled report only — collecting both
/// reports would debit the user and credit the treasury twice.
#[test]
fn collect_collateral_events_skips_erc20_fee_transfer_to_treasury_in_liquidation() {
    let logs = TestLogs::new();
    let user = Address::from([0xA0; 20]);
    let a_token = Address::from([0xB0; 20]);
    // The Aave V3 treasury (verified on mainnet as 0x464C71f6...e18c —
    // recipient of all protocol-fee Transfers in LiquidationCall logs).
    let treasury = Address::from([0xC0; 20]);
    // Collateral Burn (user's full liquidation scaled amount minus fee).
    let burn = scaled_event(
        &logs,
        10,
        ScaledTokenEventType::CollateralBurn,
        user,
        a_token,
        U256::from(500_000),
        U256::from(1_000_500_000u64),
    );
    // The fee's underlying-unit report: applying this as well as the scaled
    // report below would over-debit the user and over-credit the treasury by
    // exactly the fee.
    let fee_underlying_amount = U256::from(5_815_314_991_815_639u64);
    let erc20_fee_transfer = transfer_to_event(
        &logs,
        11,
        ScaledTokenEventType::Erc20CollateralTransfer,
        user,
        treasury,
        a_token,
        fee_underlying_amount,
    );
    // The same movement's scaled report — value × index / RAY ≈ the ERC20
    // report's amount (within ray-floor rounding).
    let fee_scaled_amount = U256::from(5_812_238_924_384_490u64);
    let index =
        (U256::from(10u8).pow(U256::from(27u8)) * fee_underlying_amount) / fee_scaled_amount;
    let bt_fee_transfer = balance_transfer_event(
        &logs,
        12,
        ScaledTokenEventType::CollateralTransfer,
        user,
        treasury,
        a_token,
        fee_scaled_amount,
        index,
    );
    let events = vec![burn, erc20_fee_transfer, bt_fee_transfer];
    let ownership = EventOwnership::classify(&events).expect("the fixture events classify");
    let assigned = HashSet::new();
    let census = root_call_census(&events, 100);
    let scope = scope_at(100, &census);
    let scan = TransactionOperationsParser::collect_collateral_events(
        user, a_token, &events, &ownership, &scope, &census, &assigned,
    );
    // Burn must be found.
    assert_eq!(scan.burn.unwrap().log_index, 10);
    // ONLY the scaled report is collected — the ERC20 report is a benign mirror.
    assert_eq!(
        scan.transfers.len(),
        1,
        "only the scaled report of the fee movement is collected; \
         the ERC20 report is the same movement's underlying-unit mirror"
    );
    assert_eq!(
        scan.transfers[0].log_index, 12,
        "the collected transfer is the BalanceTransfer report"
    );
    assert_eq!(
        ownership.disposition(12),
        Some(EventDisposition::BalanceTransfer {
            underpinned_by: Some(11)
        }),
        "the classification ties the fee's two reports into one movement"
    );
    assert!(
        assigned.is_empty(),
        "the collector no longer claims the mirror report: standalone transfer \
         skips the movement because the liquidation owns its scaled report"
    );
}

/// A burn's zero-side companion report (the ERC20 `Transfer user→0x0`) is
/// benign-ignored: the `Burn` is the sole operational debit. The collector must
/// neither collect the companion nor rewrite the claim set to remember it.
#[test]
fn collect_collateral_events_filters_burn_side_pair_transfer_to_zero() {
    let logs = TestLogs::new();
    let user = Address::from([0xA0; 20]);
    let a_token = Address::from([0xB0; 20]);
    // The CollateralBurn event.
    let burn = scaled_event(
        &logs,
        10,
        ScaledTokenEventType::CollateralBurn,
        user,
        a_token,
        U256::from(500),
        TEST_INDEX,
    );
    // The paired ERC20 Transfer user→0x0 (the burn-side companion).
    let pair_transfer = transfer_to_event(
        &logs,
        11,
        ScaledTokenEventType::Erc20CollateralTransfer,
        user,
        Address::ZERO,
        a_token,
        U256::from(500),
    );
    let events = vec![burn, pair_transfer];
    let ownership = EventOwnership::classify(&events).expect("the fixture events classify");
    let assigned = HashSet::new();
    let census = root_call_census(&events, 100);
    let scope = scope_at(100, &census);
    let scan = TransactionOperationsParser::collect_collateral_events(
        user, a_token, &events, &ownership, &scope, &census, &assigned,
    );
    assert!(scan.burn.is_some(), "burn collected");
    assert_eq!(scan.burn.unwrap().log_index, 10);
    assert_eq!(
        scan.transfers.len(),
        0,
        "the burn's companion report is benign-ignored by disposition"
    );
    assert_eq!(
        ownership.disposition(11),
        Some(EventDisposition::Companion {
            owner: 10,
            side: CompanionSide::Burn
        })
    );
    assert!(
        assigned.is_empty(),
        "no write-back: the companion is excluded by its disposition, not by a claim"
    );
}

/// `collect_collateral_events`: when collateral is moved (no burn), the scaled
/// report is collected and the burn is `None`.
#[test]
fn collect_collateral_events_no_burn_only_transfers() {
    let logs = TestLogs::new();
    let user = Address::from([0xA0; 20]);
    let a_token = Address::from([0xB0; 20]);
    let liquidator = Address::from([0xD0; 20]);
    let transfer = balance_transfer_event(
        &logs,
        11,
        ScaledTokenEventType::CollateralTransfer,
        user,
        liquidator,
        a_token,
        U256::from(500),
        U256::from(1_000_000_000u64),
    );
    let events = vec![transfer];
    let ownership = EventOwnership::classify(&events).expect("the fixture events classify");
    let assigned = HashSet::new();
    let census = root_call_census(&events, 100);
    let scope = scope_at(100, &census);
    let scan = TransactionOperationsParser::collect_collateral_events(
        user, a_token, &events, &ownership, &scope, &census, &assigned,
    );
    assert!(
        scan.burn.is_none(),
        "no burn — collateral moved via transfer"
    );
    assert_eq!(scan.transfers.len(), 1);
    assert_eq!(scan.transfers[0].log_index, 11);
}

// ── the collateral refusal's diagnostics ──────────────────────────────────
//
// A liquidation with no collateral event refuses with a payload naming the
// `LiquidationCall` anchor, the call frame the scan was bounded to, and why
// every in-call candidate was rejected. Its consumer is one `AAVE-PARSE-FAIL`
// event (`updater/run/resolver.rs`), so it stays single-line and bounded.

/// The pool the refusal fixtures' parser is constructed for.
fn liquidation_fixture_pool() -> Address {
    Address::repeat_byte(0x99)
}

/// Seed the rows `create_liquidation_operation`'s sibling lookups read: the
/// market, the `POOL` revision, and one reserve row per asset (the collateral
/// asset resolves to `a_token`, the debt asset to `v_token`).
fn fresh_db_with_liquidation_reserves(
    collateral_asset: Address,
    a_token: Address,
    debt_asset: Address,
    v_token: Address,
) -> FixtureDb {
    fresh_db_with_market_and_reserves(
        9,
        &[
            ReserveSeed {
                underlying: collateral_asset,
                a_token,
                v_token,
                a_token_revision: 1,
                v_token_revision: 1,
                liquidity_index: None,
                borrow_index: None,
            },
            ReserveSeed {
                underlying: debt_asset,
                a_token,
                v_token,
                a_token_revision: 1,
                v_token_revision: 1,
                liquidity_index: None,
                borrow_index: None,
            },
        ],
    )
}

/// A liquidation whose collateral reserve has no aToken row refuses at the
/// seed instead of running the scan with a disabled token filter.
#[test]
fn create_liquidation_operation_refuses_a_collateral_reserve_without_an_atoken() {
    let (db, _state) = FixtureDb::open_in_memory_for_writes().unwrap();
    let debt_asset = Address::repeat_byte(0xD0);
    let v_token = Address::repeat_byte(0xD1);
    {
        let conn = db.lock();
        conn.execute(
            "INSERT INTO aave_v3_markets (id, chain_id, name, active, last_update_block) VALUES (1, 1, 'mainnet', 1, NULL)",
            [],
        )
        .unwrap();
        FixtureDb::apply_contract_inserted_if_absent_on_conn(
            &conn,
            1,
            "POOL",
            &liquidation_fixture_pool().to_checksum(None),
            Some(9),
        )
        .unwrap();
        let underlying_id = FixtureDb::get_or_create_erc20_token_on_conn(
            &conn,
            1,
            &debt_asset.to_checksum(None),
            None,
            None,
            None,
        )
        .unwrap();
        let v_token_id = FixtureDb::get_or_create_erc20_token_on_conn(
            &conn,
            1,
            &v_token.to_checksum(None),
            None,
            None,
            None,
        )
        .unwrap();
        let placeholder_atoken_id = FixtureDb::get_or_create_erc20_token_on_conn(
            &conn,
            1,
            &Address::repeat_byte(0xEE).to_checksum(None),
            None,
            None,
            None,
        )
        .unwrap();
        FixtureDb::apply_reserve_initialized_on_conn(
            &conn,
            1,
            underlying_id,
            placeholder_atoken_id,
            1,
            v_token_id,
            1,
            None,
            None,
        )
        .unwrap();
    }
    let conn = db.lock();
    let user = Address::repeat_byte(0xA0);
    let missing_collateral = Address::repeat_byte(0xB0);
    let anchor = liquidation_call_log(10, missing_collateral, debt_asset, user, U256::from(1));
    let all_events = vec![&anchor];
    let mut substrate =
        crate::updater::run::seed::ChunkSeed::for_tests(&conn, 1, 1, &all_events).into_substrate();
    let mut parser = TransactionOperationsParser::new(
        1,
        1,
        liquidation_fixture_pool(),
        None,
        None,
        &mut substrate,
    )
    .unwrap();
    let ownership = EventOwnership::classify(&[]).expect("empty events classify");
    let mut assigned = HashSet::new();
    let error = parser
        .create_liquidation_operation(
            0,
            &anchor,
            &[],
            &ownership,
            &all_events,
            None,
            &mut assigned,
        )
        .expect_err("a collateral reserve without an aToken must refuse at the seed");
    assert!(
        matches!(error, ParseError::Substrate(ref message) if message.contains("no aToken for collateral_asset")),
        "the refusal names the missing collateral aToken: {error:?}"
    );
}

/// The four reserve addresses a liquidation refusal fixture names.
#[derive(Clone, Copy)]
struct LiquidationReserves {
    collateral_asset: Address,
    a_token: Address,
    debt_asset: Address,
    v_token: Address,
}

/// Drive `create_liquidation_operation` for `anchors[anchor_index]` and return
/// the collateral guard's refusal payload. `calls` states which call emitted every
/// log of the fixture, so each anchor's scan is bounded to its own frame.
fn refused_liquidation_payload<'a>(
    reserves: LiquidationReserves,
    anchors: &'a [Log],
    scaled: &[ScaledTokenEvent<'a>],
    calls: &CallOwnership,
    anchor_index: usize,
    claimed: &[u64],
) -> String {
    let db = fresh_db_with_liquidation_reserves(
        reserves.collateral_asset,
        reserves.a_token,
        reserves.debt_asset,
        reserves.v_token,
    );
    let conn = db.lock();
    let mut substrate =
        crate::updater::run::seed::ChunkSeed::for_tests(&conn, 1, 1, &[]).into_substrate();
    let mut parser = TransactionOperationsParser::new(
        1,
        1,
        liquidation_fixture_pool(),
        None,
        None,
        &mut substrate,
    )
    .unwrap();
    let ownership = EventOwnership::classify(scaled).expect("scaled events classify");
    let all_events: Vec<&Log> = anchors.iter().collect();
    let mut assigned: HashSet<u64> = claimed.iter().copied().collect();
    match parser.create_liquidation_operation(
        0,
        &anchors[anchor_index],
        scaled,
        &ownership,
        &all_events,
        Some(calls),
        &mut assigned,
    ) {
        Ok(_) => panic!("the fixture carries no collateral event for this liquidation"),
        Err(ParseError::NoMatch(payload)) => payload,
        Err(other) => panic!("the collateral guard refuses with NoMatch; got {other:?}"),
    }
}

/// The refusal names the `LiquidationCall` anchor and the call frame the scan
/// was bounded to, on one log line.
#[test]
fn collateral_refusal_names_the_anchor_and_the_call() {
    let logs = TestLogs::new();
    let user = Address::repeat_byte(0xA0);
    let other_user = Address::repeat_byte(0xA1);
    let collateral_asset = Address::repeat_byte(0xB0);
    let a_token = Address::repeat_byte(0xB1);
    let debt_asset = Address::repeat_byte(0xD0);
    let v_token = Address::repeat_byte(0xD1);

    let anchors = [
        liquidation_call_log(10, collateral_asset, debt_asset, other_user, U256::from(1)),
        liquidation_call_log(30, collateral_asset, debt_asset, user, U256::from(1)),
    ];
    // The user's collateral Burn was emitted inside the PREVIOUS liquidation's
    // call frame, so this liquidation's own frame carries no candidate at all.
    let scaled = [scaled_event(
        &logs,
        5,
        ScaledTokenEventType::CollateralBurn,
        user,
        a_token,
        U256::from(500),
        TEST_INDEX,
    )];
    let calls = call_census(&[0], [5, 10]).stating_more(call_census(&[1], [30]));

    let payload = refused_liquidation_payload(
        LiquidationReserves {
            collateral_asset,
            a_token,
            debt_asset,
            v_token,
        },
        &anchors,
        &scaled,
        &calls,
        1,
        &[],
    );

    assert!(
        payload.contains("LiquidationCall log 30"),
        "the payload names the anchor that closed the sub-call: {payload}"
    );
    assert!(
        payload.contains("call: [1]"),
        "the payload names the call frame: {payload}"
    );
    assert!(
        payload.contains(&user.to_string()),
        "the payload names the user: {payload}"
    );
    assert!(
        payload.contains("in-call: 0") && payload.contains("rejected in-call logs: none"),
        "an empty call says so instead of dumping the transaction: {payload}"
    );
    assert!(
        !payload.contains('\n'),
        "the payload is one log line: {payload}"
    );
}

/// Every scaled candidate is counted exactly once, under the one reason the
/// scan's filter order assigns it.
#[test]
#[expect(clippy::too_many_lines)] // the fixture is one candidate per skip reason
fn collateral_refusal_tallies_every_scaled_candidate_once() {
    let logs = TestLogs::new();
    let user = Address::repeat_byte(0xA0);
    let other_user = Address::repeat_byte(0xA1);
    let collateral_asset = Address::repeat_byte(0xB0);
    let a_token = Address::repeat_byte(0xB1);
    let other_a_token = Address::repeat_byte(0xB2);
    let liquidator = Address::repeat_byte(0xC0);
    let debt_asset = Address::repeat_byte(0xD0);
    let v_token = Address::repeat_byte(0xD1);
    let ray = U256::from(1_000_000_000_u64);

    let anchors = [
        liquidation_call_log(10, collateral_asset, debt_asset, other_user, U256::from(1)),
        liquidation_call_log(30, collateral_asset, debt_asset, user, U256::from(1)),
    ];
    let scaled = [
        // Outside this liquidation's call frame (the earlier frame emitted it).
        scaled_event(
            &logs,
            5,
            ScaledTokenEventType::CollateralBurn,
            user,
            a_token,
            U256::from(500),
            TEST_INDEX,
        ),
        // In the frame, but another user's burn.
        scaled_event(
            &logs,
            12,
            ScaledTokenEventType::CollateralBurn,
            other_user,
            a_token,
            U256::from(500),
            TEST_INDEX,
        ),
        // In the frame, but another market's collateral token.
        scaled_event(
            &logs,
            14,
            ScaledTokenEventType::CollateralBurn,
            user,
            other_a_token,
            U256::from(500),
            TEST_INDEX,
        ),
        // In the frame and the right token, but the index-less report of a
        // movement: its disposition is never a liquidation collateral event.
        transfer_to_event(
            &logs,
            16,
            ScaledTokenEventType::Erc20CollateralTransfer,
            user,
            liquidator,
            a_token,
            U256::from(500),
        ),
        // In the frame and the right token, but an interest burn of the aToken is
        // not the liquidation's collateral debit.
        scaled_event(
            &logs,
            18,
            ScaledTokenEventType::CollateralInterestBurn,
            user,
            a_token,
            U256::from(500),
            ray,
        ),
        // In the frame and the right kind, but the mint increases the position:
        // the interest-exceeds debit slot requires amount < balance_increase.
        scaled_event(
            &logs,
            20,
            ScaledTokenEventType::CollateralMint,
            user,
            a_token,
            U256::from(500),
            ray,
        ),
        // In the frame and would-be the collateral debit, but an earlier
        // operation already claimed it.
        scaled_event(
            &logs,
            22,
            ScaledTokenEventType::CollateralBurn,
            user,
            a_token,
            U256::from(500),
            TEST_INDEX,
        ),
    ];
    let calls =
        call_census(&[0], [5, 10]).stating_more(call_census(&[1], [12, 14, 16, 18, 20, 22, 30]));

    let payload = refused_liquidation_payload(
        LiquidationReserves {
            collateral_asset,
            a_token,
            debt_asset,
            v_token,
        },
        &anchors,
        &scaled,
        &calls,
        1,
        &[22],
    );

    assert!(
        payload.contains("scaled events: 7") && payload.contains("in-call: 6"),
        "the payload counts every scaled candidate and the call's share: {payload}"
    );
    for reason in [
        "already claimed: 1",
        "outside call: 1",
        "wrong token: 1",
        "wrong disposition: 1",
        "wrong kind: 1",
        "wrong user: 1",
        "not a net debit: 1",
    ] {
        assert!(
            payload.contains(reason),
            "the payload reports {reason}: {payload}"
        );
    }
    assert!(
        payload.contains("matched: 0"),
        "no candidate matched: {payload}"
    );
    assert!(
        payload.contains("rejected in-call logs: 12, 14, 16, 18, 20, 22"),
        "the payload names the rejected in-call candidates: {payload}"
    );
}

/// The call is the coarsest filter. A candidate that is both claimed and outside
/// this liquidation's call frame is the starved-liquidation case — an earlier
/// liquidation took the leg — so it is attributed `outside call`, and never named
/// as a rejected IN-CALL log.
#[test]
fn a_claimed_candidate_outside_the_call_is_attributed_to_the_call() {
    let logs = TestLogs::new();
    let user = Address::repeat_byte(0xA0);
    let other_user = Address::repeat_byte(0xA1);
    let collateral_asset = Address::repeat_byte(0xB0);
    let a_token = Address::repeat_byte(0xB1);
    let debt_asset = Address::repeat_byte(0xD0);
    let v_token = Address::repeat_byte(0xD1);

    let anchors = [
        liquidation_call_log(10, collateral_asset, debt_asset, other_user, U256::from(1)),
        liquidation_call_log(30, collateral_asset, debt_asset, user, U256::from(1)),
    ];
    // The user's collateral Burn (log 5) was already claimed by the earlier
    // liquidation — and the earlier frame emitted it.
    let scaled = [scaled_event(
        &logs,
        5,
        ScaledTokenEventType::CollateralBurn,
        user,
        a_token,
        U256::from(500),
        TEST_INDEX,
    )];
    let calls = call_census(&[0], [5, 10]).stating_more(call_census(&[1], [30]));

    let payload = refused_liquidation_payload(
        LiquidationReserves {
            collateral_asset,
            a_token,
            debt_asset,
            v_token,
        },
        &anchors,
        &scaled,
        &calls,
        1,
        &[5],
    );

    assert!(
        payload.contains("outside call: 1"),
        "the claimed out-of-call leg is attributed outside call: {payload}"
    );
    assert!(
        payload.contains("already claimed: 0"),
        "an out-of-call leg is never counted as an in-call claim: {payload}"
    );
    assert!(
        payload.contains("in-call: 0"),
        "the out-of-call candidate never inflates the in-call count: {payload}"
    );
    assert!(
        payload.contains("rejected in-call logs: none"),
        "the out-of-call candidate is never named as in-call: {payload}"
    );
}

/// The payload stays one bounded line at receipt scale (218 scaled candidates
/// in one transaction).
#[test]
fn collateral_refusal_stays_one_line_at_receipt_scale() {
    let logs = TestLogs::new();
    let user = Address::repeat_byte(0xA0);
    let other_user = Address::repeat_byte(0xA1);
    let collateral_asset = Address::repeat_byte(0xB0);
    let a_token = Address::repeat_byte(0xB1);
    let other_a_token = Address::repeat_byte(0xB2);
    let debt_asset = Address::repeat_byte(0xD0);
    let v_token: Address = Address::repeat_byte(0xD1);
    let ray = U256::from(1_000_000_000_u64);

    let anchors = [
        liquidation_call_log(78, collateral_asset, debt_asset, other_user, U256::from(1)),
        liquidation_call_log(196, collateral_asset, debt_asset, user, U256::from(1)),
    ];
    // 218 candidates over the receipt's log range. Logs 79..196 were emitted by
    // the refusing liquidation's own frame, and every one of those 117 is
    // rejected: half another user's burns, half the user's burns of another
    // aToken.
    let scaled: Vec<ScaledTokenEvent<'_>> = (0..218)
        .map(|log_index| {
            if (79..196).contains(&log_index) {
                if log_index % 2 == 0 {
                    scaled_event(
                        &logs,
                        log_index,
                        ScaledTokenEventType::CollateralBurn,
                        other_user,
                        a_token,
                        U256::from(1),
                        TEST_INDEX,
                    )
                } else {
                    scaled_event(
                        &logs,
                        log_index,
                        ScaledTokenEventType::CollateralBurn,
                        user,
                        other_a_token,
                        U256::from(1),
                        TEST_INDEX,
                    )
                }
            } else {
                scaled_event(
                    &logs,
                    log_index,
                    ScaledTokenEventType::DebtBurn,
                    other_user,
                    v_token,
                    U256::from(1),
                    ray,
                )
            }
        })
        .collect();
    let calls = call_census(&[0], 0..79).stating_more(call_census(&[1], 79..218));

    let payload = refused_liquidation_payload(
        LiquidationReserves {
            collateral_asset,
            a_token,
            debt_asset,
            v_token,
        },
        &anchors,
        &scaled,
        &calls,
        1,
        &[],
    );

    assert!(!payload.contains('\n'), "one log line: {payload}");
    assert!(
        payload.contains("scaled events: 218")
            && payload.contains("in-call: 117")
            && payload.contains("outside call: 101"),
        "the receipt-scale counts stay readable: {payload}"
    );
    assert!(
        payload.contains("(+109 more)"),
        "the rejected in-call exemplars are capped at 8 of 117: {payload}"
    );
}

/// The block-26_458_346 shape — the collateral leg exists, but an earlier
/// liquidation of the same user emitted it, so this liquidation's own call frame
/// holds only rejects. The refusal says so.
#[test]
fn liquidation_whose_collateral_leg_lives_in_another_call_refuses_with_diagnostics() {
    let logs = TestLogs::new();
    let user = Address::repeat_byte(0xA0);
    let other_user = Address::repeat_byte(0xA1);
    let collateral_asset = Address::repeat_byte(0xB0);
    let a_token = Address::repeat_byte(0xB1);
    let other_a_token = Address::repeat_byte(0xB2);
    let liquidator = Address::repeat_byte(0xC0);
    let debt_asset = Address::repeat_byte(0xD0);
    let v_token = Address::repeat_byte(0xD1);

    let anchors = [
        liquidation_call_log(78, collateral_asset, debt_asset, other_user, U256::from(1)),
        liquidation_call_log(96, collateral_asset, debt_asset, user, U256::from(1)),
        liquidation_call_log(196, collateral_asset, debt_asset, user, U256::from(1)),
    ];
    let scaled = [
        // The user's seized-collateral Burn closed the EARLIER liquidation.
        scaled_event(
            &logs,
            89,
            ScaledTokenEventType::CollateralBurn,
            user,
            a_token,
            U256::from(500),
            TEST_INDEX,
        ),
        // This liquidation's own frame holds three rejects.
        scaled_event(
            &logs,
            100,
            ScaledTokenEventType::CollateralBurn,
            other_user,
            a_token,
            U256::from(500),
            TEST_INDEX,
        ),
        scaled_event(
            &logs,
            150,
            ScaledTokenEventType::CollateralBurn,
            user,
            other_a_token,
            U256::from(500),
            TEST_INDEX,
        ),
        transfer_to_event(
            &logs,
            191,
            ScaledTokenEventType::Erc20CollateralTransfer,
            user,
            liquidator,
            a_token,
            U256::from(500),
        ),
    ];
    let calls = call_census(&[0], [78])
        .stating_more(call_census(&[1], [89, 96]))
        .stating_more(call_census(&[2], [100, 150, 191, 196]));

    let earlier = scope_at(96, &calls);
    let later = scope_at(196, &calls);
    assert!(
        earlier.owns(89, &calls),
        "the fixture's collateral leg belongs to the earlier liquidation"
    );
    assert!(
        !later.owns(89, &calls),
        "and it is outside the refusing liquidation's own call frame"
    );

    let payload = refused_liquidation_payload(
        LiquidationReserves {
            collateral_asset,
            a_token,
            debt_asset,
            v_token,
        },
        &anchors,
        &scaled,
        &calls,
        2,
        &[],
    );

    for expected in [
        "LiquidationCall log 196",
        "call: [2]",
        "scaled events: 4",
        "in-call: 3",
        "outside call: 1",
        "wrong user: 1",
        "wrong token: 1",
        "wrong disposition: 1",
        "matched: 0",
        "rejected in-call logs: 100, 150, 191",
    ] {
        assert!(
            payload.contains(expected),
            "the starved liquidation's refusal reports {expected}: {payload}"
        );
    }
}

/// `LiquidationGroup::detect_pattern` —
/// the parity-critical pattern classifier.
#[test]
fn liquidation_group_detect_pattern() {
    let mut single = LiquidationGroup::default();
    single.liquidations.push((0, U256::from(100), 0));
    single.debt_movements.push((1, U256::from(100)));
    assert_eq!(single.detect_pattern(), LiquidationPattern::Single);

    let combined = LiquidationGroup {
        liquidations: vec![
            (0, U256::from(100), 0),
            (1, U256::from(200), 10),
            (2, U256::from(300), 20),
        ],
        debt_movements: vec![(5, U256::from(600))],
    };
    assert_eq!(combined.detect_pattern(), LiquidationPattern::CombinedBurn);

    let separate = LiquidationGroup {
        liquidations: vec![(0, U256::from(100), 0), (1, U256::from(200), 10)],
        debt_movements: vec![(5, U256::from(100)), (6, U256::from(200))],
    };
    assert_eq!(separate.detect_pattern(), LiquidationPattern::SeparateBurns);

    // Fewer movements than legs is the aggregate shape: a leg whose report is an
    // interest-exceeds Mint still counts as one movement, so a group of 3 legs
    // with 2 movements is combined, never separate.
    let short = LiquidationGroup {
        liquidations: vec![
            (0, U256::from(100), 0),
            (1, U256::from(200), 10),
            (2, U256::from(300), 20),
        ],
        debt_movements: vec![(5, U256::from(100)), (6, U256::from(200))],
    };
    assert_eq!(short.detect_pattern(), LiquidationPattern::CombinedBurn);
}

// ── MintToTreasury must NOT pre-scale ─────────────────────
//
// `create_mint_to_treasury_operations` stores the MintedToTreasury
// `amount_minted` as the RAW UNDERLYING amount (regardless of
// `pool_revision`); the one scaled conversion (`ray_div(.., HALF_UP)`) lives in
// `dispatch_mint_to_treasury`. Pre-scaling in the MintToTreasury builder
// makes the
// dispatch apply the SAME `ray_div(.., HALF_UP)` a second time, shrinking the
// result by `idx/RAY` (the treasury 0x464C WETH residual).
//
// The WETH mainnet tuple below is the arithmetic the divergence is derived
// from:
//   amountMinted (raw underlying) = 64_746_517_106_584_784
//   liquidity_index at emit-time   = 1_000_124_218_031_532_223_928_748_283
//   expected SINGLE ray_div result = 64_738_475_420_603_639 (Python gold
//     = on-chain truth delta: treasury WETH scaledBalance went 0 →
//     64_738_475_420_603,639 across the block boundary)
//   double ray_div result          = 64_730_434_733_420_828 (= the value a
//     pre-scaling builder stores, 8_040_687_182_811 LESS than Python gold).
//
// The test creates an in-memory DB substrate + drives BOTH the builder
// (`create_mint_to_treasury_operations`) AND the apply dispatch
// (`dispatch_mint_to_treasury`), asserting the FINAL `balance_delta` ==
// Python gold's SINGLE conversion; a pre-scaling builder produces the
// DOUBLE-conversion value instead.
fn fresh_db_with_mint_to_treasury_asset() -> FixtureDb {
    // Pool contract revision 8 (the bug path — rev < 9).
    fresh_db_with_market_and_reserves(
        8,
        &[ReserveSeed {
            underlying: alloy::primitives::address!("0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2"),
            a_token: alloy::primitives::address!("0x4d5F47FA6A74757f35C14fD3a6Ef8E3C9BC514E8"),
            v_token: alloy::primitives::address!("0xeA51d7853EEFb32b6ee06b1C12E6dcCA88Be0fFE"),
            a_token_revision: 1,
            v_token_revision: 1,
            liquidity_index: Some("1000124218031532223928748283"),
            borrow_index: Some("1000000000000000000000000000"),
        }],
    )
}

/// Compose a synthetic `MintedToTreasury` Pool log: topics[0] = the
/// `AAVE_MINTED_TO_TREASURY_TOPIC`, topics[1] = reserve (WETH mainnet);
/// data word 0 = `amountMinted` (the raw underlying amount).
fn make_minted_to_treasury_log(idx: u64, reserve: Address, amount_minted: U256) -> Log {
    use alloy::primitives::{Bytes, Log as AlloyLog, B256};
    let topics = vec![
        aave_event_decoder::AAVE_MINTED_TO_TREASURY_TOPIC,
        B256::left_padding_from(reserve.as_slice()),
    ];
    let mut data = vec![0u8; 32];
    amount_minted
        .to_be_bytes::<32>()
        .iter()
        .enumerate()
        .for_each(|(i, b)| {
            data[i] = *b;
        });
    let inner = AlloyLog::new_unchecked(
        // Pool contract address (the MintedToTreasury emitter).
        alloy::primitives::address!("0x87870Bca3F3Fd6335c3f4ce8392D69350b4fA4e2"),
        topics,
        Bytes::from(data),
    );
    Log {
        inner,
        block_hash: None,
        block_number: Some(16_516_952),
        block_timestamp: None,
        transaction_hash: None,
        transaction_index: None,
        log_index: Some(idx),
        removed: false,
    }
}

/// Construct a `CollateralMint` `ScaledTokenEvent` aux `caller_address` set to
/// the Pool contract (the `MintToTreasury` indicator that the builder
/// filters on). The chunk parser detects a Mint-to-treasury
/// (the aToken Mint event's caller == Pool).
fn mint_to_treasury_collateral_mint_event(
    logs: &TestLogs,
    log_idx: u64,
    pool_address: Address,
    a_token_address: Address,
    user: Address,
    amount: U256,
    index: U256,
) -> ScaledTokenEvent<'_> {
    let log = logs.log(log_idx, &aave_event_decoder::AAVE_MINT_TOPIC);
    ScaledTokenEvent {
        log,
        decoded: ScaledTokenEventData::Mint {
            caller: pool_address,
            on_behalf_of: user,
            value: amount,
            balance_increase: U256::ZERO,
            index,
        },
        event_type: ScaledTokenEventType::CollateralMint,
        token_address: a_token_address,
        user_address: user,
        caller_address: Some(pool_address),
        from_address: Some(pool_address),
        target_address: Some(user),
        amount,
        balance_increase: Some(U256::ZERO),
        index: Some(index),
        log_index: log_idx,
    }
}

/// Asserts the pipeline (builder + dispatch) produces the SINGLE `ray_div`
/// result, NOT a DOUBLE-conversion. Pre-scaling the `amount_minted` in the builder makes
/// `dispatch_mint_to_treasury` re-ray_div it, shrinking by `idx/RAY`
/// (= the -8.04e12 residual on the treasury WETH position).
#[test]
#[expect(clippy::too_many_lines)] // one assertion per double-conversion artifact
fn mint_to_treasury_dp3_does_not_pre_scale_then_dispatch_single_converts() {
    let logs = TestLogs::new();
    let db = fresh_db_with_mint_to_treasury_asset();
    let conn = db.lock();

    // The Pool contract at 0x87870bca3f3fd6335c3f4ce8392d69350b4fa4e2.
    let pool_address = alloy::primitives::address!("0x87870Bca3F3Fd6335c3f4ce8392D69350b4fA4e2");
    let a_token_address = alloy::primitives::address!("0x4d5F47fA6A74757f35C14fD3a6Ef8E3C9Bc514E8");
    let reserve_weth = alloy::primitives::address!("0xC02aAA39b223FE8D0A0e5C4F27EAD9083C756Cc2");
    // Treasury 0x464C71f6c2F760DdA6093dCB91C24c39e5d6e18c (the user that
    // receives the minted-to-treasury aToken shares).
    let treasury = alloy::primitives::address!("0x464C71f6c2F760DdA6093dCB91C24c39e5d6e18c");

    // the MintedToTreasury
    // emission that mints accrued yield to the treasury 0x464C's WETH
    // position.
    let amount_minted_raw = U256::from(64_746_517_106_584_784u128);
    let liquidity_index = U256::from(1_000_124_218_031_532_223_928_748_283u128);

    // Hand-math prediction:
    //   Python gold / on-chain truth = ray_div_halfup(raw, idx) = 64_738_475_420_603_639
    //   DOUBLE-conv                  = ray_div(ray_div(raw, idx), idx) = 64_730_434_733_420_828
    //   Diff = Python gold - DOUBLE-conv = 8_040_687_182_811.
    let python_gold_scaled = U256::from(64_738_475_420_603_639u128);
    let buggy_double_conv_scaled = U256::from(64_730_434_733_420_828u128);

    let mint_log = make_minted_to_treasury_log(737, reserve_weth, amount_minted_raw);
    let minted_to_treasury_events: Vec<&Log> = vec![&mint_log];

    let scaled_event = mint_to_treasury_collateral_mint_event(
        &logs,
        736,
        pool_address,
        a_token_address,
        treasury,
        amount_minted_raw,
        liquidity_index,
    );
    let scaled_events = vec![scaled_event];

    // Crate the parser with the in-memory DB. The Pool contract revision 8
    // is configured in `aave_v3_contracts` → `lookup_pool_revision_on_conn`
    // returns 8 (= the bug path, `pool_revision < 9`).
    let mut substrate =
        crate::updater::run::seed::ChunkSeed::for_tests(&conn, 1, 1, &[]).into_substrate();
    let mut parser = TransactionOperationsParser::new(
        1, // market_id
        1, // chain_id
        pool_address,
        None, // gho_token_address
        None, // gho_vtoken_address
        &mut substrate,
    )
    .unwrap();

    // === BUILDER STEP (the parse-time site) ===
    let mut assigned_indices: HashSet<u64> = HashSet::new();
    let mut next_op_id: u32 = 0;
    let mut ops = parser
        .create_mint_to_treasury_operations(
            &scaled_events,
            &mut assigned_indices,
            &mut next_op_id,
            &minted_to_treasury_events,
        )
        .expect("the fixture's seed holds the aToken's asset row");
    assert_eq!(
        ops.len(),
        1,
        "the synthetic Mint event should yield 1 MintToTreasury op"
    );

    // The builder must store the RAW UNDERLYING amount (= amount_minted_raw),
    // NOT pre-scaled via ray_div — that scaled conversion happens EXACTLY
    // ONCE in `dispatch_mint_to_treasury`. A pre-scaling builder stores
    // `Some(python_gold_scaled)` (= `ray_div(raw, idx, HALF_UP)`), which the
    // dispatch then re-ray_div's → DOUBLE conversion.
    let op = ops.pop().unwrap();
    assert_eq!(
        op.minted_to_treasury_amount,
        Some(amount_minted_raw),
        "DP3 must store the raw underlying amountMinted (NOT pre-scaled); \
         pre-scaling to {python_gold_scaled} (= ray_div(raw, idx, HALF_UP)) \
         DOUBLE-converts at dispatch",
    );
    assert_eq!(op.operation_type, OperationType::MintToTreasury);

    // === DISPATCH STEP (the apply-time conversion) ===
    // `dispatch_mint_to_treasury` does the single ray_div. The final
    // balance_delta == python_gold_scaled.
    //
    // An already-SCALED `op.minted_to_treasury_amount` makes dispatch's ray_div
    // produce the DOUBLE-conv result = buggy_double_conv_scaled.
    let anchor = degenbot_core::canonical_head::ChainAnchor::new(
        1,
        100,
        alloy::primitives::B256::repeat_byte(0x11),
        alloy::primitives::B256::repeat_byte(0x22),
    )
    .unwrap();
    let tx = degenbot_core::canonical_head::TxRef::new(
        anchor,
        alloy::primitives::B256::repeat_byte(0x33),
        0,
    )
    .unwrap();
    let mut view = crate::projection::ProjectionView::new();
    let mut substrate =
        crate::updater::run::seed::ChunkSeed::for_tests_users(&conn, 1, 1, &[treasury])
            .into_substrate();
    let discounts = HashMap::new();
    let mut reducer = crate::transaction_processor::OperationReducer::new(
        crate::transaction_processor::MarketIdentity {
            market_id: 1,
            chain_id: 1,
            pool_address: Address::ZERO,
            gho_token_address: None,
            gho_vtoken_address: None,
        },
        tx,
        &discounts,
        &mut substrate,
        &mut view,
    );
    reducer.dispatch_mint_to_treasury(&op).unwrap();
    assert_eq!(reducer.deltas().len(), 1);
    match reducer.deltas()[0].effect() {
        crate::projection::DeltaEffect::ScaledBalance { balance_delta, .. } => {
            assert_eq!(
                *balance_delta,
                alloy::primitives::I256::try_from(python_gold_scaled).unwrap(),
                "final balance_delta must equal Python gold's SINGLE ray_div result \
                 (= on-chain truth); the DOUBLE-conversion produces {} \
                 ({} LESS than Python gold)",
                buggy_double_conv_scaled,
                python_gold_scaled - buggy_double_conv_scaled,
            );
        }
        other => panic!("expected a scaled-balance delta, got {other:?}"),
    }
}

// ── the DeficitCoverage claim set ─────────────────────────────────────────

/// A market whose single reserve's aToken is `a_token` — the classification
/// lookup every aToken log resolves through.
fn fresh_db_with_aave_reserve(a_token: Address) -> FixtureDb {
    fresh_db_with_market_and_reserves(
        9,
        &[ReserveSeed {
            underlying: Address::repeat_byte(0xaa),
            a_token,
            v_token: Address::repeat_byte(0xbb),
            a_token_revision: 1,
            v_token_revision: 1,
            liquidity_index: Some("1000000000000000000000000000"),
            borrow_index: Some("1000000000000000000000000000"),
        }],
    )
}

/// The indexed-field topic word of an address.
fn addr_topic(addr: Address) -> alloy::primitives::B256 {
    alloy::primitives::B256::left_padding_from(addr.as_slice())
}

/// A scaled-token log: `topics` is the event signature plus its indexed
/// fields, `words` the non-indexed data payload.
fn aave_scaled_log(
    idx: u64,
    token: Address,
    topics: Vec<alloy::primitives::B256>,
    words: &[U256],
) -> Log {
    use alloy::primitives::{Bytes, Log as AlloyLog};
    let mut data = Vec::with_capacity(32 * words.len());
    for word in words {
        data.extend_from_slice(&word.to_be_bytes::<32>());
    }
    Log {
        inner: AlloyLog::new_unchecked(token, topics, Bytes::from(data)),
        block_hash: None,
        block_number: Some(100),
        block_timestamp: None,
        transaction_hash: None,
        transaction_index: None,
        log_index: Some(idx),
        removed: false,
    }
}

/// The Umbrella deficit-coverage triplet — an ERC20 `Transfer` report, its
/// scaled `BalanceTransfer` report, and the recipient's `Burn` — parses into
/// one `DeficitCoverage` operation that owns all three logs, so the receipt's
/// census attributes all three to that operation.
#[test]
fn deficit_coverage_triplet_claims_every_log_it_owns() {
    use degenbot_decoders::aave_event_decoder::{AAVE_BALANCE_TRANSFER_TOPIC, AAVE_BURN_TOPIC};
    let a_token = Address::from([0x98; 20]);
    let db = fresh_db_with_aave_reserve(a_token);
    let conn = db.lock();
    let user = Address::from([0x53; 20]);
    let recipient = Address::from([0xD4; 20]);
    let index = U256::from(1_131_490_601_199_816u64) * U256::from(1_000_000_000u64);
    let erc20_amount = U256::from(168_401_963u64);
    let bt_scaled = U256::from(148_831_959u64);
    let burn_amount = U256::from(100u64);

    let logs = [
        erc20_transfer_log(214, a_token, user, recipient, erc20_amount),
        aave_scaled_log(
            216,
            a_token,
            vec![
                AAVE_BALANCE_TRANSFER_TOPIC,
                addr_topic(user),
                addr_topic(recipient),
            ],
            &[bt_scaled, index],
        ),
        aave_scaled_log(
            217,
            a_token,
            vec![
                AAVE_BURN_TOPIC,
                addr_topic(recipient),
                addr_topic(Address::ZERO),
            ],
            &[burn_amount, U256::ZERO, index],
        ),
    ];
    let events: Vec<&Log> = logs.iter().collect();
    let mut substrate =
        crate::updater::run::seed::ChunkSeed::for_tests(&conn, 1, 1, &[]).into_substrate();
    let mut parser = TransactionOperationsParser::new(
        1,
        1,
        Address::repeat_byte(0x99),
        None,
        None,
        &mut substrate,
    )
    .unwrap();
    let parsed = parser.parse(&events, [0u8; 32]).unwrap();

    assert_eq!(
        parsed.operations.len(),
        1,
        "the triplet is one DeficitCoverage operation, never three"
    );
    let op = parsed.operations.first().unwrap();
    assert_eq!(op.operation_type, OperationType::DeficitCoverage);
    let paired_balance_transfers: Vec<u64> = op
        .balance_transfer_events
        .iter()
        .map(|log| log.log_index.unwrap())
        .collect();
    assert_eq!(
        paired_balance_transfers,
        vec![216],
        "the triplet's scaled BalanceTransfer report is the operation's paired balance transfer"
    );
    for log_index in [214_u64, 216, 217] {
        assert_eq!(
            parsed.ownership.owner(log_index),
            Some(LogOwner::Operation {
                operation_id: op.operation_id
            }),
            "the triplet's log {log_index} is owned by the operation, not left over"
        );
    }
}

// ── the receipt's ownership census (ADR-105 D5) ───────────────────────────

/// The Pool address the census fixtures' parser is constructed for.
fn census_pool() -> Address {
    Address::repeat_byte(0x99)
}

/// A log carrying `topic0` from `emitter`, with the indexed fields given.
fn log_with_topic(idx: u64, emitter: Address, topics: Vec<alloy::primitives::B256>) -> Log {
    aave_scaled_log(idx, emitter, topics, &[])
}

/// A log emitted by this market's Pool that the decoder cannot name means the
/// decoder knows less than the chain stated: the transaction is refused, never
/// silently swept into the ignored pile.
#[test]
fn an_unrecognized_log_from_the_market_pool_refuses_the_transaction() {
    let a_token = Address::from([0x98; 20]);
    let db = fresh_db_with_aave_reserve(a_token);
    let conn = db.lock();
    let mut substrate =
        crate::updater::run::seed::ChunkSeed::for_tests(&conn, 1, 1, &[]).into_substrate();
    let mut parser =
        TransactionOperationsParser::new(1, 1, census_pool(), None, None, &mut substrate).unwrap();
    let unknown = log_with_topic(10, census_pool(), vec![B256::repeat_byte(0x5A)]);
    let events: Vec<&Log> = vec![&unknown];

    match parser.parse(&events, [0u8; 32]) {
        Err(ParseError::Ownership(OwnershipRefusal::UnrecognizedLog {
            log_index,
            emitter,
            ..
        })) => {
            assert_eq!(log_index, 10);
            assert_eq!(emitter, census_pool());
        }
        other => panic!("an unrecognized Pool log refuses: {other:?}"),
    }
}

/// A genuinely unrelated log (another protocol's emitter, a topic Aave does not
/// own) is `OutOfScope`: deliberately irrelevant, never unknown, so the
/// transaction parses and the census says why the log is not owned.
#[test]
fn a_genuinely_unrelated_log_is_out_of_scope() {
    let a_token = Address::from([0x98; 20]);
    let db = fresh_db_with_aave_reserve(a_token);
    let conn = db.lock();
    let mut substrate =
        crate::updater::run::seed::ChunkSeed::for_tests(&conn, 1, 1, &[]).into_substrate();
    let mut parser =
        TransactionOperationsParser::new(1, 1, census_pool(), None, None, &mut substrate).unwrap();
    // A Uniswap V3 `Swap` and a reserve underlying's `Transfer`.
    let foreign = log_with_topic(10, Address::repeat_byte(0x77), vec![B256::from([0xC4; 32])]);
    let underlying = erc20_transfer_log(
        11,
        Address::repeat_byte(0x01),
        Address::repeat_byte(0x02),
        Address::repeat_byte(0x03),
        U256::from(5),
    );
    let events: Vec<&Log> = vec![&foreign, &underlying];

    let parsed = parser
        .parse(&events, [0u8; 32])
        .expect("unrelated logs are out of scope, not refusals");

    assert_eq!(
        parsed.ownership.owner(10),
        Some(LogOwner::OutOfScope(OutOfScope::ForeignEmitter))
    );
    assert_eq!(
        parsed.ownership.owner(11),
        Some(LogOwner::OutOfScope(OutOfScope::UntrackedToken)),
        "a reserve underlying's movement is not this market's scaled balance"
    );
    assert_eq!(parsed.ownership.census().total(), 2);
}

/// A `ProxyCreated` whose id names no tracked component is out of scope, a
/// tracked component's deployment is a market configuration role, and neither
/// suppresses an unrecognized market log's refusal.
#[test]
fn an_untracked_proxy_component_is_out_of_scope_and_a_tracked_one_is_configuration() {
    use degenbot_decoders::aave_event_decoder::AAVE_PROXY_CREATED_TOPIC;

    let a_token = Address::from([0x98; 20]);
    let db = fresh_db_with_aave_reserve(a_token);
    let conn = db.lock();
    let mut substrate =
        crate::updater::run::seed::ChunkSeed::for_tests(&conn, 1, 1, &[]).into_substrate();
    let mut parser =
        TransactionOperationsParser::new(1, 1, census_pool(), None, None, &mut substrate).unwrap();
    let metrics_controller = Address::repeat_byte(0x81);
    let mut pool_id = [0u8; 32];
    pool_id[..4].copy_from_slice(b"POOL");
    let untracked = log_with_topic(
        10,
        census_pool(),
        vec![
            AAVE_PROXY_CREATED_TOPIC,
            B256::repeat_byte(0xA5),
            addr_topic(metrics_controller),
            addr_topic(Address::repeat_byte(0x82)),
        ],
    );
    let tracked = log_with_topic(
        11,
        census_pool(),
        vec![
            AAVE_PROXY_CREATED_TOPIC,
            B256::from(pool_id),
            addr_topic(census_pool()),
            addr_topic(Address::repeat_byte(0x83)),
        ],
    );
    let events: Vec<&Log> = vec![&untracked, &tracked];

    let parsed = parser
        .parse(&events, [0u8; 32])
        .expect("neither proxy deployment is a refusal");
    assert_eq!(
        parsed.ownership.owner(10),
        Some(LogOwner::OutOfScope(OutOfScope::UntrackedProxyComponent)),
        "the incentives controller is not a role this market tracks"
    );
    assert_eq!(
        parsed.ownership.owner(11),
        Some(LogOwner::Role(NonOperationRole::MarketConfiguration)),
        "a tracked Pool deployment is a configuration role"
    );

    let unrecognized = log_with_topic(12, census_pool(), vec![B256::repeat_byte(0x5A)]);
    let with_unknown: Vec<&Log> = vec![&untracked, &tracked, &unrecognized];
    assert!(
        matches!(
            parser.parse(&with_unknown, [0u8; 32]),
            Err(ParseError::Ownership(OwnershipRefusal::UnrecognizedLog {
                log_index: 12,
                ..
            }))
        ),
        "the out-of-scope proxy case never suppresses an expected unknown"
    );
}

/// A scaled report nobody accounts for ends the parse unowned: the receipt says
/// an operation owns it, so the transaction is refused rather than silently
/// dropping the movement.
#[test]
fn an_uncovered_scaled_report_refuses_the_transaction() {
    use degenbot_decoders::aave_event_decoder::AAVE_BALANCE_TRANSFER_TOPIC;

    let a_token = Address::from([0x98; 20]);
    let db = fresh_db_with_aave_reserve(a_token);
    let conn = db.lock();
    let mut substrate =
        crate::updater::run::seed::ChunkSeed::for_tests(&conn, 1, 1, &[]).into_substrate();
    let mut parser =
        TransactionOperationsParser::new(1, 1, census_pool(), None, None, &mut substrate).unwrap();
    let user = Address::from([0x53; 20]);
    let recipient = Address::from([0xD4; 20]);
    let index = U256::from(1_000_000_000u64) * U256::from(1_000_000_000u64);
    // The index-bearing report of a movement whose index-less report the receipt
    // does not carry: nothing can own it.
    let report = aave_scaled_log(
        10,
        a_token,
        vec![
            AAVE_BALANCE_TRANSFER_TOPIC,
            addr_topic(user),
            addr_topic(recipient),
        ],
        &[U256::from(500), index],
    );
    let events: Vec<&Log> = vec![&report];

    match parser.parse(&events, [0u8; 32]) {
        Err(ParseError::Ownership(OwnershipRefusal::UncoveredOperationLog {
            log_index, ..
        })) => assert_eq!(log_index, 10),
        other => panic!("an unowned scaled report refuses: {other:?}"),
    }
}

// ── a seed hole refuses, it never degrades ───────────────────────────────

/// The classification lookup must keep the typed seed refusal: an unanticipated
/// address is a hole in the chunk's read position, not a substrate error string
/// and not an unknown token (ADR-105 D4).
#[test]
fn classify_token_type_propagates_a_seed_hole_as_the_typed_refusal() {
    let db = fresh_db_with_liquidation_reserves(
        Address::from([0x31; 20]),
        Address::from([0x32; 20]),
        Address::from([0x33; 20]),
        Address::from([0x34; 20]),
    );
    let conn = db.lock();
    let mut substrate = crate::updater::run::seed::ChunkSeed::load(&*conn, 1, 1, &[], &[])
        .expect("the fixture market's families load")
        .into_substrate();
    let pool = Address::from([0x11; 20]);
    let mut parser =
        TransactionOperationsParser::new(1, 1, pool, None, None, &mut substrate).unwrap();
    let err = parser
        .classify_token_type(alloy::primitives::Address::repeat_byte(0x77))
        .expect_err("an address the seed never saw is a refusal");
    assert!(
        matches!(err, ParseError::IncompleteSeed(_)),
        "the refusal keeps its typed variant: {err:?}"
    );
}

/// A `MintToTreasury` whose aToken the seed does not hold refuses the parse
/// instead of resolving the underlying as the zero address (which would attach
/// the mint to no reserve and silently drop the treasury movement).
#[test]
fn mint_to_treasury_propagates_a_seed_hole_instead_of_the_zero_address() {
    let logs = TestLogs::new();
    let db = fresh_db_with_liquidation_reserves(
        Address::from([0x31; 20]),
        Address::from([0x32; 20]),
        Address::from([0x33; 20]),
        Address::from([0x34; 20]),
    );
    let conn = db.lock();
    let mut substrate = crate::updater::run::seed::ChunkSeed::load(&*conn, 1, 1, &[], &[])
        .expect("the fixture market's families load")
        .into_substrate();
    let pool = Address::from([0x11; 20]);
    let a_token = Address::from([0x22; 20]);
    let treasury = Address::from([0x33; 20]);
    let index = U256::from(1_000_000_000_000_000_000_000_000_000u128);
    let scaled_events = vec![mint_to_treasury_collateral_mint_event(
        &logs,
        7,
        pool,
        a_token,
        treasury,
        U256::from(1_000u64),
        index,
    )];
    let mut parser =
        TransactionOperationsParser::new(1, 1, pool, None, None, &mut substrate).unwrap();
    let mut assigned: HashSet<u64> = HashSet::new();
    let mut next_op_id: u32 = 0;
    let err = parser
        .create_mint_to_treasury_operations(&scaled_events, &mut assigned, &mut next_op_id, &[])
        .expect_err("the seed holds no asset row for this aToken");
    assert!(
        matches!(err, ParseError::IncompleteSeed(_)),
        "the refusal keeps its typed variant: {err:?}"
    );
}

// ── the REPAY_WITH_ATOKENS collateral adjustment's aToken pairing ─────────
//
// One user can hold two collateral positions (two aTokens) in one transaction.
// The `Repay` event names the reserve, so the aToken discriminator is what
// keeps the adjustment from debiting the other position.

/// A market with two reserves whose aTokens are distinct — the
/// two-collateral-position shape. Both reserves share one vToken row: neither
/// matcher here reads it.
fn fresh_db_with_two_collateral_reserves(
    first_underlying: Address,
    first_a_token: Address,
    second_underlying: Address,
    second_a_token: Address,
) -> FixtureDb {
    let v_token = Address::repeat_byte(0x39);
    fresh_db_with_market_and_reserves(
        9,
        &[
            ReserveSeed {
                underlying: first_underlying,
                a_token: first_a_token,
                v_token,
                a_token_revision: 1,
                v_token_revision: 1,
                liquidity_index: None,
                borrow_index: None,
            },
            ReserveSeed {
                underlying: second_underlying,
                a_token: second_a_token,
                v_token,
                a_token_revision: 1,
                v_token_revision: 1,
                liquidity_index: None,
                borrow_index: None,
            },
        ],
    )
}

/// `find_collateral_adjustment_event`: both positions of the same user report
/// the same amount, so only the reserve's aToken can tell the repay's own
/// collateral leg from the other position's.
#[test]
fn collateral_adjustment_pairs_the_repaid_reserves_a_token_not_the_first_amount_match() {
    let logs = TestLogs::new();
    let user = Address::repeat_byte(0xA0);
    let other_underlying = Address::repeat_byte(0x31);
    let other_a_token = Address::repeat_byte(0x32);
    let repaid_underlying = Address::repeat_byte(0x33);
    let repaid_a_token = Address::repeat_byte(0x34);
    let db = fresh_db_with_two_collateral_reserves(
        other_underlying,
        other_a_token,
        repaid_underlying,
        repaid_a_token,
    );
    let conn = db.lock();
    let mut substrate =
        crate::updater::run::seed::ChunkSeed::for_tests(&conn, 1, 1, &[]).into_substrate();
    let mut parser = TransactionOperationsParser::new(
        1,
        1,
        Address::repeat_byte(0x99),
        None,
        None,
        &mut substrate,
    )
    .unwrap();
    let amount = U256::from(1_000u64);
    let events = vec![
        scaled_event(
            &logs,
            10,
            ScaledTokenEventType::CollateralBurn,
            user,
            other_a_token,
            amount,
            TEST_INDEX,
        ),
        scaled_event(
            &logs,
            11,
            ScaledTokenEventType::CollateralBurn,
            user,
            repaid_a_token,
            amount,
            TEST_INDEX,
        ),
    ];
    let matched = parser
        .find_collateral_adjustment_event(user, repaid_underlying, amount, &events, &HashSet::new())
        .expect("the repaid reserve's aToken carries the collateral adjustment");
    assert_eq!(
        matched.token_address, repaid_a_token,
        "the adjustment belongs to the aToken of the reserve the Repay names,          not the first same-user same-amount position"
    );
    assert_eq!(matched.log_index, 11);
}

/// The interest-exceeds branch (`Mint` whose `balance_increase` exceeds its
/// `amount`) carries the same aToken discriminator as the `Burn` branch.
#[test]
fn collateral_adjustment_pairs_the_interest_exceeds_mint_to_the_repaid_reserves_a_token() {
    let logs = TestLogs::new();
    let user = Address::repeat_byte(0xA0);
    let other_underlying = Address::repeat_byte(0x31);
    let other_a_token = Address::repeat_byte(0x32);
    let repaid_underlying = Address::repeat_byte(0x33);
    let repaid_a_token = Address::repeat_byte(0x34);
    let db = fresh_db_with_two_collateral_reserves(
        other_underlying,
        other_a_token,
        repaid_underlying,
        repaid_a_token,
    );
    let conn = db.lock();
    let mut substrate =
        crate::updater::run::seed::ChunkSeed::for_tests(&conn, 1, 1, &[]).into_substrate();
    let mut parser = TransactionOperationsParser::new(
        1,
        1,
        Address::repeat_byte(0x99),
        None,
        None,
        &mut substrate,
    )
    .unwrap();
    let scaled_amount = U256::from(10u64);
    let adjustment = U256::from(1_000u64);
    let mut other_mint = scaled_event(
        &logs,
        10,
        ScaledTokenEventType::CollateralMint,
        user,
        other_a_token,
        scaled_amount,
        TEST_INDEX,
    );
    other_mint.balance_increase = Some(scaled_amount + adjustment);
    let mut repaid_mint = scaled_event(
        &logs,
        11,
        ScaledTokenEventType::CollateralMint,
        user,
        repaid_a_token,
        scaled_amount,
        TEST_INDEX,
    );
    repaid_mint.balance_increase = Some(scaled_amount + adjustment);
    let events = vec![other_mint, repaid_mint];
    let matched = parser
        .find_collateral_adjustment_event(
            user,
            repaid_underlying,
            adjustment,
            &events,
            &HashSet::new(),
        )
        .expect("the interest-exceeds Mint of the repaid reserve's aToken is the adjustment");
    assert_eq!(
        matched.token_address, repaid_a_token,
        "the interest-exceeds Mint is filtered by the same aToken discriminator"
    );
    assert_eq!(matched.log_index, 11);
}

/// A Withdraw whose interest exceeds the withdrawal must claim the withdrawing
/// user's own interest-Mint, not another user's Mint on the same aToken.
#[test]
#[expect(clippy::items_after_statements)]
fn create_withdraw_operation_matches_the_users_interest_mint_not_another_users() {
    let logs = TestLogs::new();
    use alloy::primitives::{Bytes, Log as AlloyLog, B256};
    let user = Address::repeat_byte(0xA0);
    let other_user = Address::repeat_byte(0xA1);
    let reserve = Address::repeat_byte(0x31);
    let a_token = Address::repeat_byte(0x32);
    let other_reserve = Address::repeat_byte(0x41);
    let other_a_token = Address::repeat_byte(0x42);
    let db = fresh_db_with_two_collateral_reserves(reserve, a_token, other_reserve, other_a_token);
    let conn = db.lock();
    let mut substrate =
        crate::updater::run::seed::ChunkSeed::for_tests(&conn, 1, 1, &[]).into_substrate();
    let mut parser = TransactionOperationsParser::new(
        1,
        1,
        Address::repeat_byte(0x99),
        None,
        None,
        &mut substrate,
    )
    .unwrap();
    let withdraw_amount = U256::from(1_000u64);
    let mut data = vec![0u8; 32];
    data[..32].copy_from_slice(&withdraw_amount.to_be_bytes::<32>());
    let withdraw_log = Log {
        inner: AlloyLog::new_unchecked(
            Address::repeat_byte(0x99),
            vec![
                aave_event_decoder::AAVE_WITHDRAW_TOPIC,
                B256::left_padding_from(reserve.as_slice()),
                B256::left_padding_from(user.as_slice()),
                B256::left_padding_from(user.as_slice()),
            ],
            Bytes::from(data),
        ),
        block_hash: None,
        block_number: None,
        block_timestamp: None,
        transaction_hash: None,
        transaction_index: None,
        log_index: Some(20),
        removed: false,
    };
    let mint_amount = U256::from(100u64);
    let balance_increase = U256::from(1_100u64);
    let mut other_mint = scaled_event(
        &logs,
        10,
        ScaledTokenEventType::CollateralMint,
        other_user,
        a_token,
        mint_amount,
        TEST_INDEX,
    );
    other_mint.balance_increase = Some(balance_increase);
    let mut user_mint = scaled_event(
        &logs,
        11,
        ScaledTokenEventType::CollateralMint,
        user,
        a_token,
        mint_amount,
        TEST_INDEX,
    );
    user_mint.balance_increase = Some(balance_increase);
    let transfer = transfer_to_event(
        &logs,
        12,
        ScaledTokenEventType::Erc20CollateralTransfer,
        Address::ZERO,
        user,
        a_token,
        mint_amount,
    );
    let events = vec![other_mint, user_mint, transfer];
    let mut assigned = HashSet::new();
    let op = parser
        .create_withdraw_operation(0, &withdraw_log, &events, &mut assigned)
        .expect("the user's interest-Mint matches the withdrawal");
    assert_eq!(op.scaled_events.len(), 1);
    assert_eq!(op.scaled_events[0].log_index, 11);
    assert_eq!(op.scaled_events[0].user_address, user);
    assert_eq!(op.transfer_events[0].log_index, Some(12));
    assert!(
        !assigned.contains(&10),
        "another user's Mint is never claimed by this withdrawal"
    );
}

/// An accrual Mint pairs with the Transfer emitted immediately before it, so
/// two accrual mints on one aToken cannot steal or swap one another's transfer.
#[test]
fn interest_accrual_pairs_each_mint_with_its_preceding_transfer() {
    let logs = TestLogs::new();
    let user = Address::repeat_byte(0xA0);
    let reserve = Address::repeat_byte(0x31);
    let a_token = Address::repeat_byte(0x32);
    let other_reserve = Address::repeat_byte(0x41);
    let other_a_token = Address::repeat_byte(0x42);
    let db = fresh_db_with_two_collateral_reserves(reserve, a_token, other_reserve, other_a_token);
    let conn = db.lock();
    let mut substrate =
        crate::updater::run::seed::ChunkSeed::for_tests(&conn, 1, 1, &[]).into_substrate();
    let parser = TransactionOperationsParser::new(
        1,
        1,
        Address::repeat_byte(0x99),
        None,
        None,
        &mut substrate,
    )
    .unwrap();
    let amount = U256::from(500u64);
    let mut early_mint = scaled_event(
        &logs,
        10,
        ScaledTokenEventType::CollateralMint,
        user,
        a_token,
        amount,
        TEST_INDEX,
    );
    early_mint.balance_increase = Some(amount);
    let transfer = transfer_to_event(
        &logs,
        11,
        ScaledTokenEventType::Erc20CollateralTransfer,
        Address::ZERO,
        user,
        a_token,
        amount,
    );
    let mut late_mint = scaled_event(
        &logs,
        12,
        ScaledTokenEventType::CollateralMint,
        user,
        a_token,
        amount,
        TEST_INDEX,
    );
    late_mint.balance_increase = Some(amount);
    let events = vec![early_mint, transfer, late_mint];
    let mut assigned = HashSet::new();
    let mut next_op_id = 0;
    let operations =
        parser.create_interest_accrual_operations(&events, &mut assigned, &mut next_op_id);
    assert_eq!(operations.len(), 2, "both accrual mints become operations");
    let early = operations
        .iter()
        .find(|op| op.scaled_events[0].log_index == 10)
        .expect("the early mint has an operation");
    let late = operations
        .iter()
        .find(|op| op.scaled_events[0].log_index == 12)
        .expect("the late mint has an operation");
    assert!(
        early.transfer_events.is_empty(),
        "the Transfer emitted after the early Mint cannot belong to it"
    );
    assert_eq!(
        late.transfer_events.first().and_then(|log| log.log_index),
        Some(11),
        "the closest preceding Transfer pairs with the late Mint"
    );
}

/// A receipt log with no `logIndex` has no legal position and must refuse at
/// the parser boundary rather than colliding with log 0.
#[test]
fn a_missing_log_index_is_refused_at_the_parser_boundary() {
    let mut log = test_log(0, &aave_event_decoder::AAVE_SUPPLY_TOPIC);
    log.log_index = None;
    let error = log_idx_value(&log).expect_err("a missing log index refuses");
    assert!(
        matches!(error, ParseError::MissingLogIndex { .. }),
        "got {error:?}"
    );
    let claimed = Operation {
        operation_id: 1,
        operation_type: OperationType::Unknown,
        pool_revision: 9,
        pool_event: Some(&log),
        scaled_events: Vec::new(),
        transfer_events: Vec::new(),
        balance_transfer_events: Vec::new(),
        minted_to_treasury_amount: None,
        debt_to_cover: None,
        validation_errors: Vec::new(),
    };
    assert!(
        matches!(
            claimed.claimed_log_indices(),
            Err(ParseError::MissingLogIndex { .. })
        ),
        "operation claims also refuse a position-less log"
    );
}

/// A transfer report missing one side is an ill-formed event, never normalised
/// to the meaningful zero address.
#[test]
fn a_transfer_report_missing_an_endpoint_refuses_classification() {
    let logs = TestLogs::new();
    let mut ev = transfer_to_event(
        &logs,
        7,
        ScaledTokenEventType::Erc20CollateralTransfer,
        Address::from([0x11; 20]),
        Address::from([0x22; 20]),
        Address::from([0x33; 20]),
        U256::from(5u64),
    );
    ev.target_address = None;
    let error = EventOwnership::classify(&[ev]).expect_err("missing endpoint refuses");
    assert!(
        matches!(error, ParseError::IllFormedEvent { .. }),
        "got {error:?}"
    );
}

/// Validation misses refuse the parse instead of leaving an unread Vec on a
/// returned operation.
#[test]
fn an_operation_validation_miss_refuses_the_parse() {
    let log = test_log(9, &aave_event_decoder::AAVE_SUPPLY_TOPIC);
    let mut op = Operation {
        operation_id: 3,
        operation_type: OperationType::Supply,
        pool_revision: 9,
        pool_event: Some(&log),
        scaled_events: Vec::new(),
        transfer_events: Vec::new(),
        balance_transfer_events: Vec::new(),
        minted_to_treasury_amount: None,
        debt_to_cover: None,
        validation_errors: Vec::new(),
    };
    let error = TransactionOperationsParser::validate_operation(&mut op)
        .expect_err("a SUPPLY with no collateral event refuses");
    assert!(
        matches!(
            error,
            ParseError::Validation {
                operation_id: 3,
                ..
            }
        ),
        "got {error:?}"
    );
}

/// Borrow/repay validation names the observed debt-event count consistently
/// across both standard and GHO operation spellings.
#[test]
fn debt_validation_names_the_observed_event_count() {
    for operation_type in [
        OperationType::Borrow,
        OperationType::GhoBorrow,
        OperationType::Repay,
        OperationType::GhoRepay,
    ] {
        let log = test_log(9, &aave_event_decoder::AAVE_SUPPLY_TOPIC);
        let mut op = Operation {
            operation_id: 3,
            operation_type,
            pool_revision: 9,
            pool_event: Some(&log),
            scaled_events: Vec::new(),
            transfer_events: Vec::new(),
            balance_transfer_events: Vec::new(),
            minted_to_treasury_amount: None,
            debt_to_cover: None,
            validation_errors: Vec::new(),
        };
        let error = TransactionOperationsParser::validate_operation(&mut op)
            .expect_err("an operation with no debt event refuses");
        assert!(
            error.to_string().contains("got 0"),
            "{operation_type:?}: {error}"
        );
    }
}

/// A truncated `LiquidationCall` data payload refuses instead of defaulting its
/// debtToCover word to zero.
#[test]
fn a_truncated_liquidation_call_data_refuses_the_debt_word() {
    use alloy::primitives::{Bytes, Log as AlloyLog};
    let inner = AlloyLog::new_unchecked(
        Address::ZERO,
        vec![aave_event_decoder::AAVE_LIQUIDATION_CALL_TOPIC],
        Bytes::from(vec![0u8; 16]),
    );
    let log = Log {
        inner,
        block_hash: None,
        block_number: None,
        block_timestamp: None,
        transaction_hash: None,
        transaction_index: None,
        log_index: Some(3),
        removed: false,
    };
    let error = super::liquidation::liquidation_debt_to_cover(&log)
        .expect_err("short data refuses the debt word");
    assert!(
        matches!(error, ParseError::IllFormedEvent { .. }),
        "got {error:?}"
    );
}
