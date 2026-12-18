use super::*;
use std::collections::HashMap;

use alloy::primitives::{Bytes, Log as AlloyLog, B256, U256};
use alloy::rpc::types::Log;
use degenbot_core::canonical_head::ChainAnchor;
use degenbot_db::fixture::FixtureDb;
use degenbot_decoders::aave_event_decoder::{AAVE_MINT_TOPIC, AAVE_SUPPLY_TOPIC};

use crate::operations::{
    LiquidationPattern, Operation, OperationType, ScaledTokenEvent, ScaledTokenEventType,
};
use crate::processors::{ScaledTokenEventData, ScaledTokenProcessor};
use crate::projection::{
    reduce_configuration, ConfigurationEffect, ContractRole, GenerationEntity, GenerationRef,
};
use crate::ray_div;
use crate::updater::evidence::TransactionEvidence;

/// The fixture transaction every test's deltas are positioned in: one
/// block, one transaction, block-wide log indices.
fn fixture_tx() -> TxRef {
    let anchor = ChainAnchor::new(1, 100, B256::repeat_byte(0x11), B256::repeat_byte(0x22))
        .expect("the fixture anchor is complete");
    TxRef::new(anchor, B256::repeat_byte(0x33), 0).expect("the fixture transaction names its hash")
}

/// The market identity the dispatch fixtures reduce under: the fixture
/// market, its Pool, and the GHO vToken a test's dispatch resolves.
fn fixture_market(gho_vtoken: Option<Address>) -> MarketIdentity {
    MarketIdentity {
        market_id: 1,
        chain_id: 1,
        pool_address: fixture_pool(),
        gho_token_address: None,
        gho_vtoken_address: gho_vtoken,
    }
}

/// A fresh in-memory write-capable DB seeded with a single market
/// (id 1, chain 1) + a single asset (id 1, aToken rev 1) + its erc20
/// parents. Mirrors run.rs's `fresh_db` test harness.
fn fixture_seed(conn: &rusqlite::Connection, users: &[Address]) -> ChunkSubstrate {
    let _ = users;
    crate::updater::run::seed::ChunkSeed::for_tests_users(conn, 1, 1, users).into_substrate()
}

fn fresh_db_with_asset() -> FixtureDb {
    let (db, _state) = FixtureDb::open_in_memory_for_writes().unwrap();
    {
        let conn = db.lock();
        conn.execute(
            "INSERT INTO aave_v3_markets (id, chain_id, name, active, last_update_block) \
                 VALUES (1, 1, 'mainnet', 1, NULL)",
            [],
        )
        .unwrap();
        // Seed a POOL contract row (the parser's `lookup_pool_revision_on_conn`).
        conn.execute(
            "INSERT INTO aave_v3_contracts (market_id, name, address, revision) \
                 VALUES (1, 'POOL', '0xpool', 9)",
            [],
        )
        .unwrap();
        // Seed the erc20 parents: underlying (id 1), aToken (id 2), vToken (id 3).
        conn.execute(
            "INSERT INTO erc20_tokens (id, chain, address) VALUES \
                 (1, 1, '0x00000000000000000000000000000000000000aa'), (2, 1, '0x00000000000000000000000000000000000000bb'), (3, 1, '0x00000000000000000000000000000000000000cc')",
            [],
        )
        .unwrap();
        conn.execute(
                "INSERT INTO aave_v3_assets \
                    (id, market_id, underlying_asset_id, a_token_id, a_token_revision, \
                     v_token_id, v_token_revision, liquidity_index, liquidity_rate, \
                     borrow_index, borrow_rate) \
                 VALUES (1, 1, 1, 2, 1, 3, 1, '1000000000000000000000000000', '0', '1000000000000000000000000000', '0')",
                [],
            )
            .unwrap();
    }
    db
}

/// Construct a synthetic Pool `SUPPLY` event log + its matched aToken
/// `Mint` event log. The Pool event's `data` word 0 = the supplyAmount;
/// the aToken Mint's `value`/`balance_increase`/`index` fields drive the
/// enricher + processor.
/// Construct a minimal `Log` for tests.
/// The 32-byte indexed topic an `address` occupies in a log's `topics`.
pub(super) fn topic_of(address: Address) -> B256 {
    B256::left_padding_from(address.as_slice())
}

pub(super) fn make_log(idx: u64, address: Address, topics: Vec<B256>, data: Bytes) -> Log {
    let inner = AlloyLog::new_unchecked(address, topics, data);
    Log {
        inner,
        block_hash: None,
        block_number: Some(1),
        block_timestamp: None,
        transaction_hash: None,
        transaction_index: None,
        log_index: Some(idx),
        removed: false,
    }
}

/// `OperationType::MintToTreasury` scaled-amount calculation — the
/// revision split. This is
/// the parity-gate zero-drift surface for the `MintToTreasury` path: rev >= 9 →
/// CEIL, rev <= 8 → `HALF_UP`.
#[test]
fn mint_to_treasury_scaled_amount_revision_split() {
    use crate::RAY;
    // amountMinted = 1000 (underlying), liquidity_index = 3 RAY.
    // rev 9+: ray_div_ceil(1000, 3*RAY) — 1000/3 rounds up.
    let minted = U256::from(1_000u64);
    let index = U256::from(3u64) * RAY;
    let v9 = crate::ray_div_ceil(minted, index).unwrap();
    let v8 = ray_div(minted, index, Some(crate::RayRounding::HalfUp)).unwrap();
    // 1000/3 = 333.33... → ceil = 334, half_up = 333.
    assert_eq!(v9, U256::from(334u64));
    assert_eq!(v8, U256::from(333u64));
    assert_ne!(v9, v8, "the rev-9 CEIL vs rev-8 HALF_UP split must differ");
}

/// The market's Pool for the discount-context fixtures: the contract that
/// reports its own deficit.
pub(super) fn fixture_pool() -> Address {
    Address::from([0x99; 20])
}

// ── GHO interest-accrual dispatch ──────────────────────────

/// Seed an in-memory DB with a market + a GHO debt asset (V4, no
/// discount) whose vToken erc20 is `0xvtoken`. Returns (db, `vtoken_addr`).
fn fresh_db_with_gho_debt_asset() -> (FixtureDb, Address) {
    use degenbot_core::address_utils::address_to_checksum_string;
    use rusqlite::params;
    let (db, _state) = FixtureDb::open_in_memory_for_writes().unwrap();
    // A real 20-byte vToken address (stored as its EIP-55 checksum so
    // `lookup_asset_by_token_address_on_conn` matches `addr_to_hex`).
    let vtoken = Address::from([0xAB; 20]);
    let vtoken_str = address_to_checksum_string(&vtoken);
    {
        let conn = db.lock();
        conn.execute(
            "INSERT INTO aave_v3_markets (id, chain_id, name, active, last_update_block) \
                 VALUES (1, 1, 'mainnet', 1, NULL)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO erc20_tokens (id, chain, address) VALUES \
                 (1, 1, '0xgho'), (2, 1, ?1)",
            params![vtoken_str],
        )
        .unwrap();
        // GHO debt asset: underlying=1 (GHO), vToken=2, v_token_revision=4
        // (V4 — no discount; exercises the no-discount interest-accrual
        // branch of UnifiedGhoProcessor).
        conn.execute(
            "INSERT INTO aave_v3_assets \
                    (id, market_id, underlying_asset_id, a_token_id, a_token_revision, \
                     v_token_id, v_token_revision, liquidity_index, liquidity_rate, \
                     borrow_index, borrow_rate) \
                 VALUES (1, 1, 1, 2, 4, 2, 4, '0', '0', '0', '0')",
            [],
        )
        .unwrap();
    }
    (db, vtoken)
}

/// Build a synthetic `GhoDebtMint` scaled event (the GHO vToken's `Mint`
/// for pure interest accrual: `value == balance_increase`).
fn make_gho_debt_mint_interest_event(
    log_idx: u64,
    vtoken: Address,
    user: Address,
    amount: U256,
    index: U256,
) -> ScaledTokenEvent<'static> {
    // `decoded` is unread by dispatch_interest_accrual / build_gho_chunk_event
    // (they consume the flat fields); pass a Mint variant for shape parity.
    let decoded = crate::operations::ScaledTokenEventData::Mint {
        caller: user,
        on_behalf_of: user,
        value: amount,
        balance_increase: amount,
        index,
    };
    let log = Box::leak(Box::new(make_log(
        log_idx,
        vtoken,
        vec![
            degenbot_decoders::aave_event_decoder::AAVE_MINT_TOPIC,
            B256::left_padding_from(user.as_slice()),
            B256::left_padding_from(user.as_slice()),
        ],
        Bytes::default(),
    )));
    ScaledTokenEvent {
        log,
        decoded,
        event_type: ScaledTokenEventType::GhoDebtMint,
        token_address: vtoken,
        user_address: user,
        caller_address: Some(user),
        from_address: None,
        target_address: None,
        amount,
        balance_increase: Some(amount),
        index: Some(index),
        log_index: log_idx,
    }
}

/// `dispatch_interest_accrual` must route a `GhoDebtMint`
/// through the GHO discount processor (`build_gho_chunk_event` →
/// `process_gho_debt_mint`) instead of returning `Err(InvalidOperation)`.
/// This unit test pins the DISPATCH routing (no deferral + a
/// `ScaledTokenMint` chunk event produced).
#[test]
fn dispatch_interest_accrual_routes_gho_debt_mint_through_gho_processor() {
    let (db, vtoken) = fresh_db_with_gho_debt_asset();
    let user = Address::from([0x42; 20]);
    let amount = U256::from(1_000u64);
    let index = U256::from(1_000_000_000u64); // a non-trivial borrow index
    let ev = make_gho_debt_mint_interest_event(7, vtoken, user, amount, index);
    let op = Operation {
        operation_id: 1,
        operation_type: OperationType::InterestAccrual,
        pool_revision: 9,
        pool_event: None,
        scaled_events: vec![ev],
        transfer_events: Vec::new(),
        balance_transfer_events: Vec::new(),
        minted_to_treasury_amount: None,
        debt_to_cover: None,
        validation_errors: Vec::new(),
    };
    let conn = db.lock();
    let discounts = HashMap::new();
    let logs: Vec<&Log> = Vec::new();
    let gho_ctx = GhoDiscountContext::new(&logs, &discounts, Some(vtoken), fixture_pool())
        .expect("fixture context constructs");
    let mut substrate = fixture_seed(&conn, &[user]);
    let mut view = ProjectionView::new();
    let mut reducer = OperationReducer::new(
        fixture_market(Some(vtoken)),
        fixture_tx(),
        &discounts,
        &mut substrate,
        &mut view,
    );
    reducer
        .dispatch_interest_accrual(&op, &gho_ctx)
        .expect("GHO interest accrual must not defer");
    assert_eq!(
        reducer.deltas().len(),
        1,
        "the single GhoDebtMint must produce one delta"
    );
    match reducer.deltas()[0].effect() {
        DeltaEffect::ScaledBalance { subject, .. } => {
            assert_eq!(
                subject.position,
                ScaledTokenPosition::Debt,
                "GHO interest accrual → debt position"
            );
        }
        other => panic!("expected a scaled-balance delta, got {other:?}"),
    }
}

/// `dispatch_deficit_coverage`: the `CollateralTransfer` (BT
/// variant, with `.index` set) is SKIPPED (the BT log is in
/// `op.balance_transfer_events`, paired with the `Erc20CollateralTransfer`
/// that handles the delta), and the `Erc20CollateralTransfer` event is
/// paired with the BT log via `decode_balance_transfer_log` lookup
/// (`dispatch_balance_transfer`'s `find_map` +
/// `override_transfer_with_paired_bt`) — its `scaled_amount` is the BT's
/// SCALED value, NOT the unscaled ERC20 Transfer amount.
///
/// Dispatching both the `Erc20CollateralTransfer` (unscaled `ev.amount`)
/// and the `CollateralTransfer` (BT, scaled `ev.amount`) as `chunk_events`
/// double-bills the position: the unscaled amount `168401963` over-debits
/// the scaled balance `148831960` and the uint128-negative guard rejects
/// it (on-chain `UserState.balance` is uint128, `AToken.rev_1.sol:1712`).
#[test]
fn dispatch_deficit_coverage_pairs_erc20_transfer_with_paired_balance_transfer() {
    use crate::RAY;
    use degenbot_core::address_utils::address_to_checksum_string;
    use degenbot_decoders::aave_event_decoder::AAVE_BALANCE_TRANSFER_TOPIC;
    use degenbot_decoders::aave_event_decoder::AAVE_BURN_TOPIC;
    use rusqlite::params;
    let db = fresh_db_with_asset();
    let a_token = Address::from([0x98; 20]);
    let a_token_str = address_to_checksum_string(&a_token);
    {
        let conn = db.lock();
        // Replace the seeded asset row (which has aToken at '0xatoken' —
        // a non-hex placeholder) with a real 20-byte aToken address so
        // `lookup_asset_by_token_address_on_conn` matches `addr_to_hex`.
        conn.execute("DELETE FROM aave_v3_assets WHERE id=1", [])
            .unwrap();
        conn.execute(
            "INSERT INTO erc20_tokens (id, chain, address) VALUES (4, 1, ?1)",
            params![a_token_str],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO aave_v3_assets \
                    (id, market_id, underlying_asset_id, a_token_id, a_token_revision, \
                     v_token_id, v_token_revision, liquidity_index, liquidity_rate, \
                     borrow_index, borrow_rate) \
                 VALUES (1, 1, 1, 4, 1, 3, 1, ?1, '0', '0', '0')",
            params![RAY.to_string()],
        )
        .unwrap();
    }
    let user = Address::from([0x53; 20]);
    let recipient = Address::from([0xD4; 20]);
    let index = U256::from(1_131_490_601_199_816u64) * RAY; // a real liquidity index
                                                            // The unscaled ERC20 Transfer amount (= the underlying deposit transfer).
                                                            // 168401963 / index ≈ 148831959 — the unscaled amount EXCEEDS the
                                                            // user's scaled balance (148831960) by the difference between the
                                                            // unscaled + the scaled: `168401963 - 148831959 = 19_570_004` → the
                                                            // uint128 guard fires.
    let unscaled_amount = U256::from(168_401_963u64);
    let bt_scaled = U256::from(148_831_959u64);

    // 1) Build the ERC20 Transfer event log (idx 214): it carries
    // `ev.amount = unscaled_amount`, the unscaled leg the pairing must
    // override.
    // The Transfer log has 3 indexed topics + 32-byte data. (For the
    // Erc20CollateralTransfer variant the parser does NOT read the
    // topics' order precedence, but constructs the `ScaledTokenEvent`
    // with the decoded fields.)
    let transfer_log = Box::leak(Box::new(make_log(
        214,
        a_token,
        vec![
            B256::left_padding_from(user.as_slice()),
            B256::left_padding_from(recipient.as_slice()),
        ],
        Bytes::from({
            let mut d = vec![0u8; 32];
            unscaled_amount
                .to_be_bytes::<32>()
                .iter()
                .enumerate()
                .for_each(|(i, b)| d[i] = *b);
            d
        }),
    )));
    let erc20_xfer = ScaledTokenEvent {
        log: transfer_log,
        decoded: crate::operations::ScaledTokenEventData::Transfer {
            from: user,
            to: recipient,
            value: unscaled_amount,
        },
        event_type: ScaledTokenEventType::Erc20CollateralTransfer,
        token_address: a_token,
        user_address: user,
        caller_address: None,
        from_address: Some(user),
        target_address: Some(recipient),
        amount: unscaled_amount,
        balance_increase: None,
        index: None,
        log_index: 214,
    };

    // 2) Build the BT event log (idx 216) — this is the
    // `CollateralTransfer` BT-variant that holds the SCALED amount. It's
    // also the log in `op.balance_transfer_events` (the orchestrator's
    // `create_deficit_coverage_operations` inserts the BT-variant at
    // `paired_events[1]` + pushes its `&Log` into `bt_events`).
    let bt_value = bt_scaled;
    let bt_log = Box::leak(Box::new(make_log(
        216,
        a_token,
        vec![
            AAVE_BALANCE_TRANSFER_TOPIC,
            B256::left_padding_from(user.as_slice()),
            B256::left_padding_from(recipient.as_slice()),
        ],
        Bytes::from({
            let mut d = vec![0u8; 64];
            bt_value
                .to_be_bytes::<32>()
                .iter()
                .enumerate()
                .for_each(|(i, b)| d[i] = *b);
            index
                .to_be_bytes::<32>()
                .iter()
                .enumerate()
                .for_each(|(i, b)| d[32 + i] = *b);
            d
        }),
    )));
    let bt_evt = ScaledTokenEvent {
        log: bt_log,
        decoded: crate::operations::ScaledTokenEventData::BalanceTransfer {
            from: user,
            to: recipient,
            value: bt_value,
            index,
        },
        event_type: ScaledTokenEventType::CollateralTransfer,
        token_address: a_token,
        user_address: user,
        caller_address: None,
        from_address: Some(user),
        target_address: Some(recipient),
        amount: bt_value,
        balance_increase: Some(U256::ZERO),
        index: Some(index),
        log_index: 216,
    };

    // 3) Build the Burn event (deficit-coverage burn) — the second-pass
    // burn handler produces a `ScaledTokenBurn` chunk_event (NOT a transfer),
    // so it doesn't affect the transfer-leg count assertion.
    // we build a complete Burn log so `build_scaled_event_chunk_event`'s
    // collateral-burn arm can compute a scaled amount (via `ray_div`).
    let burn_amount = U256::from(100u64);
    let burn_log = Box::leak(Box::new(make_log(
        217,
        a_token,
        vec![
            AAVE_BURN_TOPIC,
            B256::left_padding_from(user.as_slice()),
            B256::left_padding_from(user.as_slice()),
        ],
        Bytes::from({
            let mut d = vec![0u8; 96];
            burn_amount
                .to_be_bytes::<32>()
                .iter()
                .enumerate()
                .for_each(|(i, b)| d[i] = *b);
            U256::ZERO
                .to_be_bytes::<32>()
                .iter()
                .enumerate()
                .for_each(|(i, b)| d[32 + i] = *b);
            index
                .to_be_bytes::<32>()
                .iter()
                .enumerate()
                .for_each(|(i, b)| d[64 + i] = *b);
            d
        }),
    )));
    let burn_evt = ScaledTokenEvent {
        log: burn_log,
        decoded: crate::operations::ScaledTokenEventData::Burn {
            from: user,
            target: user,
            value: burn_amount,
            balance_increase: U256::ZERO,
            index,
        },
        event_type: ScaledTokenEventType::CollateralBurn,
        token_address: a_token,
        user_address: user,
        caller_address: None,
        from_address: Some(user),
        target_address: Some(user),
        amount: burn_amount,
        balance_increase: Some(U256::ZERO),
        index: Some(index),
        log_index: 217,
    };

    // 4) Construct the DeficitCoverage op — mirrors the orchestrator's
    // `create_deficit_coverage_operations` `paired_events = [erc20, BT, burn]`
    // ordering + `balance_transfer_events = [BT log]`.
    let op = Operation {
        operation_id: 1,
        operation_type: OperationType::DeficitCoverage,
        pool_revision: 9,
        pool_event: None,
        scaled_events: vec![erc20_xfer, bt_evt, burn_evt],
        transfer_events: Vec::new(),
        balance_transfer_events: vec![bt_log],
        minted_to_treasury_amount: None,
        debt_to_cover: None,
        validation_errors: Vec::new(),
    };

    let conn = db.lock();
    let discounts = HashMap::new();
    let mut substrate = fixture_seed(&conn, &[user, recipient]);
    let mut view = ProjectionView::new();
    let mut reducer = OperationReducer::new(
        fixture_market(None),
        fixture_tx(),
        &discounts,
        &mut substrate,
        &mut view,
    );
    reducer
        .dispatch_deficit_coverage(&op)
        .expect("DeficitCoverage dispatch must not defer");

    // Expectation: exactly TWO chunk_events — ONE `ScaledTokenTransfer`
    // (the ERC20 paired with the BT — the BT-supplied scaled amount),
    // the other `ScaledTokenBurn` (the deficit-coverage burn). The
    // `CollateralTransfer` (BT) VARIANT is SKIPPED (the BT log is in
    // `op.balance_transfer_events`, paired with the ERC20 Transfer).
    // A THIRD event (= ERC20 + BT + Burn) would double-bill the user via
    // the BT chunk_event.
    assert_eq!(
            reducer.deltas().len(),
            2,
            "DeficitCoverage must emit exactly 2 deltas (the ERC20 paired with the BT + the deficit burn)"
        );

    let (scaled_amount, transfer_index) = reducer
        .deltas()
        .iter()
        .find_map(|delta| match delta.effect() {
            DeltaEffect::ScaledTransfer {
                scaled_amount,
                index,
                ..
            } => Some((*scaled_amount, *index)),
            _ => None,
        })
        .expect("a scaled-transfer delta must be present");
    assert_eq!(
            scaled_amount, bt_scaled,
            "the ERC20 Transfer must be paired with the BT — the transfer's scaled amount must be the BT's scaled value (148831959), not the unscaled ERC20 amount (168401963)"
        );
    assert_eq!(
        transfer_index, index,
        "the transfer's index must be the BT's liquidity index (NOT the zero fallback)"
    );
    assert!(
        reducer
            .deltas()
            .iter()
            .any(|delta| matches!(delta.effect(), DeltaEffect::ScaledBalance { .. })),
        "the deficit-coverage burn delta must be present: {:?}",
        reducer
            .deltas()
            .iter()
            .map(CanonicalDelta::encode)
            .collect::<Vec<_>>()
    );
}

// ── COMBINED_BURN (N liquidations share 1 burn) ──────────────────────
// A Balancer flash-loan liquidation with 2 LiquidationCalls on the same
// (user, USDC debt) produces exactly 1 vUSDC DebtBurn (value = liq#2's
// debtToCover) + 1 repay-path DebtMint (balInc > value). The parser detects
// `LiquidationPattern.COMBINED_BURN`; the dispatch covers EVERY leg's
// `debtToCover` (one divided delta per leg, as the chain's per-leg
// `_burnDebtTokens` moves storage) and skips the Mint entirely (both legs
// are burns). Sizing the burn by the one op the shared burn attached to
// under-burns by the other leg's scaled amount, and applying the DebtMint
// as a standard borrow over-mints: the pair diverges from chain
// `scaledBalanceOf` by 262_371_189_504.

/// Build a synthetic `LiquidationCall` log.
fn make_liquidation_call_log(
    idx: u64,
    collateral_asset: Address,
    debt_asset: Address,
    user: Address,
    debt_to_cover: U256,
) -> Log {
    let mut data = vec![0u8; 128];
    debt_to_cover
        .to_be_bytes::<32>()
        .iter()
        .enumerate()
        .for_each(|(i, b)| {
            data[i] = *b;
        });
    make_log(
        idx,
        Address::from([0x99; 20]), // the Pool address (irrelevant here)
        vec![
            degenbot_decoders::aave_event_decoder::AAVE_LIQUIDATION_CALL_TOPIC,
            B256::left_padding_from(collateral_asset.as_slice()),
            B256::left_padding_from(debt_asset.as_slice()),
            B256::left_padding_from(user.as_slice()),
        ],
        Bytes::from(data),
    )
}

/// Build a synthetic vToken `Burn` scaled event (the `COMBINED_BURN`'s
/// shared debt burn).
fn make_debt_burn_event(
    log_idx: u64,
    vtoken: Address,
    user: Address,
    amount: U256,
    index: U256,
) -> ScaledTokenEvent<'static> {
    let decoded = crate::operations::ScaledTokenEventData::Burn {
        from: user,
        target: Address::ZERO,
        value: amount,
        balance_increase: U256::ZERO,
        index,
    };
    let log = Box::leak(Box::new(make_log(
        log_idx,
        vtoken,
        vec![
            degenbot_decoders::aave_event_decoder::AAVE_BURN_TOPIC,
            B256::left_padding_from(user.as_slice()),
            B256::left_padding_from(Address::ZERO.as_slice()),
        ],
        Bytes::default(),
    )));
    ScaledTokenEvent {
        log,
        decoded,
        event_type: ScaledTokenEventType::DebtBurn,
        token_address: vtoken,
        user_address: user,
        caller_address: None,
        from_address: Some(user),
        target_address: Some(Address::ZERO),
        amount,
        balance_increase: Some(U256::ZERO),
        index: Some(index),
        log_index: log_idx,
    }
}

/// Build a synthetic vToken `Mint` scaled event (the repay-path mint:
/// `balance_increase > value` → on-chain `_burnScaled` truth).
fn make_debt_mint_repay_event(
    log_idx: u64,
    vtoken: Address,
    user: Address,
    value: U256,
    balance_increase: U256,
    index: U256,
) -> ScaledTokenEvent<'static> {
    let decoded = crate::operations::ScaledTokenEventData::Mint {
        caller: user,
        on_behalf_of: user,
        value,
        balance_increase,
        index,
    };
    let log = Box::leak(Box::new(make_log(
        log_idx,
        vtoken,
        vec![
            degenbot_decoders::aave_event_decoder::AAVE_MINT_TOPIC,
            B256::left_padding_from(user.as_slice()),
            B256::left_padding_from(user.as_slice()),
        ],
        Bytes::default(),
    )));
    ScaledTokenEvent {
        log,
        decoded,
        event_type: ScaledTokenEventType::DebtMint,
        token_address: vtoken,
        user_address: user,
        caller_address: Some(user),
        from_address: None,
        target_address: None,
        amount: value,
        balance_increase: Some(balance_increase),
        index: Some(index),
        log_index: log_idx,
    }
}

/// `build_liquidation_patterns` detects `COMBINED_BURN` for a group whose
/// debt movements are fewer than its legs, and `dispatch_liquidation` (a)
/// covers the group's whole debt as one divided delta per leg's
/// `debtToCover` — every leg, at each leg's own rounding — and (b) treats
/// its sibling movement (here the repay-path `DebtMint`, whose net effect is
/// a burn) as a report of that same reduction, never as a movement of its
/// own.
///
/// Sizing every movement by liq#1's `debtToCover` alone (`47_005_978`, ~42
/// scaled — vs the three legs' `292_585_135_323`) diverges by
/// `rayDiv(292_538_129_344, idx)` per repeated leg.
#[test]
fn dispatch_liquidation_combined_burn_aggregates_debt_and_skips_mint() {
    use crate::{ray_div, RayRounding};
    use degenbot_core::address_utils::address_to_checksum_string;
    use rusqlite::params;

    let db = fresh_db_with_asset();
    let vtoken = Address::from([0x72; 20]);
    let vtoken_str = address_to_checksum_string(&vtoken);
    let underlying = Address::from([0xA0; 20]);
    let underlying_str = address_to_checksum_string(&underlying);
    // Rewrite the seeded erc20 rows (id 1=underlying, id 3=vToken) to real
    // hex addresses so the dispatch resolves the debt position by
    // `lookup_asset_by_token_address_on_conn` + the pattern builder by
    // `lookup_asset_by_underlying_address_on_conn`.
    {
        let conn = db.lock();
        conn.execute(
            "UPDATE erc20_tokens SET address = ?1 WHERE id = 1",
            params![underlying_str],
        )
        .unwrap();
        conn.execute(
            "UPDATE erc20_tokens SET address = ?1 WHERE id = 3",
            params![vtoken_str],
        )
        .unwrap();
    }

    let user = Address::from([0x4A; 20]);
    let index = U256::from(1_114_798_937_791u64).saturating_mul(U256::from(1_000_000_000u64));
    let dtc1 = U256::from(47_005_978u64);
    let dtc2 = U256::from(292_538_129_344u64);
    let dtc3 = U256::from(1_000_000_000u64);
    let per_leg = [dtc1, dtc2, dtc3];
    let total = dtc1 + dtc2 + dtc3;

    // Three LiquidationCall logs (collateral assets are irrelevant to the
    // debt leg; debtAsset = the underlying, user = the liquidated user).
    let liq = |log_index: u64, collateral: u8, debt_to_cover: U256| {
        Box::leak(Box::new(make_liquidation_call_log(
            log_index,
            Address::from([collateral; 20]),
            underlying,
            user,
            debt_to_cover,
        )))
    };
    let (liq1, liq2, liq3) = (
        liq(17, 0xC0, dtc1),
        liq(30, 0xC1, dtc2),
        liq(40, 0xC2, dtc3),
    );

    // The group's two movements (idx 6: the repay-path DebtMint, idx 19: the
    // DebtBurn), both carried by the first leg — mirrors the parser's
    // `collect_debt_movements` aggregate assignment, where fewer movements
    // than legs send every movement to the first leg's operation.
    let burn = make_debt_burn_event(19, vtoken, user, dtc2, index);
    let mint = make_debt_mint_repay_event(
        6,
        vtoken,
        user,
        U256::from(352_195_531u64),
        U256::from(399_201_509u64),
        index,
    );

    let op =
        |operation_id: u32, pool_event: &'static Log, scaled_events, debt_to_cover| Operation {
            operation_id,
            operation_type: OperationType::Liquidation,
            pool_revision: 9,
            pool_event: Some(pool_event),
            scaled_events,
            transfer_events: Vec::new(),
            balance_transfer_events: Vec::new(),
            minted_to_treasury_amount: None,
            debt_to_cover: Some(debt_to_cover),
            validation_errors: Vec::new(),
        };
    let op0 = op(0, liq1, vec![burn.clone(), mint.clone()], dtc1);
    let op1 = op(1, liq2, Vec::new(), dtc2);
    let op2 = op(2, liq3, Vec::new(), dtc3);
    let operations = vec![op0.clone(), op1.clone(), op2.clone()];

    // The pattern context detects COMBINED_BURN.
    let conn = db.lock();
    let discounts = HashMap::new();
    let logs: Vec<&Log> = Vec::new();
    let gho_ctx = GhoDiscountContext::new(&logs, &discounts, None, fixture_pool())
        .expect("fixture context constructs");
    let mut substrate = fixture_seed(&conn, &[user]);
    let mut view = ProjectionView::new();
    let mut reducer = OperationReducer::new(
        fixture_market(None),
        fixture_tx(),
        &discounts,
        &mut substrate,
        &mut view,
    );
    reducer
        .build_liquidation_patterns(&operations)
        .expect("the fixture seed holds both debt reserves");
    assert_eq!(
        reducer.liq_patterns.get_pattern(user, vtoken),
        Some(LiquidationPattern::CombinedBurn),
        "3 liquidations sharing 2 debt movements must detect COMBINED_BURN",
    );
    assert_eq!(
        reducer
            .liq_patterns
            .get_group(user, vtoken)
            .unwrap()
            .total_debt_to_cover(),
        total,
        "the group's total_debt_to_cover must be the sum of every leg's debtToCover",
    );
    reducer
        .dispatch_liquidation(&op0, &gho_ctx)
        .expect("op0 dispatch");
    reducer
        .dispatch_liquidation(&op1, &gho_ctx)
        .expect("op1 dispatch");
    reducer
        .dispatch_liquidation(&op2, &gho_ctx)
        .expect("op2 dispatch");

    let debt_burns: Vec<_> = reducer
            .deltas()
            .iter()
            .filter(|delta| matches!(delta.effect(), DeltaEffect::ScaledBalance { subject, .. } if subject.position == ScaledTokenPosition::Debt))
            .collect();
    let debt_credits: Vec<_> = reducer
            .deltas()
            .iter()
            .filter(|delta| matches!(delta.effect(), DeltaEffect::ScaledBalance { subject, balance_delta, .. } if subject.position == ScaledTokenPosition::Debt && !balance_delta.is_negative()))
            .collect();
    assert_eq!(
        debt_credits.len(),
        0,
        "the group's sibling movement must never become a debt credit"
    );

    // Each leg's delta = -ray_div(its own debtToCover, index, HalfUp) —
    // (rev 1 → `enricher_debt_burn` = HalfUp) — and together they cover the
    // group's whole debt.
    let expected_scaled = per_leg
        .iter()
        .map(|leg| ray_div(*leg, index, Some(RayRounding::HalfUp)).unwrap())
        .fold(U256::ZERO, |acc, leg| acc + leg);
    assert_eq!(
        debt_burns.len(),
        3,
        "one burn delta per liquidation leg; the group's sibling movement must not fire",
    );
    let mut actual_magnitude = U256::ZERO;
    for burn in &debt_burns {
        match burn.effect() {
            DeltaEffect::ScaledBalance {
                balance_delta,
                index: new_index,
                ..
            } => {
                actual_magnitude += if balance_delta.is_negative() {
                    U256::try_from(-*balance_delta).unwrap()
                } else {
                    U256::try_from(*balance_delta).unwrap()
                };
                assert_eq!(*new_index, index);
            }
            other => panic!("expected ScaledTokenBurn, got {other:?}"),
        }
    }
    assert_eq!(
            actual_magnitude, expected_scaled,
            "the movement must cover EVERY leg's debtToCover ({dtc1} + {dtc2} + {dtc3} = {total}), not liq#1's alone",
        );
}

/// A `COMBINED_BURN` window whose two legs' `debtToCover` rounding residues
/// sum past a whole scaled unit: each leg's `_burnDebtTokens` call divides at
/// its own `debtToCover` (the rev-5 debt-burn row divides FLOOR) rather than
/// dividing the summed `debtToCover` once.
#[test]
fn dispatch_liquidation_combined_burn_rounds_each_legs_debt_to_cover_separately() {
    use degenbot_core::address_utils::address_to_checksum_string;
    use rusqlite::params;

    let db = fresh_db_with_asset();
    let vtoken = Address::from([0x72; 20]);
    let vtoken_str = address_to_checksum_string(&vtoken);
    let underlying = Address::from([0xA0; 20]);
    let underlying_str = address_to_checksum_string(&underlying);
    {
        let conn = db.lock();
        conn.execute(
            "UPDATE erc20_tokens SET address = ?1 WHERE id = 1",
            params![underlying_str],
        )
        .unwrap();
        conn.execute(
            "UPDATE erc20_tokens SET address = ?1 WHERE id = 3",
            params![vtoken_str],
        )
        .unwrap();
        conn.execute(
            "UPDATE aave_v3_assets SET v_token_revision = 5 WHERE id = 1",
            [],
        )
        .unwrap();
    }

    let user = Address::from([0x4A; 20]);
    let index = U256::from(1_256_778_256_207_834_380_074_120_340u128);
    let dtc1 = U256::from(991_139_305u64);
    let dtc2 = U256::from(15_808_472_900u64);

    let liq1 = Box::leak(Box::new(make_liquidation_call_log(
        17,
        Address::from([0xC0; 20]),
        underlying,
        user,
        dtc1,
    )));
    let liq2 = Box::leak(Box::new(make_liquidation_call_log(
        30,
        Address::from([0xC1; 20]),
        underlying,
        user,
        dtc2,
    )));
    // The group's single shared movement: the two legs below outnumber it, so
    // the parser attaches it to the first leg's operation.
    let burn = make_debt_burn_event(19, vtoken, user, U256::from(15_808_472_899u64), index);

    let op0 = Operation {
        operation_id: 0,
        operation_type: OperationType::Liquidation,
        pool_revision: 9,
        pool_event: Some(liq1),
        scaled_events: vec![burn.clone()],
        transfer_events: Vec::new(),
        balance_transfer_events: Vec::new(),
        minted_to_treasury_amount: None,
        debt_to_cover: Some(dtc1),
        validation_errors: Vec::new(),
    };
    let op1 = Operation {
        operation_id: 1,
        operation_type: OperationType::Liquidation,
        pool_revision: 9,
        pool_event: Some(liq2),
        scaled_events: Vec::new(),
        transfer_events: Vec::new(),
        balance_transfer_events: Vec::new(),
        minted_to_treasury_amount: None,
        debt_to_cover: Some(dtc2),
        validation_errors: Vec::new(),
    };
    let operations = vec![op0.clone(), op1.clone()];

    let conn = db.lock();
    let discounts = HashMap::new();
    let logs: Vec<&Log> = Vec::new();
    let gho_ctx = GhoDiscountContext::new(&logs, &discounts, None, fixture_pool())
        .expect("fixture context constructs");
    let mut substrate = fixture_seed(&conn, &[user]);
    let mut view = ProjectionView::new();
    let mut reducer = OperationReducer::new(
        fixture_market(None),
        fixture_tx(),
        &discounts,
        &mut substrate,
        &mut view,
    );
    reducer
        .build_liquidation_patterns(&operations)
        .expect("the fixture seed holds the debt reserve");
    assert_eq!(
        reducer.liq_patterns.get_pattern(user, vtoken),
        Some(LiquidationPattern::CombinedBurn),
        "2 liquidations sharing 1 burn must detect COMBINED_BURN",
    );
    reducer
        .dispatch_liquidation(&op0, &gho_ctx)
        .expect("op0 dispatch");
    reducer
        .dispatch_liquidation(&op1, &gho_ctx)
        .expect("op1 dispatch");

    let mut total_burned = U256::ZERO;
    for delta in reducer.deltas() {
        if let DeltaEffect::ScaledBalance {
            subject,
            balance_delta,
            ..
        } = delta.effect()
        {
            if subject.position != ScaledTokenPosition::Debt {
                continue;
            }
            assert!(
                balance_delta.is_negative(),
                "the repay-path DebtMint must stay skipped; got debt delta {balance_delta:?}",
            );
            total_burned += U256::try_from(-*balance_delta).unwrap();
        }
    }
    assert_eq!(
        total_burned,
        U256::from(13_367_204_692u64),
        "the debt reduction must equal the chain's per-leg _burnDebtTokens movement \
             (floor(991,139,305·RAY/idx) + floor(15,808,472,900·RAY/idx) = 13,367,204,692), \
             not floor of the summed debtToCover (13,367,204,693)",
    );
}

// A debt burn whose vToken does NOT match any LiquidationCall's debt
// vToken — e.g. a cross-asset burn attached to a liquidation op, or a
// standalone (non-liquidation) repay — must NOT be classified as
// `COMBINED_BURN`. Grouping it under `entry().or_default()` creates a
// spurious 0-liquidation + 1-burn group; `detect_pattern` then returns
// `CombinedBurn` with `total_debt_to_cover() == 0`, and
// `dispatch_liquidation`'s COMBINED_BURN override sizes the burn by 0 —
// zeroing a debt balance chain expects ~1.28e15 on — a burn whose key
// has no liquidation group must NOT create one.
#[test]
fn build_liquidation_patterns_does_not_classify_standalone_burn_as_combined() {
    use degenbot_core::address_utils::address_to_checksum_string;
    use rusqlite::params;

    let db = fresh_db_with_asset();
    // WBTC underlying + vToken (the LC's debt asset) — group key A.
    let wbtc_underlying = Address::from([0xA0; 20]);
    let wbtc_vtoken = Address::from([0x72; 20]);
    // GHO vToken (the cross-asset burn's emitter) — must NOT form a group.
    let gho_vtoken = Address::from([0x99; 20]);
    let user = Address::from([0x4A; 20]);
    let index = U256::from(1_114_798_937_791u64).saturating_mul(U256::from(1_000_000_000u64));

    // Seed BOTH vToken rows so `build_liquidation_patterns` can resolve
    // the LC's debt vToken (1=underlying, 3=vToken already seeded by
    // fresh_db_with_asset — rewrite them). Add a second asset (GHO) row
    // so the GHO burn's emitter address is registered (parity with a real
    // market; the step-2 lookup uses the in-memory map, but we keep the DB
    // realistic).
    {
        let conn = db.lock();
        conn.execute(
            "UPDATE erc20_tokens SET address = ?1 WHERE id = 1",
            params![address_to_checksum_string(&wbtc_underlying)],
        )
        .unwrap();
        conn.execute(
            "UPDATE erc20_tokens SET address = ?1 WHERE id = 3",
            params![address_to_checksum_string(&wbtc_vtoken)],
        )
        .unwrap();
    }

    let dtc = U256::from(47_005_978u64);
    // WBTC-debt LiquidationCall (the real group).
    let liq = Box::leak(Box::new(make_liquidation_call_log(
        17,
        Address::from([0xC0; 20]),
        wbtc_underlying,
        user,
        dtc,
    )));
    // A cross-asset GHO debt burn riding in the same op (the parser's
    // COMBINED_BURN position-0 assignment can attach a same-user burn of a
    // different vToken). Its vToken (0x99..) != the LC's debt vToken
    // (0x72..), so it must NOT create a (user, 0x99..) group.
    let gho_burn = make_debt_burn_event(42, gho_vtoken, user, U256::from(1_000_000u64), index);
    let op = Operation {
        operation_id: 0,
        operation_type: OperationType::Liquidation,
        pool_revision: 9,
        pool_event: Some(liq),
        scaled_events: vec![gho_burn],
        transfer_events: Vec::new(),
        balance_transfer_events: Vec::new(),
        minted_to_treasury_amount: None,
        debt_to_cover: Some(dtc),
        validation_errors: Vec::new(),
    };
    let conn = db.lock();
    let discounts = HashMap::new();
    let mut substrate = fixture_seed(&conn, &[user]);
    let mut view = ProjectionView::new();
    let mut reducer = OperationReducer::new(
        fixture_market(None),
        fixture_tx(),
        &discounts,
        &mut substrate,
        &mut view,
    );
    reducer
        .build_liquidation_patterns(std::slice::from_ref(&op))
        .expect("the fixture seed holds both debt reserves");
    let liq_patterns = &reducer.liq_patterns;
    // The WBTC group exists (1 liquidation, 1 burn would be attached if it
    // matched) — but the GHO burn must NOT have created a group.
    assert_eq!(
        liq_patterns.get_pattern(user, wbtc_vtoken),
        Some(LiquidationPattern::Single),
        "the WBTC-CALL group (1 liq, 0 burns) must detect Single",
    );
    assert_eq!(
        liq_patterns.get_pattern(user, gho_vtoken),
        None,
        "a cross-asset burn with no matching LC must not create a pattern",
    );
    assert!(
        liq_patterns.get_group(user, gho_vtoken).is_none(),
        "a cross-asset burn must not create a (0-liq) group",
    );
}

// ── Bad-debt reset for a GHO debt burn in a NON-GHO liquidation ─────
// A `batchLiquidate` (N LiquidationCalls, all debtAsset=WBTC) can carry a
// user's GHO-debt vToken Burn attached to a WBTC-LC op: the parser's
// `collect_debt_movements` single-liquidation branch ("collect ALL debt burns,
// no asset filter") attaches it because the user has exactly 1
// liquidation. The GHO burn's real value is 1.28e15 (the FULL GHO debt —
// a bad-debt write-off: the contract emits DEFICIT_CREATED, on-chain
// scaledBalanceOf drops to 0).
//
// The bad-debt reset applies FIRST (balance=0) to ANY debt burn in a
// Liquidation/GhoLiquidation op when the tx carries the user's
// `DEFICIT_CREATED`.
//
// Gating the reset on `is_debt` EXCLUDES `GhoDebtBurn` (the set is
// {DebtBurn, DebtTransfer, Erc20DebtTransfer}), and an `is_gho` guard
// excludes the GHO vToken (deferring to `dispatch_gho_liquidation` — a
// path NEVER reached for a GHO burn attached to a NON-GHO LC). The GHO
// burn then falls through to `build_scaled_event_chunk_event` with
// `raw_amount` = the WBTC LiquidationCall's word0 `debtToCover` (a dust
// value, 142 wei) → `ray_div(142, gho_index)` = 126 residual, and the
// 1.28e15 GHO debt is never burned.
#[test]
fn dispatch_liquidation_resets_gho_debt_burn_on_bad_debt() {
    use degenbot_core::address_utils::address_to_checksum_string;
    use degenbot_decoders::aave_event_decoder::AAVE_DEFICIT_CREATED_TOPIC;
    use rusqlite::params;

    let db = fresh_db_with_asset();
    // Asset 1 (seeded): rewrite to WBTC underlying (0xA0) / vToken (0x72).
    let wbtc_underlying = Address::from([0xA0; 20]);
    let wbtc_vtoken = Address::from([0x72; 20]);
    // GHO asset: a NEW row (id 2) with underlying 0xA1 + vToken 0x99
    // (the GHO debt vToken whose burn we test). erc20 ids 4 (GHO
    // underlying) + 5 (GHO vToken) — fresh ids that don't collide with the
    // seeded 1/2/3.
    let gho_underlying = Address::from([0xA1; 20]);
    let gho_vtoken = Address::from([0x99; 20]);
    {
        let conn = db.lock();
        conn.execute(
            "UPDATE erc20_tokens SET address = ?1 WHERE id = 1",
            params![address_to_checksum_string(&wbtc_underlying)],
        )
        .unwrap();
        conn.execute(
            "UPDATE erc20_tokens SET address = ?1 WHERE id = 3",
            params![address_to_checksum_string(&wbtc_vtoken)],
        )
        .unwrap();
        conn.execute(
                "INSERT INTO erc20_tokens (id, chain, address) VALUES (4, 1, ?1), (5, 1, ?2), (6, 1, ?3)",
                params![
                    address_to_checksum_string(&gho_underlying),
                    address_to_checksum_string(&gho_vtoken),
                    address_to_checksum_string(&Address::from([0x77; 20])),
                ],
            )
            .unwrap();
        conn.execute(
            "INSERT INTO aave_v3_assets \
                    (id, market_id, underlying_asset_id, a_token_id, a_token_revision, \
                     v_token_id, v_token_revision, liquidity_index, liquidity_rate, \
                     borrow_index, borrow_rate) \
                 VALUES (2, 1, 4, 6, 1, 5, 1, '0', '0', '0', '0')",
            [],
        )
        .unwrap();
    }

    let user = Address::from([0x4A; 20]);
    let index = U256::from(1_122_921_836u64).saturating_mul(U256::from(1_000_000_000u64));
    // The WBTC LiquidationCall (debtAsset=WBTC underlying, user). Its
    // word0 = debtToCover = a dust value (142) — mirrors the real tx's
    // LC which liquidated a near-zero WBTC debt.
    let liq = Box::leak(Box::new(make_liquidation_call_log(
        665,
        Address::from([0xC0; 20]),
        wbtc_underlying,
        user,
        U256::from(142u64),
    )));
    // The GHO debt burn attached to this op: real value 1.28e15 (the
    // FULL GHO debt — a bad-debt write-off).
    let gho_burn_value = U256::from(1_282_800_003_371_564u64);
    let gho_burn = make_debt_burn_event(661, gho_vtoken, user, gho_burn_value, index);
    // Mutate the event_type to GhoDebtBurn (make_debt_burn_event builds
    // DebtBurn; the GHO vToken's burn is a GhoDebtBurn).
    let mut gho_burn = gho_burn;
    gho_burn.event_type = ScaledTokenEventType::GhoDebtBurn;

    let op = Operation {
        operation_id: 0,
        operation_type: OperationType::Liquidation,
        pool_revision: 9,
        pool_event: Some(liq),
        scaled_events: vec![gho_burn],
        transfer_events: Vec::new(),
        balance_transfer_events: Vec::new(),
        minted_to_treasury_amount: None,
        debt_to_cover: Some(U256::from(142u64)),
        validation_errors: Vec::new(),
    };

    // Build a GhoDiscountContext that flags `user` as bad-debt via a
    // DEFICIT_CREATED log (topic1 = user).
    let deficit_log = make_log(
        666,
        fixture_pool(),
        vec![
            AAVE_DEFICIT_CREATED_TOPIC,
            B256::left_padding_from(user.as_slice()),
        ],
        Bytes::default(),
    );
    let logs: Vec<&Log> = vec![&deficit_log];
    let discounts = HashMap::new();
    let gho_ctx = GhoDiscountContext::new(&logs, &discounts, Some(gho_vtoken), fixture_pool())
        .expect("fixture context constructs");
    assert!(
        gho_ctx.is_bad_debt(user),
        "fixture: the DEFICIT_CREATED log must flag the user as bad-debt",
    );

    let conn = db.lock();
    let mut substrate = fixture_seed(&conn, &[user]);
    let mut view = ProjectionView::new();
    let mut reducer = OperationReducer::new(
        fixture_market(Some(gho_vtoken)),
        fixture_tx(),
        &discounts,
        &mut substrate,
        &mut view,
    );
    reducer
        .dispatch_liquidation(&op, &gho_ctx)
        .expect("dispatch");

    // A DebtPositionReset must be emitted for the GHO debt position (the
    // bad-debt write-off zeroes the balance). Without the reset the GHO
    // burn emits as a wrongly-sized ScaledTokenBurn instead
    // (delta = ray_div(142, index) = 126, leaving 1.28e15).
    let reset = reducer
        .deltas()
        .iter()
        .find_map(|delta| match delta.effect() {
            DeltaEffect::DebtPositionReset { position_id, index } => Some((*position_id, *index)),
            _ => None,
        });
    let (reset_pid, reset_idx) =
        reset.expect("the GHO debt burn must trigger a DebtPositionReset on bad-debt");
    assert_eq!(
        reset_idx, index,
        "the reset must advance last_index to the burn's index"
    );
    // The reset's position_id must be the GHO vToken's debt position.
    let gho_user_id =
        FixtureDb::get_or_create_user_on_conn(&conn, 1, &address_to_checksum_string(&user), 0)
            .unwrap();
    let gho_debt_pid =
        FixtureDb::get_or_create_debt_position_on_conn(&conn, gho_user_id, 2).unwrap();
    assert_eq!(
        reset_pid, gho_debt_pid,
        "the reset must target the GHO vToken's debt position"
    );
    // And no wrongly-sized burn delta for the GHO position.
    assert!(
            !reducer.deltas().iter().any(|delta| matches!(delta.effect(), DeltaEffect::ScaledBalance { subject, .. } if subject.position == ScaledTokenPosition::Debt)),
            "the GHO bad-debt burn must NOT also emit a scaled-balance delta (would double-apply)",
        );
}

// ── bad-debt reset ↔ projection-view advancement ──────────────────────
// A `DEFICIT_CREATED` bad-debt reset emitted by `dispatch_liquidation`
// (a NON-GHO `LiquidationCall` carrying an attached GHO debt burn — the
// parser's `collect_debt_movements` single-liquidation branch) must advance
// the projection view, exactly like `dispatch_gho_liquidation`'s own
// reset does. The chunk's writes land only after `reduce_transaction`
// returns, so a later-sorted GHO operation in the same tx reads the view —
// if the reset didn't advance it, the later event computes from the
// pre-reset (balance, index) tuple: the discount accrual
// (`accrue_debt_on_action`) burns a share off the pre-reset balance the
// contract already wrote off.

/// WBTC liquidation asset + GHO vToken asset (revision 1 — the discount
/// surface is active) + a user whose GHO debt position exists in the DB,
/// mirroring `dispatch_liquidation_resets_gho_debt_burn_on_bad_debt`'s
/// fixture. Returns (db, `gho_vtoken`, user, gho debt position id).
fn bad_debt_running_state_fixture() -> (FixtureDb, Address, Address, i64) {
    use degenbot_core::address_utils::address_to_checksum_string;
    use rusqlite::params;

    let db = fresh_db_with_asset();
    let gho_underlying = Address::from([0xA1; 20]);
    let gho_vtoken = Address::from([0x99; 20]);
    let user = Address::from([0x4A; 20]);
    let gho_pid = {
        let conn = db.lock();
        conn.execute(
            "UPDATE erc20_tokens SET address = ?1 WHERE id = 1",
            params![address_to_checksum_string(&Address::from([0xA0; 20]))],
        )
        .unwrap();
        conn.execute(
            "UPDATE erc20_tokens SET address = ?1 WHERE id = 3",
            params![address_to_checksum_string(&Address::from([0x72; 20]))],
        )
        .unwrap();
        conn.execute(
                "INSERT INTO erc20_tokens (id, chain, address) VALUES (4, 1, ?1), (5, 1, ?2), (6, 1, ?3)",
                params![
                    address_to_checksum_string(&gho_underlying),
                    address_to_checksum_string(&gho_vtoken),
                    address_to_checksum_string(&Address::from([0x77; 20])),
                ],
            )
            .unwrap();
        conn.execute(
            "INSERT INTO aave_v3_assets \
                    (id, market_id, underlying_asset_id, a_token_id, a_token_revision, \
                     v_token_id, v_token_revision, liquidity_index, liquidity_rate, \
                     borrow_index, borrow_rate) \
                 VALUES (2, 1, 4, 6, 1, 5, 1, '0', '0', '0', '0')",
            [],
        )
        .unwrap();
        let user_id =
            FixtureDb::get_or_create_user_on_conn(&conn, 1, &address_to_checksum_string(&user), 0)
                .unwrap();
        FixtureDb::get_or_create_debt_position_on_conn(&conn, user_id, 2).unwrap()
    };
    (db, gho_vtoken, user, gho_pid)
}

// One tx: a WBTC `LiquidationCall` whose attached GHO debt burn is a
// bad-debt write-off (`DEFICIT_CREATED`), then a later-sorted GHO borrow
// for the same position. The reset must leave the view reading
// (0, reset_index); the borrow's discount accrual is a pure function of
// the tuple it reads — from the reset tuple the mint delta is exactly
// `ray_div(value, index)`, from the pre-reset tuple it loses
// `discount_scaled` (here 100_000 scaled wei).
#[test]
fn bad_debt_reset_in_non_gho_liquidation_syncs_running_state_for_later_gho_event() {
    use alloy::primitives::I256;
    use degenbot_decoders::aave_event_decoder::AAVE_DEFICIT_CREATED_TOPIC;

    let (db, gho_vtoken, user, gho_pid) = bad_debt_running_state_fixture();

    let ray = U256::from(1_000_000_000_000_000_000_000_000_000u128);
    let pre_reset_index = ray;
    let reset_index = U256::from(3u8) * ray / U256::from(2u8);
    let later_index = U256::from(2u8) * ray;
    let pre_reset_balance = U256::from(1_000_000u64);
    let discount_percent = U256::from(2_000u64);
    let mint_value = U256::from(1_000u64) * U256::from(10u8).pow(U256::from(18u8));

    let liq = Box::leak(Box::new(make_liquidation_call_log(
        665,
        Address::from([0xC0; 20]),
        Address::from([0xA0; 20]),
        user,
        U256::from(142u64),
    )));
    let mut gho_burn = make_debt_burn_event(
        661,
        gho_vtoken,
        user,
        U256::from(1_282_800_003_371_564u64),
        reset_index,
    );
    gho_burn.event_type = ScaledTokenEventType::GhoDebtBurn;
    let op_liq = Operation {
        operation_id: 0,
        operation_type: OperationType::Liquidation,
        pool_revision: 9,
        pool_event: Some(liq),
        scaled_events: vec![gho_burn],
        transfer_events: Vec::new(),
        balance_transfer_events: Vec::new(),
        minted_to_treasury_amount: None,
        debt_to_cover: Some(U256::from(142u64)),
        validation_errors: Vec::new(),
    };

    let mut gho_mint =
        make_debt_mint_repay_event(670, gho_vtoken, user, mint_value, U256::ZERO, later_index);
    gho_mint.event_type = ScaledTokenEventType::GhoDebtMint;
    let op_borrow = Operation {
        operation_id: 1,
        operation_type: OperationType::GhoBorrow,
        pool_revision: 9,
        pool_event: None,
        scaled_events: vec![gho_mint],
        transfer_events: Vec::new(),
        balance_transfer_events: Vec::new(),
        minted_to_treasury_amount: None,
        debt_to_cover: None,
        validation_errors: Vec::new(),
    };

    let deficit_log = make_log(
        666,
        fixture_pool(),
        vec![
            AAVE_DEFICIT_CREATED_TOPIC,
            B256::left_padding_from(user.as_slice()),
        ],
        Bytes::default(),
    );
    let logs: Vec<&Log> = vec![&deficit_log];
    let mut discounts = HashMap::new();
    discounts.insert(user, discount_percent);
    let gho_ctx = GhoDiscountContext::new(&logs, &discounts, Some(gho_vtoken), fixture_pool())
        .expect("fixture context constructs");
    assert!(
        gho_ctx.is_bad_debt(user),
        "fixture: the DEFICIT_CREATED log must flag the user as bad-debt",
    );

    let conn = db.lock();
    let mut substrate = fixture_seed(&conn, &[user]);
    // The read-side snapshot: the substrate holds the tuple as of the reset
    // event (balance before the write-off, index before the burn) because
    // the chunk's writes land only after `reduce_transaction` returns —
    // the projection view is the only state a later same-tx GHO op reads.
    substrate.record_position_write(
        ScaledTokenPosition::Debt,
        gho_pid,
        pre_reset_balance,
        Some(pre_reset_index),
    );

    let mut view = ProjectionView::new();
    let mut reducer = OperationReducer::new(
        fixture_market(Some(gho_vtoken)),
        fixture_tx(),
        &discounts,
        &mut substrate,
        &mut view,
    );
    reducer
        .dispatch_operation(&op_liq, &gho_ctx)
        .expect("liquidation dispatch");
    reducer
        .dispatch_operation(&op_borrow, &gho_ctx)
        .expect("GHO borrow dispatch");

    let (reset_pid, reset_idx) = reducer
        .deltas()
        .iter()
        .find_map(|delta| match delta.effect() {
            DeltaEffect::DebtPositionReset { position_id, index } => Some((*position_id, *index)),
            _ => None,
        })
        .expect("bad-debt GHO burn must emit a debt-position reset delta");
    assert_eq!(
        reset_pid, gho_pid,
        "the reset targets the GHO debt position"
    );
    assert_eq!(reset_idx, reset_index, "the reset advances last_index");

    let mint_delta = reducer
        .deltas()
        .iter()
        .find_map(|delta| match delta.effect() {
            DeltaEffect::ScaledBalance {
                subject,
                balance_delta,
                ..
            } if subject.position == ScaledTokenPosition::Debt
                && subject.position_id == gho_pid =>
            {
                Some(*balance_delta)
            }
            _ => None,
        })
        .expect("the later GHO borrow emits a debt scaled-balance delta");
    let expected_from_zero = I256::try_from(500_000_000_000_000_000_000u128).unwrap();
    assert_eq!(
            mint_delta, expected_from_zero,
            "the later GHO borrow must compute from the reset zero balance + reset index — a delta short of ray_div(value, index) means it read the pre-reset tuple",
        );
    assert_eq!(
        reducer
            .view()
            .position_state(PositionSubject {
                position: ScaledTokenPosition::Debt,
                position_id: gho_pid,
            })
            .expect("the view holds the advanced GHO debt state"),
        (
            U256::from(500_000_000_000_000_000_000u128),
            Some(later_index)
        ),
        "the projection view must reflect the zero-based computation",
    );
}

// The burn variant: the later-sorted GHO event is a repayment burn. From
// the reset tuple the V1 burn delta is exactly -amount_scaled (the
// discount accrual is zero against a zero balance); off the pre-reset
// tuple it burns an extra `discount_scaled` share.
#[test]
fn second_gho_event_after_bad_debt_reset_reads_zero_balance() {
    use alloy::primitives::I256;
    use degenbot_decoders::aave_event_decoder::AAVE_DEFICIT_CREATED_TOPIC;

    let (db, gho_vtoken, user, gho_pid) = bad_debt_running_state_fixture();

    let ray = U256::from(1_000_000_000_000_000_000_000_000_000u128);
    let pre_reset_index = ray;
    let reset_index = U256::from(3u8) * ray / U256::from(2u8);
    let later_index = U256::from(2u8) * ray;
    let pre_reset_balance = U256::from(1_000_000u64);
    let discount_percent = U256::from(2_000u64);
    let burn_value = U256::from(200u64) * U256::from(10u8).pow(U256::from(18u8));

    let liq = Box::leak(Box::new(make_liquidation_call_log(
        665,
        Address::from([0xC0; 20]),
        Address::from([0xA0; 20]),
        user,
        U256::from(142u64),
    )));
    let mut gho_burn = make_debt_burn_event(
        661,
        gho_vtoken,
        user,
        U256::from(1_282_800_003_371_564u64),
        reset_index,
    );
    gho_burn.event_type = ScaledTokenEventType::GhoDebtBurn;
    let op_liq = Operation {
        operation_id: 0,
        operation_type: OperationType::Liquidation,
        pool_revision: 9,
        pool_event: Some(liq),
        scaled_events: vec![gho_burn],
        transfer_events: Vec::new(),
        balance_transfer_events: Vec::new(),
        minted_to_treasury_amount: None,
        debt_to_cover: Some(U256::from(142u64)),
        validation_errors: Vec::new(),
    };

    let mut later_burn = make_debt_burn_event(670, gho_vtoken, user, burn_value, later_index);
    later_burn.event_type = ScaledTokenEventType::GhoDebtBurn;
    let op_repay = Operation {
        operation_id: 1,
        operation_type: OperationType::GhoRepay,
        pool_revision: 9,
        pool_event: None,
        scaled_events: vec![later_burn],
        transfer_events: Vec::new(),
        balance_transfer_events: Vec::new(),
        minted_to_treasury_amount: None,
        debt_to_cover: None,
        validation_errors: Vec::new(),
    };

    let deficit_log = make_log(
        666,
        fixture_pool(),
        vec![
            AAVE_DEFICIT_CREATED_TOPIC,
            B256::left_padding_from(user.as_slice()),
        ],
        Bytes::default(),
    );
    let logs: Vec<&Log> = vec![&deficit_log];
    let mut discounts = HashMap::new();
    discounts.insert(user, discount_percent);
    let gho_ctx = GhoDiscountContext::new(&logs, &discounts, Some(gho_vtoken), fixture_pool())
        .expect("fixture context constructs");
    assert!(
        gho_ctx.is_bad_debt(user),
        "fixture: the DEFICIT_CREATED log must flag the user as bad-debt",
    );

    let conn = db.lock();
    let mut substrate = fixture_seed(&conn, &[user]);
    substrate.record_position_write(
        ScaledTokenPosition::Debt,
        gho_pid,
        pre_reset_balance,
        Some(pre_reset_index),
    );

    let mut view = ProjectionView::new();
    let mut reducer = OperationReducer::new(
        fixture_market(Some(gho_vtoken)),
        fixture_tx(),
        &discounts,
        &mut substrate,
        &mut view,
    );
    reducer
        .dispatch_operation(&op_liq, &gho_ctx)
        .expect("liquidation dispatch");
    reducer
        .dispatch_operation(&op_repay, &gho_ctx)
        .expect("GHO repay dispatch");

    let burn_delta = reducer
        .deltas()
        .iter()
        .find_map(|delta| match delta.effect() {
            DeltaEffect::ScaledBalance {
                subject,
                balance_delta,
                ..
            } if subject.position == ScaledTokenPosition::Debt
                && subject.position_id == gho_pid =>
            {
                Some(*balance_delta)
            }
            _ => None,
        })
        .expect("the later GHO repay emits a debt scaled-balance delta");
    let expected_from_zero = -I256::try_from(100_000_000_000_000_000_000u128).unwrap();
    assert_eq!(
            burn_delta, expected_from_zero,
            "the second GHO event must read the reset zero balance — an extra discount share in the burn means it read the pre-reset tuple",
        );
}

// ── DebtMint in a Liquidation (interest exceeds debtToCover) ─────────
// A `LiquidationCall` whose `_burnScaled` emits BOTH a `Mint` (value =
// balanceIncrease - debtToCover, when interest > the liquidated debt) AND
// a `Burn` (value = debtToCover). The Mint is a NET BURN (the on-chain
// `scaledBalanceOf` DROPS at the Mint's block) — Aave V3 `_burnScaled`
// mints the interest-remainder token then the actual burn subtracts the
// principal scaled amount.
//
// A `DebtMint` in an op of type `Liquidation | GhoLiquidation | Repay |
// RepayWithAtokens | GhoRepay` is
// a burn sized by the Pool event's `debtToCover`/`repayAmount` (decoded
// from the Pool event word0), FLOOR-rounded for rev ≥4. The Rust
// `is_debt_repay_mint_edge` gate must include
// `Liquidation`: a `DebtMint` outside it falls to the standard-mint
// REPAY-arm, which derives the amount from `balance_increase - value`
// (= `bi - (bi - debtToCover)` = debtToCover on paper — but the on-chain
// Mint `value` field is rounded relative to debtToCover by ±1 wei).
// Floor-dividing `bi - value` (= 496_463_174) instead of `debtToCover`
// (= 496_463_175) burns 1 wei too small, leaving the DB 1 wei too high.
#[test]
fn dispatch_liquidation_treats_debt_mint_as_burn_via_debt_to_cover() {
    use rusqlite::params;
    let db = fresh_db_with_asset();
    // Asset 1: vToken rev 5 (V5 ExplicitRoundingMath — mint=CEIL, burn=FLOOR).
    let underlying = Address::from([0xA0; 20]);
    let vtoken = Address::from([0x72; 20]);
    let user = Address::from([0x4B; 20]);
    {
        let conn = db.lock();
        conn.execute(
            "UPDATE erc20_tokens SET address = ?1 WHERE id = 1",
            params![degenbot_core::address_utils::address_to_checksum_string(
                &underlying
            )],
        )
        .unwrap();
        conn.execute(
            "UPDATE erc20_tokens SET address = ?1 WHERE id = 3",
            params![degenbot_core::address_utils::address_to_checksum_string(
                &vtoken
            )],
        )
        .unwrap();
        conn.execute(
            "UPDATE aave_v3_assets SET v_token_revision = 5 WHERE id = 1",
            [],
        )
        .unwrap();
    }
    // Fixture values (USDC debt vToken rev 5): index + debtToCover chosen
    // so that floor(debtToCover / idx) = 408_261_084 (the on-chain Mint
    // effect) while floor((balance_increase - value) / idx) = 408_261_083
    // (the standard-mint REPAY-arm's under-burn by 1).
    let index = U256::from_str_radix("3ede331d09b14470cc739a4", 16).unwrap();
    let debt_to_cover = U256::from(496_463_175u64);
    let balance_increase = U256::from(666_026_406u64);
    let mint_value = balance_increase - debt_to_cover + U256::from(1u64); // rounded +1 vs bi-debtToCover
                                                                          // Mint (value < balance_increase → the interest-exceeds case).
    let mint = make_debt_mint_repay_event(661, vtoken, user, mint_value, balance_increase, index);
    let collat = Address::from([0xC0; 20]);
    let liq = Box::leak(Box::new(make_liquidation_call_log(
        665,
        collat,
        underlying,
        user,
        debt_to_cover,
    )));
    let op = Operation {
        operation_id: 0,
        operation_type: OperationType::Liquidation,
        pool_revision: 10,
        pool_event: Some(liq),
        scaled_events: vec![mint],
        transfer_events: Vec::new(),
        balance_transfer_events: Vec::new(),
        minted_to_treasury_amount: None,
        debt_to_cover: Some(debt_to_cover),
        validation_errors: Vec::new(),
    };
    let conn = db.lock();
    let discounts = HashMap::new();
    let mut substrate = fixture_seed(&conn, &[user]);
    let mut view = ProjectionView::new();
    let mut reducer = OperationReducer::new(
        fixture_market(None),
        fixture_tx(),
        &discounts,
        &mut substrate,
        &mut view,
    );
    reducer
        .dispatch_liquidation(
            &op,
            &GhoDiscountContext::new(&[], &discounts, None, fixture_pool())
                .expect("fixture context constructs"),
        )
        .expect("dispatch");
    // The Mint must be dispatched as a BURN sized by debtToCover (= raw_amount
    // = the LiquidationCall word0 = 496_463_175), floor-divided → 408_261_084.
    // NOT the standard-mint path which would floor-divide (balance_increase -
    // value) = 496_463_174 → 408_261_083 (1 too small → DB +1 too high).
    let debt_burn = reducer
        .deltas()
        .iter()
        .find_map(|delta| match delta.effect() {
            DeltaEffect::ScaledBalance {
                subject,
                balance_delta,
                ..
            } if subject.position == ScaledTokenPosition::Debt => Some(*balance_delta),
            _ => None,
        });
    let burn_delta = debt_burn.expect(
            "the liquidation DebtMint (value < balance_increase) must reduce to a debt burn sized by debtToCover",
        );
    // The burn delta must be -floor(debtToCover/idx) = -408_261_084,
    // NOT the standard-mint -floor((bi-value)/idx) = -408_261_083.
    assert!(
        burn_delta.is_negative(),
        "the Mint-as-burn delta must be negative"
    );
    let burn_magnitude = U256::try_from(-burn_delta).unwrap();
    assert_eq!(
            burn_magnitude,
            U256::from(408_261_084u64),
            "the burn magnitude must be floor(debtToCover/idx) = 408_261_084, NOT the standard-mint floor((bi-value)/idx) = 408_261_083",
        );
    // And it must NOT reduce to a positive (borrow-mint) movement.
    assert!(
            !reducer.deltas().iter().any(|delta| matches!(delta.effect(), DeltaEffect::ScaledBalance { subject, balance_delta, .. } if subject.position == ScaledTokenPosition::Debt && !balance_delta.is_negative())),
            "the liquidation DebtMint must NOT be dispatched as a borrow-mint",
        );
}

// ── The aToken interest-exceeds edge (Mint dispatched as a Burn) ───────

/// A `Withdraw` whose aToken `Mint` carries `amount < balance_increase` is
/// a net burn, sized by the enriched Pool word (the `withdrawAmount`)
/// through the collateral-burn `TokenMath` row — never by a
/// `value + balance_increase` recompute, which the fixture makes differ by
/// several orders of magnitude. The delta is the same whether the enriched
/// amount arrives through the event datum (as this dispatch hands it over)
/// or through the `scaled_delta` override.
#[test]
fn dispatch_withdraw_interest_exceeds_edge_sizes_the_burn_from_the_pool_word() {
    use alloy::primitives::I256;
    use degenbot_core::address_utils::address_to_checksum_string;
    use degenbot_decoders::aave_event_decoder::{AAVE_MINT_TOPIC, AAVE_WITHDRAW_TOPIC};
    use rusqlite::params;

    let db = fresh_db_with_asset();
    let a_token = Address::from([0x98; 20]);
    {
        let conn = db.lock();
        conn.execute(
            "UPDATE erc20_tokens SET address = ?1 WHERE id = 2",
            params![address_to_checksum_string(&a_token)],
        )
        .unwrap();
        // Rev 4: the collateral-burn TokenMath row divides CEIL.
        conn.execute(
            "UPDATE aave_v3_assets SET a_token_revision = 4 WHERE id = 1",
            [],
        )
        .unwrap();
    }

    let user = Address::from([0x53; 20]);
    let index = U256::from(1_113_456_789_000_000_000_000_000_000u128);
    let withdraw_amount = U256::from(1_000_000u64);
    let value = U256::from(100u64);
    let balance_increase = U256::from(5_000_000u64);

    // The Pool's `Withdraw` log: data word 0 = the withdrawn amount (the
    // enricher's `raw_amount` for a Withdraw op).
    let pool_event = Box::leak(Box::new(make_log(
        10,
        Address::from([0x99; 20]),
        vec![
            AAVE_WITHDRAW_TOPIC,
            B256::left_padding_from(Address::ZERO.as_slice()),
            B256::left_padding_from(user.as_slice()),
        ],
        Bytes::from({
            let mut d = vec![0u8; 64];
            withdraw_amount
                .to_be_bytes::<32>()
                .iter()
                .enumerate()
                .for_each(|(i, b)| d[i] = *b);
            d
        }),
    )));

    // The aToken `Mint` whose interest exceeds the withdrawn amount.
    let mint_log = Box::leak(Box::new(make_log(
        11,
        a_token,
        vec![
            AAVE_MINT_TOPIC,
            B256::left_padding_from(user.as_slice()),
            B256::left_padding_from(user.as_slice()),
        ],
        Bytes::default(),
    )));
    let mint_ev = ScaledTokenEvent {
        log: mint_log,
        decoded: crate::operations::ScaledTokenEventData::Mint {
            caller: user,
            on_behalf_of: user,
            value,
            balance_increase,
            index,
        },
        event_type: ScaledTokenEventType::CollateralMint,
        token_address: a_token,
        user_address: user,
        caller_address: Some(user),
        from_address: None,
        target_address: None,
        amount: value,
        balance_increase: Some(balance_increase),
        index: Some(index),
        log_index: 11,
    };

    let op = Operation {
        operation_id: 0,
        operation_type: OperationType::Withdraw,
        pool_revision: 9,
        pool_event: Some(pool_event),
        scaled_events: vec![mint_ev],
        transfer_events: Vec::new(),
        balance_transfer_events: Vec::new(),
        minted_to_treasury_amount: None,
        debt_to_cover: None,
        validation_errors: Vec::new(),
    };

    let enriched = crate::ray_div_ceil(withdraw_amount, index).unwrap();
    let recompute = crate::ray_div(
        value + balance_increase,
        index,
        Some(crate::RayRounding::Ceil),
    )
    .unwrap();
    assert_ne!(
        enriched, recompute,
        "fixture: the Pool word and the value + balance_increase recompute disagree"
    );
    let expected = -I256::try_from(enriched).unwrap();

    let conn = db.lock();
    let discounts = HashMap::new();
    let mut substrate = fixture_seed(&conn, &[user]);
    let mut view = ProjectionView::new();
    let mut reducer = OperationReducer::new(
        fixture_market(None),
        fixture_tx(),
        &discounts,
        &mut substrate,
        &mut view,
    );
    reducer.dispatch_standard(&op).expect("dispatch");
    assert_eq!(
        reducer.deltas().len(),
        1,
        "the single Mint must emit one delta"
    );
    match reducer.deltas()[0].effect() {
        DeltaEffect::ScaledBalance {
            balance_delta,
            index: new_index,
            ..
        } => {
            assert_eq!(
                *balance_delta, expected,
                "the burn is sized by the enriched Pool word, not the recompute"
            );
            assert_eq!(*new_index, index);
        }
        other => panic!("expected a scaled-balance delta, got {other:?}"),
    }

    // The override route is the same precedence.
    let event_data = ScaledTokenEventData {
        value,
        balance_increase,
        index,
        scaled_amount: Some(enriched),
    };
    assert_eq!(
        ScaledTokenProcessor::collateral()
            .process_collateral_burn(&event_data, Some(enriched))
            .unwrap()
            .balance_delta,
        expected,
        "the scaled_delta route and the event datum compute the identical delta"
    );
}

/// A liquidation whose debt reserve the seed does not hold refuses the
/// transaction: silently skipping the aggregation would dispatch N
/// liquidations where the chain emitted one aggregated burn (ADR-105 D4).
#[test]
fn build_liquidation_patterns_propagates_a_seed_hole() {
    let db = fresh_db_with_asset();
    let conn = db.lock();
    let unknown_reserve = Address::from([0xD5; 20]);
    let user = Address::from([0x4A; 20]);
    let call = Box::leak(Box::new(make_liquidation_call_log(
        17,
        Address::from([0xC0; 20]),
        unknown_reserve,
        user,
        U256::from(1_000u64),
    )));
    let operations = vec![Operation {
        operation_id: 0,
        operation_type: OperationType::Liquidation,
        pool_revision: 9,
        pool_event: Some(call),
        scaled_events: Vec::new(),
        transfer_events: Vec::new(),
        balance_transfer_events: Vec::new(),
        minted_to_treasury_amount: None,
        debt_to_cover: Some(U256::from(1_000u64)),
        validation_errors: Vec::new(),
    }];
    let mut substrate = crate::updater::run::seed::ChunkSeed::load(&*conn, 1, 1, &[], &[])
        .expect("the fixture market's families load")
        .into_substrate();
    let discounts = HashMap::new();
    let mut view = ProjectionView::new();
    let mut reducer = OperationReducer::new(
        fixture_market(None),
        fixture_tx(),
        &discounts,
        &mut substrate,
        &mut view,
    );
    let err = reducer
        .build_liquidation_patterns(&operations)
        .expect_err("the seed holds no asset row for this debt reserve");
    assert!(
        matches!(err, ProcessTxError::IncompleteSeed(_)),
        "the refusal keeps its typed variant: {err:?}"
    );
}

/// A liquidation op whose debt reserve resolves to no row refuses loudly: a
/// skipped leg would leave `CombinedBurn` detection blind to a real liquidation.
#[test]
fn build_liquidation_patterns_refuses_a_missing_underlying_row() {
    let db = fresh_db_with_asset();
    let conn = db.lock();
    let unknown_reserve = Address::from([0xD5; 20]);
    let user = Address::from([0x4A; 20]);
    let call = Box::leak(Box::new(make_liquidation_call_log(
        17,
        Address::from([0xC0; 20]),
        unknown_reserve,
        user,
        U256::from(1_000u64),
    )));
    let operations = vec![Operation {
        operation_id: 0,
        operation_type: OperationType::Liquidation,
        pool_revision: 9,
        pool_event: Some(call),
        scaled_events: Vec::new(),
        transfer_events: Vec::new(),
        balance_transfer_events: Vec::new(),
        minted_to_treasury_amount: None,
        debt_to_cover: Some(U256::from(1_000u64)),
        validation_errors: Vec::new(),
    }];
    let mut substrate = fixture_seed(&conn, &[]);
    let discounts = HashMap::new();
    let mut view = ProjectionView::new();
    let mut reducer = OperationReducer::new(
        fixture_market(None),
        fixture_tx(),
        &discounts,
        &mut substrate,
        &mut view,
    );
    let err = reducer
        .build_liquidation_patterns(&operations)
        .expect_err("a liquidation with no resolvable debt asset must refuse");
    assert!(
        matches!(err, ProcessTxError::IncompleteSeed(_)),
        "the refusal names the missing asset row through the seed refusal: {err:?}"
    );
}

/// A liquidation op whose anchor is missing its indexed topics refuses rather
/// than skipping the aggregation.
#[test]
fn build_liquidation_patterns_refuses_a_truncated_liquidation_topic_list() {
    let db = fresh_db_with_asset();
    let conn = db.lock();
    let malformed = Box::leak(Box::new(make_log(
        17,
        Address::from([0x99; 20]),
        vec![degenbot_decoders::aave_event_decoder::AAVE_LIQUIDATION_CALL_TOPIC],
        Bytes::default(),
    )));
    let operations = vec![Operation {
        operation_id: 0,
        operation_type: OperationType::Liquidation,
        pool_revision: 9,
        pool_event: Some(malformed),
        scaled_events: Vec::new(),
        transfer_events: Vec::new(),
        balance_transfer_events: Vec::new(),
        minted_to_treasury_amount: None,
        debt_to_cover: Some(U256::from(1_000u64)),
        validation_errors: Vec::new(),
    }];
    let mut substrate = fixture_seed(&conn, &[]);
    let discounts = HashMap::new();
    let mut view = ProjectionView::new();
    let mut reducer = OperationReducer::new(
        fixture_market(None),
        fixture_tx(),
        &discounts,
        &mut substrate,
        &mut view,
    );
    let err = reducer
        .build_liquidation_patterns(&operations)
        .expect_err("a malformed liquidation anchor must refuse");
    assert!(
        matches!(err, ProcessTxError::InvalidOperation(_)),
        "the refusal is a typed invalid operation: {err:?}"
    );
}

/// A liquidation whose asset row carries an unparseable vToken address refuses
/// instead of dropping the leg.
#[test]
fn build_liquidation_patterns_refuses_an_unparseable_v_token_address() {
    use degenbot_core::address_utils::address_to_checksum_string;
    use rusqlite::params;

    let db = fresh_db_with_asset();
    let underlying = Address::from([0xA0; 20]);
    let user = Address::from([0x4A; 20]);
    {
        let conn = db.lock();
        conn.execute(
            "UPDATE erc20_tokens SET address = ?1 WHERE id = 1",
            params![address_to_checksum_string(&underlying)],
        )
        .unwrap();
        conn.execute(
            "UPDATE erc20_tokens SET address = 'not-an-address' WHERE id = 3",
            [],
        )
        .unwrap();
    }
    let call = Box::leak(Box::new(make_liquidation_call_log(
        17,
        Address::from([0xC0; 20]),
        underlying,
        user,
        U256::from(1_000u64),
    )));
    let operations = vec![Operation {
        operation_id: 0,
        operation_type: OperationType::Liquidation,
        pool_revision: 9,
        pool_event: Some(call),
        scaled_events: Vec::new(),
        transfer_events: Vec::new(),
        balance_transfer_events: Vec::new(),
        minted_to_treasury_amount: None,
        debt_to_cover: Some(U256::from(1_000u64)),
        validation_errors: Vec::new(),
    }];
    let conn = db.lock();
    let mut substrate = fixture_seed(&conn, &[]);
    let discounts = HashMap::new();
    let mut view = ProjectionView::new();
    let mut reducer = OperationReducer::new(
        fixture_market(None),
        fixture_tx(),
        &discounts,
        &mut substrate,
        &mut view,
    );
    let err = reducer
        .build_liquidation_patterns(&operations)
        .expect_err("an unparseable vToken address must refuse");
    assert!(
        matches!(
            err,
            ProcessTxError::Substrate(degenbot_db::DbError::Decode(_))
        ),
        "the refusal names the bad vToken address: {err:?}"
    );
}

// ── reduce_transaction: the transaction-level interleave ─────────────

/// One market whose Pool, reserve, user, and collateral position both the
/// parse and the reduction read, plus the logs its transactions carry. The
/// addresses are real, parseable addresses: the parse classifies every log by
/// its emitter, so the legacy dispatch fixtures' text rows cannot serve a
/// transaction-level test.
struct ReduceTxFixture {
    db: FixtureDb,
    pool: Address,
    underlying: Address,
    a_token: Address,
    user: Address,
    gho_underlying: Option<Address>,
    gho_vtoken: Option<Address>,
}

fn fixture_index() -> U256 {
    U256::from(10u8).pow(U256::from(27u8))
}

impl ReduceTxFixture {
    fn new() -> Self {
        Self::seeded(false)
    }

    /// The same market with a GHO reserve (vToken revision 1, so the
    /// discount surface is active) and the user's GHO debt at the
    /// pre-write-off tuple — the bad-debt fixture.
    fn new_with_gho_debt() -> Self {
        Self::seeded(true)
    }

    fn seeded(with_gho: bool) -> Self {
        use degenbot_core::address_utils::address_to_checksum_string;
        use rusqlite::params;
        let (db, _state) = FixtureDb::open_in_memory_for_writes().unwrap();
        let pool = Address::repeat_byte(0x11);
        let underlying = Address::repeat_byte(0x21);
        let a_token = Address::repeat_byte(0x22);
        let v_token = Address::repeat_byte(0x23);
        let user = Address::repeat_byte(0x31);
        let gho_underlying = Address::repeat_byte(0x41);
        let gho_vtoken = Address::repeat_byte(0x42);
        let index = fixture_index();
        {
            let conn = db.lock();
            conn.execute(
                "INSERT INTO aave_v3_markets (id, chain_id, name, active, last_update_block) \
                     VALUES (1, 1, 'mainnet', 1, NULL)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO aave_v3_contracts (market_id, name, address, revision) \
                     VALUES (1, 'POOL', ?1, 9)",
                params![address_to_checksum_string(&pool)],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO erc20_tokens (id, chain, address) \
                     VALUES (1, 1, ?1), (2, 1, ?2), (3, 1, ?3)",
                params![
                    address_to_checksum_string(&underlying),
                    address_to_checksum_string(&a_token),
                    address_to_checksum_string(&v_token),
                ],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO aave_v3_assets \
                        (id, market_id, underlying_asset_id, a_token_id, a_token_revision, \
                         v_token_id, v_token_revision, liquidity_index, liquidity_rate, \
                         borrow_index, borrow_rate) \
                     VALUES (1, 1, 1, 2, 1, 3, 1, ?1, '0', ?1, '0')",
                params![index.to_string()],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO aave_v3_users \
                        (id, market_id, address, e_mode, gho_discount, stk_aave_balance, \
                         isolation_mode_collateral_asset_id, isolation_mode_debt) \
                     VALUES (1, 1, ?1, 0, 0, NULL, NULL, '0')",
                params![address_to_checksum_string(&user)],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO aave_v3_collateral_positions \
                        (id, user_id, asset_id, balance, last_index) VALUES (1, 1, 1, ?1, ?2)",
                params!["1000000".to_string(), index.to_string()],
            )
            .unwrap();
            if with_gho {
                conn.execute(
                    "INSERT INTO erc20_tokens (id, chain, address) \
                         VALUES (4, 1, ?1), (5, 1, ?2), (6, 1, ?3)",
                    params![
                        address_to_checksum_string(&gho_underlying),
                        address_to_checksum_string(&gho_vtoken),
                        address_to_checksum_string(&Address::repeat_byte(0x43)),
                    ],
                )
                .unwrap();
                conn.execute(
                    "INSERT INTO aave_v3_assets \
                            (id, market_id, underlying_asset_id, a_token_id, a_token_revision, \
                             v_token_id, v_token_revision, liquidity_index, liquidity_rate, \
                             borrow_index, borrow_rate) \
                         VALUES (2, 1, 4, 6, 1, 5, 1, ?1, '0', ?1, '0')",
                    params![index.to_string()],
                )
                .unwrap();
                conn.execute(
                    "INSERT INTO aave_v3_debt_positions \
                            (id, user_id, asset_id, balance, last_index) VALUES (1, 1, 2, ?1, ?2)",
                    params!["1000000".to_string(), index.to_string()],
                )
                .unwrap();
            }
        }
        Self {
            db,
            pool,
            underlying,
            a_token,
            user,
            gho_underlying: with_gho.then_some(gho_underlying),
            gho_vtoken: with_gho.then_some(gho_vtoken),
        }
    }

    fn identity(&self) -> MarketIdentity {
        MarketIdentity {
            market_id: 1,
            chain_id: 1,
            pool_address: self.pool,
            gho_token_address: self.gho_underlying,
            gho_vtoken_address: self.gho_vtoken,
        }
    }

    /// A log placed in `tx`: its block, block hash, transaction hash, and
    /// transaction index are the ones `tx` names, which is what a complete
    /// receipt requires of every log.
    fn log(tx: TxRef, idx: u64, emitter: Address, topics: Vec<B256>, words: &[U256]) -> Log {
        let mut data = Vec::with_capacity(32 * words.len());
        for word in words {
            data.extend_from_slice(&word.to_be_bytes::<32>());
        }
        Log {
            inner: AlloyLog::new_unchecked(emitter, topics, Bytes::from(data)),
            block_hash: Some(tx.anchor().hash()),
            block_number: Some(tx.anchor().number()),
            block_timestamp: None,
            transaction_hash: Some(tx.hash()),
            transaction_index: Some(tx.index()),
            log_index: Some(idx),
            removed: false,
        }
    }

    /// The Pool's `Supply(reserve, user, onBehalfOf, amount, referralCode)`
    /// event at `pool_log` and the aToken `Mint` it enriched at `mint_log`.
    fn supply_logs(&self, pool_log: u64, mint_log: u64, amount: U256) -> Vec<Log> {
        let index = fixture_index();
        vec![
            Self::log(
                fixture_tx(),
                pool_log - 1,
                self.a_token,
                vec![
                    degenbot_decoders::aave_event_decoder::ERC20_TRANSFER_TOPIC,
                    B256::ZERO,
                    topic_of(self.user),
                ],
                &[amount],
            ),
            Self::log(
                fixture_tx(),
                pool_log,
                self.pool,
                vec![
                    AAVE_SUPPLY_TOPIC,
                    topic_of(self.underlying),
                    topic_of(self.user),
                    B256::ZERO,
                ],
                &[U256::from_be_slice(self.user.as_slice()), amount],
            ),
            Self::log(
                fixture_tx(),
                mint_log,
                self.a_token,
                vec![AAVE_MINT_TOPIC, topic_of(self.user), topic_of(self.user)],
                &[amount, U256::ZERO, index],
            ),
        ]
    }

    /// The receipt-only evidence a transaction's parse reads.
    fn evidence(tx: TxRef, logs: Vec<Log>) -> TransactionEvidence {
        use degenbot_rpc::tx_evidence::ReceiptTransaction;
        let receipt =
            ReceiptTransaction::new(tx, logs).expect("the fixture logs are one complete receipt");
        let owned: Vec<Log> = receipt.logs().to_vec();
        let filtered: Vec<&Log> = owned.iter().collect();
        crate::updater::evidence::bind_transaction_evidence(&filtered, receipt, None)
            .expect("a receipt-only transaction binds")
    }
}

/// A configuration delta at `log_index`, reduced against the view's current
/// generations.
fn configuration_delta(
    view: &ProjectionView,
    effect: ConfigurationEffect,
    log_index: u64,
) -> CanonicalDelta {
    let source = LogRef::new(fixture_tx(), log_index);
    let generation = effect
        .generation(1, source)
        .expect("the fixture effect carries a representable revision");
    reduce_configuration(view, effect, source, generation)
        .expect("a configuration effect reduces against the view's generations")
}

fn pool_revision_delta(view: &ProjectionView, at: u64) -> CanonicalDelta {
    configuration_delta(
        view,
        ConfigurationEffect::ContractRevisionUpdated {
            market_id: 1,
            contract_name: "POOL".to_string(),
            new_revision: 10,
        },
        at,
    )
}

/// The view seeded from the fixture's committed rows, exactly as a chunk's
/// resolution seeds it.
fn fixture_view(substrate: &ChunkSubstrate) -> ProjectionView {
    let mut view = ProjectionView::new();
    substrate.observe_seed_generations(&mut view, 1, 1);
    view
}

/// A configuration effect positioned ahead of an operation advances the view
/// BEFORE it: the operations that follow the effect reduce against the state
/// it established, and the effect's own position is behind them, never ahead.
#[test]
fn a_configuration_delta_ahead_of_the_operation_advances_the_view_before_it() {
    let fixture = ReduceTxFixture::new();
    let conn = fixture.db.lock();
    let mut substrate =
        crate::updater::run::seed::ChunkSeed::for_tests_users(&conn, 1, 1, &[fixture.user])
            .into_substrate();
    let mut view = fixture_view(&substrate);
    let configuration = vec![pool_revision_delta(&view, 3)];
    let evidence = ReduceTxFixture::evidence(
        fixture_tx(),
        fixture.supply_logs(7, 8, U256::from(1_000u64)),
    );
    let discounts = HashMap::new();

    let deltas = OperationReducer::new(
        fixture.identity(),
        fixture_tx(),
        &discounts,
        &mut substrate,
        &mut view,
    )
    .reduce_transaction(&evidence, &configuration)
    .expect("the supply reduces against the configuration the view already read");

    let deltas = deltas.deltas;
    assert_eq!(deltas.len(), 1, "one operation, one delta: {deltas:?}");
    assert_eq!(
        deltas[0].source().index(),
        8,
        "the delta sits at the Mint the operation was enriched from"
    );
    assert_eq!(
        view.generation(GenerationEntity::Contract {
            market_id: 1,
            role: ContractRole::Pool,
        }),
        Some(GenerationRef::activated_at(
            GenerationEntity::Contract {
                market_id: 1,
                role: ContractRole::Pool,
            },
            Some(10),
            LogRef::new(fixture_tx(), 3),
        )),
        "the view advanced by the configuration delta at its own position"
    );
    assert_eq!(
        view.cursor(),
        Some(LogRef::new(fixture_tx(), 8)),
        "the operation's delta is the last position the view read"
    );
}

/// A configuration effect positioned behind an operation is NOT advanced
/// before it: an early advance would leave the operation's delta behind the
/// view's cursor and refuse as not-forward.
#[test]
fn a_configuration_delta_behind_the_operation_is_not_advanced_before_it() {
    let fixture = ReduceTxFixture::new();
    let conn = fixture.db.lock();
    let mut substrate =
        crate::updater::run::seed::ChunkSeed::for_tests_users(&conn, 1, 1, &[fixture.user])
            .into_substrate();
    let mut view = fixture_view(&substrate);
    let configuration = vec![pool_revision_delta(&view, 9)];
    let evidence = ReduceTxFixture::evidence(
        fixture_tx(),
        fixture.supply_logs(7, 8, U256::from(1_000u64)),
    );
    let discounts = HashMap::new();

    let deltas = OperationReducer::new(
        fixture.identity(),
        fixture_tx(),
        &discounts,
        &mut substrate,
        &mut view,
    )
    .reduce_transaction(&evidence, &configuration)
    .expect("the operation reduces before the configuration that follows it");

    let deltas = deltas.deltas;
    assert_eq!(deltas.len(), 1, "one operation, one delta: {deltas:?}");
    assert_eq!(
        deltas[0].source().index(),
        8,
        "the operation keeps its own position: the configuration did not move the view ahead of it"
    );
    assert_eq!(
            view.cursor(),
            Some(LogRef::new(fixture_tx(), 9)),
            "the trailing configuration delta advances the view once the operations before it are reduced"
        );
}

/// An operation whose reduction names a generation the view no longer reads
/// is refused: a same-transaction token replacement the operation precedes
/// cannot be read under the revision it replaced (ADR-105 D6).
#[test]
fn an_operation_under_a_generation_the_view_no_longer_reads_is_refused() {
    let fixture = ReduceTxFixture::new();
    let conn = fixture.db.lock();
    let mut substrate =
        crate::updater::run::seed::ChunkSeed::for_tests_users(&conn, 1, 1, &[fixture.user])
            .into_substrate();
    let mut view = fixture_view(&substrate);
    let entity = GenerationEntity::ScaledToken {
        asset_id: 1,
        position: ScaledTokenPosition::Collateral,
    };
    let configuration = vec![CanonicalDelta::new(
        LogRef::new(fixture_tx(), 5),
        Some(GenerationRef::activated_at(
            entity,
            Some(2),
            LogRef::new(fixture_tx(), 3),
        )),
        DeltaEffect::Configuration(ConfigurationEffect::CollateralConfigurationChanged {
            asset_id: 1,
            config_bitmap: U256::from(8_000u64),
        }),
    )];
    let evidence = ReduceTxFixture::evidence(
        fixture_tx(),
        fixture.supply_logs(7, 8, U256::from(1_000u64)),
    );
    let discounts = HashMap::new();

    let error = OperationReducer::new(
        fixture.identity(),
        fixture_tx(),
        &discounts,
        &mut substrate,
        &mut view,
    )
    .reduce_transaction(&evidence, &configuration)
    .expect_err("the configuration delta names a generation activated at another position");

    match error {
        ProcessTxError::Projection(ProjectionError::StaleGeneration { entity, .. }) => {
            assert_eq!(
                entity,
                GenerationEntity::ScaledToken {
                    asset_id: 1,
                    position: ScaledTokenPosition::Collateral,
                },
                "the refusal names the token generation the operation read"
            );
        }
        other => panic!("expected a stale-generation refusal, got {other:?}"),
    }
}

/// A same-block replacement activates a generation before the operation;
/// an operation resolved under the replaced revision must be refused. The
/// emit path reads the view's committed/seed observation and may never
/// install the caller's own generation, which would let the stale delta pass
/// (ADR-105 D6).
#[test]
fn a_same_block_replacement_refuses_an_operation_under_the_replaced_generation() {
    let fixture = ReduceTxFixture::new();
    let conn = fixture.db.lock();
    let mut substrate =
        crate::updater::run::seed::ChunkSeed::for_tests_users(&conn, 1, 1, &[fixture.user])
            .into_substrate();
    let mut view = fixture_view(&substrate);
    let entity = GenerationEntity::ScaledToken {
        asset_id: 1,
        position: ScaledTokenPosition::Collateral,
    };
    let replacement_at = LogRef::new(fixture_tx(), 3);
    let configuration = vec![CanonicalDelta::new(
        replacement_at,
        Some(GenerationRef::activated_at(entity, Some(2), replacement_at)),
        DeltaEffect::Configuration(ConfigurationEffect::Upgraded {
            asset_id: 1,
            market_id: 1,
            is_a_token: true,
            new_revision: 2,
            deprecated_gho_token_id: None,
        }),
    )];
    let evidence = ReduceTxFixture::evidence(
        fixture_tx(),
        fixture.supply_logs(7, 8, U256::from(1_000u64)),
    );
    let discounts = HashMap::new();

    let error = OperationReducer::new(
        fixture.identity(),
        fixture_tx(),
        &discounts,
        &mut substrate,
        &mut view,
    )
    .reduce_transaction(&evidence, &configuration)
    .expect_err("an operation under the replaced generation must be refused");

    match error {
        ProcessTxError::Projection(ProjectionError::StaleGeneration {
            entity: refused, ..
        }) => assert_eq!(
            refused, entity,
            "the refusal names the token generation the operation read"
        ),
        other => panic!("expected a stale-generation refusal, got {other:?}"),
    }
}

/// An operation after the same-block replacement reduces under the generation
/// the replacement activated, not a freshly self-attested seed generation: the
/// delta carries the observation the view installed from the activation.
#[test]
fn an_operation_after_a_same_block_replacement_carries_the_activated_generation() {
    let fixture = ReduceTxFixture::new();
    let conn = fixture.db.lock();
    let mut substrate =
        crate::updater::run::seed::ChunkSeed::for_tests_users(&conn, 1, 1, &[fixture.user])
            .into_substrate();
    let mut view = fixture_view(&substrate);
    let entity = GenerationEntity::ScaledToken {
        asset_id: 1,
        position: ScaledTokenPosition::Collateral,
    };
    let replacement_at = LogRef::new(fixture_tx(), 3);
    let activated = GenerationRef::activated_at(entity, Some(2), replacement_at);
    let effect = ConfigurationEffect::Upgraded {
        asset_id: 1,
        market_id: 1,
        is_a_token: true,
        new_revision: 2,
        deprecated_gho_token_id: None,
    };
    effect
        .project(&mut substrate)
        .expect("the replacement projects its revision onto the chunk substrate");
    let configuration = vec![CanonicalDelta::new(
        replacement_at,
        Some(activated),
        DeltaEffect::Configuration(effect),
    )];
    let evidence = ReduceTxFixture::evidence(
        fixture_tx(),
        fixture.supply_logs(7, 8, U256::from(1_000u64)),
    );
    let discounts = HashMap::new();

    let deltas = OperationReducer::new(
        fixture.identity(),
        fixture_tx(),
        &discounts,
        &mut substrate,
        &mut view,
    )
    .reduce_transaction(&evidence, &configuration)
    .expect("the upgraded operation reduces under the activated generation")
    .deltas;

    assert_eq!(deltas.len(), 1, "one operation, one delta: {deltas:?}");
    assert_eq!(
        deltas[0].generation(),
        Some(activated),
        "the delta carries the generation the replacement activated"
    );
    assert_eq!(
        view.generation(entity),
        Some(activated),
        "the view still reads the activated generation after the operation"
    );
}

/// A position the chunk's seed does not hold is refused, never zero-defaulted
/// (ADR-105 D11): a transaction cannot invent the preceding state it moves.
#[test]
fn a_position_the_seed_does_not_hold_refuses_the_transaction() {
    let fixture = ReduceTxFixture::new();
    let conn = fixture.db.lock();
    conn.execute("DELETE FROM aave_v3_collateral_positions", [])
        .unwrap();
    let mut substrate =
        crate::updater::run::seed::ChunkSeed::for_tests_users(&conn, 1, 1, &[]).into_substrate();
    let mut view = fixture_view(&substrate);
    let evidence = ReduceTxFixture::evidence(
        fixture_tx(),
        fixture.supply_logs(7, 8, U256::from(1_000u64)),
    );
    let discounts = HashMap::new();

    let error = OperationReducer::new(
        fixture.identity(),
        fixture_tx(),
        &discounts,
        &mut substrate,
        &mut view,
    )
    .reduce_transaction(&evidence, &[])
    .expect_err("the seed holds no state for the user's collateral position");

    assert!(
        matches!(error, ProcessTxError::IncompleteSeed(_)),
        "the unresolved position keeps its typed refusal: {error:?}"
    );
}

/// A receipt the ownership ledger refuses is a typed parse refusal at the
/// transaction boundary, never a silently skipped log (ADR-105 D5).
#[test]
fn a_receipt_the_ownership_ledger_refuses_is_a_typed_refusal() {
    let fixture = ReduceTxFixture::new();
    let conn = fixture.db.lock();
    let mut substrate =
        crate::updater::run::seed::ChunkSeed::for_tests_users(&conn, 1, 1, &[fixture.user])
            .into_substrate();
    let mut view = fixture_view(&substrate);
    let unknown = ReduceTxFixture::log(
        fixture_tx(),
        4,
        fixture.pool,
        vec![B256::repeat_byte(0xFE)],
        &[U256::ZERO],
    );
    let mut logs = fixture.supply_logs(7, 8, U256::from(1_000u64));
    logs.insert(0, unknown);
    let evidence = ReduceTxFixture::evidence(fixture_tx(), logs);
    let discounts = HashMap::new();

    let error = OperationReducer::new(
        fixture.identity(),
        fixture_tx(),
        &discounts,
        &mut substrate,
        &mut view,
    )
    .reduce_transaction(&evidence, &[])
    .expect_err("the Pool emitted a topic the decoder cannot name");

    assert!(
        matches!(
            error,
            ProcessTxError::Parse(crate::operations_parser::ParseError::Ownership(
                crate::operations_parser::ownership::OwnershipRefusal::UnrecognizedLog { .. }
            ))
        ),
        "the ownership refusal keeps its typed variant: {error:?}"
    );
}

/// The bad-debt write-off advances the chunk's view before the later GHO
/// operation reads it: the following transaction of the same chunk reduces
/// its GHO borrow against the zeroed balance + the reset index, never the
/// pre-write-off tuple the chain already burned.
#[test]
fn a_bad_debt_write_off_advances_the_view_before_a_later_gho_operation() {
    use degenbot_decoders::aave_event_decoder::{
        AAVE_BORROW_TOPIC, AAVE_BURN_TOPIC, AAVE_DEFICIT_CREATED_TOPIC,
        AAVE_LIQUIDATION_CALL_TOPIC, AAVE_MINT_TOPIC,
    };
    use degenbot_rpc::tx_evidence::{ReceiptTransaction, TracedTransaction};

    let fixture = ReduceTxFixture::new_with_gho_debt();
    let gho_underlying = fixture.gho_underlying.unwrap();
    let gho_vtoken = fixture.gho_vtoken.unwrap();
    let liquidator = Address::repeat_byte(0x51);
    let ray = fixture_index();
    let reset_index = U256::from(3u8) * ray / U256::from(2u8);
    let later_index = U256::from(2u8) * ray;
    let borrow_amount = U256::from(1_000u64) * U256::from(10u8).pow(U256::from(18u8));
    let collateral_seized = U256::from(500_000u64);
    let debt_to_cover = U256::from(142u64);

    let liquidation_tx = fixture_tx();
    let borrow_tx = degenbot_core::canonical_head::TxRef::new(
        *liquidation_tx.anchor(),
        B256::repeat_byte(0x44),
        1,
    )
    .expect("the second fixture transaction names its hash");

    let collateral_burn = ReduceTxFixture::log(
        liquidation_tx,
        0,
        fixture.a_token,
        vec![AAVE_BURN_TOPIC, topic_of(fixture.user), B256::ZERO],
        &[collateral_seized, U256::ZERO, ray],
    );
    let gho_burn = ReduceTxFixture::log(
        liquidation_tx,
        1,
        gho_vtoken,
        vec![AAVE_BURN_TOPIC, topic_of(fixture.user), B256::ZERO],
        &[
            U256::from(1_282_800_003_371_564u64),
            U256::ZERO,
            reset_index,
        ],
    );
    let liquidation_call = ReduceTxFixture::log(
        liquidation_tx,
        2,
        fixture.pool,
        vec![
            AAVE_LIQUIDATION_CALL_TOPIC,
            topic_of(fixture.underlying),
            topic_of(gho_underlying),
            topic_of(fixture.user),
        ],
        &[
            debt_to_cover,
            collateral_seized,
            U256::from_be_slice(liquidator.as_slice()),
            U256::ZERO,
        ],
    );
    let deficit_created = ReduceTxFixture::log(
        liquidation_tx,
        3,
        fixture.pool,
        vec![
            AAVE_DEFICIT_CREATED_TOPIC,
            topic_of(fixture.user),
            topic_of(gho_underlying),
        ],
        &[debt_to_cover],
    );
    let gho_transfer = ReduceTxFixture::log(
        borrow_tx,
        4,
        gho_vtoken,
        vec![
            degenbot_decoders::aave_event_decoder::ERC20_TRANSFER_TOPIC,
            B256::ZERO,
            topic_of(fixture.user),
        ],
        &[borrow_amount],
    );
    let gho_mint = ReduceTxFixture::log(
        borrow_tx,
        5,
        gho_vtoken,
        vec![
            AAVE_MINT_TOPIC,
            topic_of(fixture.user),
            topic_of(fixture.user),
        ],
        &[borrow_amount, U256::ZERO, later_index],
    );
    let borrow = ReduceTxFixture::log(
        borrow_tx,
        6,
        fixture.pool,
        vec![
            AAVE_BORROW_TOPIC,
            topic_of(gho_underlying),
            topic_of(fixture.user),
            B256::ZERO,
        ],
        &[
            U256::from_be_slice(fixture.user.as_slice()),
            borrow_amount,
            U256::from(2u8),
            U256::ZERO,
        ],
    );

    // The trace states which call emitted each receipt log. The Pool frame
    // closes the liquidation with its `LiquidationCall`, so the seized
    // collateral and the written-off debt burn are its subtree's logs before
    // that anchor.
    let trace_log = |log: &Log| {
        serde_json::json!({
            "address": format!("{:#x}", log.address()),
            "topics": log
                .topics()
                .iter()
                .map(|topic| format!("{topic:#x}"))
                .collect::<Vec<_>>(),
            "data": format!("{:#x}", log.data().data),
        })
    };
    let trace = serde_json::json!({
        "type": "CALL",
        "to": format!("{liquidator:#x}"),
        "logs": [],
        "calls": [{
            "type": "CALL",
            "to": format!("{:#x}", fixture.pool),
            "logs": [trace_log(&liquidation_call), trace_log(&deficit_created)],
            "calls": [
                {
                    "type": "CALL",
                    "to": format!("{:#x}", fixture.a_token),
                    "logs": [trace_log(&collateral_burn)],
                    "calls": [],
                },
                {
                    "type": "CALL",
                    "to": format!("{:#x}", gho_vtoken),
                    "logs": [trace_log(&gho_burn)],
                    "calls": [],
                },
            ],
        }],
    });

    let conn = fixture.db.lock();
    let mut substrate =
        crate::updater::run::seed::ChunkSeed::for_tests_users(&conn, 1, 1, &[fixture.user])
            .into_substrate();
    let mut view = fixture_view(&substrate);
    let discounts = HashMap::new();

    let liquidation_receipt = ReceiptTransaction::new(
        liquidation_tx,
        vec![collateral_burn, gho_burn, liquidation_call, deficit_created],
    )
    .expect("the liquidation's logs are one complete receipt");
    let traced = TracedTransaction::from_call_tracer_json(*liquidation_receipt.tx(), &trace)
        .expect("the fixture trace is a call tree");
    let owned: Vec<Log> = liquidation_receipt.logs().to_vec();
    let filtered: Vec<&Log> = owned.iter().collect();
    let liquidation_evidence = crate::updater::evidence::bind_transaction_evidence(
        &filtered,
        liquidation_receipt,
        Some(traced),
    )
    .expect("the receipt and the trace are one execution");

    let liquidation_deltas = OperationReducer::new(
        fixture.identity(),
        liquidation_tx,
        &discounts,
        &mut substrate,
        &mut view,
    )
    .reduce_transaction(&liquidation_evidence, &[])
    .expect("the bad-debt liquidation reduces");

    let liquidation_deltas = liquidation_deltas.deltas;
    let debt = PositionSubject {
        position: ScaledTokenPosition::Debt,
        position_id: 1,
    };
    assert!(
        liquidation_deltas.iter().any(|delta| matches!(
            delta.effect(),
            DeltaEffect::DebtPositionReset { position_id: 1, index } if *index == reset_index
        )),
        "the write-off zeroes the GHO debt position at the burn's index: {liquidation_deltas:?}"
    );
    assert_eq!(
        view.position_state(debt),
        Some((U256::ZERO, Some(reset_index))),
        "the view reads the written-off position after the liquidation"
    );

    let borrow_receipt = ReceiptTransaction::new(borrow_tx, vec![gho_transfer, gho_mint, borrow])
        .expect("the borrow's logs are one complete receipt");
    let owned: Vec<Log> = borrow_receipt.logs().to_vec();
    let filtered: Vec<&Log> = owned.iter().collect();
    let borrow_evidence =
        crate::updater::evidence::bind_transaction_evidence(&filtered, borrow_receipt, None)
            .expect("a receipt-only transaction binds");

    let borrow_deltas = OperationReducer::new(
        fixture.identity(),
        borrow_tx,
        &discounts,
        &mut substrate,
        &mut view,
    )
    .reduce_transaction(&borrow_evidence, &[])
    .expect("the GHO borrow reduces against the advanced view");

    let borrow_deltas = borrow_deltas.deltas;
    let balance_delta = borrow_deltas
        .iter()
        .find_map(|delta| match delta.effect() {
            DeltaEffect::ScaledBalance {
                subject,
                balance_delta,
                ..
            } if *subject == debt => Some(*balance_delta),
            _ => None,
        })
        .expect("the borrow emits the debt position's movement");
    assert_eq!(
            balance_delta,
            alloy::primitives::I256::try_from(500_000_000_000_000_000_000u128).unwrap(),
            "the borrow computes from the reset zero balance: a smaller delta means it read the pre-write-off tuple"
        );
    assert_eq!(
        view.position_state(debt),
        Some((
            U256::from(500_000_000_000_000_000_000u128),
            Some(later_index)
        )),
        "the view holds the zero-based borrow state"
    );
}

/// The GHO refresh request the reduction raises carries the TRIGGERING
/// effect's index: the movement's own `U256`, never an optional value
/// defaulted to zero when it reaches composition.
#[test]
fn refresh_request_carries_the_triggering_effects_index() {
    use degenbot_decoders::aave_event_decoder::{AAVE_BORROW_TOPIC, AAVE_MINT_TOPIC};
    use degenbot_rpc::tx_evidence::ReceiptTransaction;

    let fixture = ReduceTxFixture::new_with_gho_debt();
    let gho_underlying = fixture.gho_underlying.unwrap();
    let gho_vtoken = fixture.gho_vtoken.unwrap();
    let ray = fixture_index();
    let trigger_index = U256::from(2u8) * ray;
    let borrow_amount = U256::from(1_000u64) * U256::from(10u8).pow(U256::from(18u8));
    let borrow_tx = fixture_tx();
    let logs = vec![
        ReduceTxFixture::log(
            borrow_tx,
            4,
            gho_vtoken,
            vec![
                degenbot_decoders::aave_event_decoder::ERC20_TRANSFER_TOPIC,
                B256::ZERO,
                topic_of(fixture.user),
            ],
            &[borrow_amount],
        ),
        ReduceTxFixture::log(
            borrow_tx,
            5,
            gho_vtoken,
            vec![
                AAVE_MINT_TOPIC,
                topic_of(fixture.user),
                topic_of(fixture.user),
            ],
            &[borrow_amount, U256::ZERO, trigger_index],
        ),
        ReduceTxFixture::log(
            borrow_tx,
            6,
            fixture.pool,
            vec![
                AAVE_BORROW_TOPIC,
                topic_of(gho_underlying),
                topic_of(fixture.user),
                B256::ZERO,
            ],
            &[
                U256::from_be_slice(fixture.user.as_slice()),
                borrow_amount,
                U256::from(2u8),
                U256::ZERO,
            ],
        ),
    ];
    let receipt =
        ReceiptTransaction::new(borrow_tx, logs).expect("the logs are one complete receipt");
    let owned: Vec<Log> = receipt.logs().to_vec();
    let filtered: Vec<&Log> = owned.iter().collect();
    let evidence = crate::updater::evidence::bind_transaction_evidence(&filtered, receipt, None)
        .expect("a receipt-only transaction binds");
    let conn = fixture.db.lock();
    let mut substrate =
        crate::updater::run::seed::ChunkSeed::for_tests_users(&conn, 1, 1, &[fixture.user])
            .into_substrate();
    let mut view = fixture_view(&substrate);
    let discounts = HashMap::new();

    let reduction = OperationReducer::new(
        fixture.identity(),
        borrow_tx,
        &discounts,
        &mut substrate,
        &mut view,
    )
    .reduce_transaction(&evidence, &[])
    .expect("the GHO borrow reduces");

    assert!(
        !reduction.requests.is_empty(),
        "the discount-supported mint raises the refresh request"
    );
    let mut saw_trigger_index = false;
    for request in &reduction.requests {
        let ResolutionRequest::RefreshGhoDiscount {
            source,
            position_id,
            index,
        } = request;
        assert_eq!(
            *position_id, 1,
            "the request names the debt position the movement settled"
        );
        assert_ne!(
            *index,
            U256::ZERO,
            "the request carries the triggering effect's index, never a zero default"
        );
        assert_ne!(
            *index, ray,
            "the request carries the movement's index, not the position's pre-transaction index"
        );
        assert!(
            reduction
                .deltas
                .iter()
                .any(|delta| delta.source() == *source
                    && matches!(delta.effect(), DeltaEffect::GhoRefreshDiscount { .. })),
            "the journaled signal travels at the same position"
        );
        let trigger = reduction
            .deltas
            .iter()
            .filter(|delta| delta.source() == *source)
            .find_map(|delta| match delta.effect() {
                DeltaEffect::ScaledBalance { index, .. } => Some(*index),
                _ => None,
            })
            .expect("the triggering movement sits at the signal's own position");
        assert_eq!(
            *index, trigger,
            "the request states the triggering effect's own index"
        );
        saw_trigger_index |= trigger == trigger_index;
    }
    assert!(
        saw_trigger_index,
        "the mint's index reached the request unchanged"
    );
}

/// An operation missing a field the parser guarantees is an INVALID
/// OPERATION — an invariant the parse broke, never work a retry could
/// complete.
#[test]
fn an_operation_missing_its_parsed_payload_is_invalid_not_retryable() {
    let fixture = ReduceTxFixture::new();
    let conn = fixture.db.lock();
    let mut substrate =
        crate::updater::run::seed::ChunkSeed::for_tests_users(&conn, 1, 1, &[fixture.user])
            .into_substrate();
    let mut view = fixture_view(&substrate);
    let discounts = HashMap::new();
    let mut reducer = OperationReducer::new(
        fixture.identity(),
        fixture_tx(),
        &discounts,
        &mut substrate,
        &mut view,
    );
    let op = Operation {
        operation_id: 0,
        operation_type: OperationType::MintToTreasury,
        pool_revision: 9,
        pool_event: None,
        scaled_events: Vec::new(),
        transfer_events: Vec::new(),
        balance_transfer_events: Vec::new(),
        minted_to_treasury_amount: None,
        debt_to_cover: None,
        validation_errors: Vec::new(),
    };

    let error = reducer
        .dispatch_mint_to_treasury(&op)
        .expect_err("the operation names no amount to mint");

    assert!(
        matches!(error, ProcessTxError::InvalidOperation(_)),
        "the shape refusal keeps its typed variant: {error:?}"
    );
    assert!(
        error.to_string().starts_with("invalid operation: "),
        "the refusal states an invalid operation, not deferred work: {error}"
    );
}

/// A standalone ERC20 movement without its paired `BalanceTransfer` must
/// refuse: writing the underlying amount into `scaled_amount` with index 0 is
/// a different unit and a fabricated index, not a fallback.
#[test]
fn dispatch_balance_transfer_refuses_a_missing_paired_balance_transfer() {
    let fixture = ReduceTxFixture::new();
    let conn = fixture.db.lock();
    let mut substrate =
        crate::updater::run::seed::ChunkSeed::for_tests_users(&conn, 1, 1, &[fixture.user])
            .into_substrate();
    let mut view = fixture_view(&substrate);
    let discounts = HashMap::new();
    let mut reducer = OperationReducer::new(
        fixture.identity(),
        fixture_tx(),
        &discounts,
        &mut substrate,
        &mut view,
    );
    let recipient = Address::repeat_byte(0x44);
    let transfer_log = Box::leak(Box::new(make_log(
        7,
        fixture.a_token,
        vec![
            degenbot_decoders::aave_event_decoder::ERC20_TRANSFER_TOPIC,
            topic_of(fixture.user),
            topic_of(recipient),
        ],
        Bytes::from(vec![0u8; 32]),
    )));
    let transfer = ScaledTokenEvent {
        log: transfer_log,
        decoded: crate::operations::ScaledTokenEventData::Transfer {
            from: fixture.user,
            to: recipient,
            value: U256::from(100u64),
        },
        event_type: ScaledTokenEventType::Erc20CollateralTransfer,
        token_address: fixture.a_token,
        user_address: fixture.user,
        caller_address: None,
        from_address: Some(fixture.user),
        target_address: Some(recipient),
        amount: U256::from(100u64),
        balance_increase: None,
        index: None,
        log_index: 7,
    };
    let op = Operation {
        operation_id: 0,
        operation_type: OperationType::BalanceTransfer,
        pool_revision: 9,
        pool_event: None,
        scaled_events: vec![transfer],
        transfer_events: Vec::new(),
        balance_transfer_events: Vec::new(),
        minted_to_treasury_amount: None,
        debt_to_cover: None,
        validation_errors: Vec::new(),
    };

    let error = reducer
        .dispatch_balance_transfer(&op)
        .expect_err("a missing paired BalanceTransfer must refuse");
    assert!(
        matches!(error, ProcessTxError::InvalidOperation(_)),
        "the refusal names the broken pairing invariant: {error:?}"
    );
    assert!(
        error.to_string().contains("log 7"),
        "the refusal names the unpaired log: {error}"
    );
    assert!(
        reducer.deltas().is_empty(),
        "no fabricated scaled delta is emitted"
    );
}

/// The `DeficitCoverage` arm has the same pairing invariant: a missing paired
/// `BalanceTransfer` refuses instead of emitting the unscaled amount as scaled.
#[test]
fn dispatch_deficit_coverage_refuses_a_missing_paired_balance_transfer() {
    let fixture = ReduceTxFixture::new();
    let conn = fixture.db.lock();
    let mut substrate =
        crate::updater::run::seed::ChunkSeed::for_tests_users(&conn, 1, 1, &[fixture.user])
            .into_substrate();
    let mut view = fixture_view(&substrate);
    let discounts = HashMap::new();
    let mut reducer = OperationReducer::new(
        fixture.identity(),
        fixture_tx(),
        &discounts,
        &mut substrate,
        &mut view,
    );
    let recipient = Address::repeat_byte(0x45);
    let transfer_log = Box::leak(Box::new(make_log(
        9,
        fixture.a_token,
        vec![
            degenbot_decoders::aave_event_decoder::ERC20_TRANSFER_TOPIC,
            topic_of(fixture.user),
            topic_of(recipient),
        ],
        Bytes::from(vec![0u8; 32]),
    )));
    let transfer = ScaledTokenEvent {
        log: transfer_log,
        decoded: crate::operations::ScaledTokenEventData::Transfer {
            from: fixture.user,
            to: recipient,
            value: U256::from(100u64),
        },
        event_type: ScaledTokenEventType::Erc20CollateralTransfer,
        token_address: fixture.a_token,
        user_address: fixture.user,
        caller_address: None,
        from_address: Some(fixture.user),
        target_address: Some(recipient),
        amount: U256::from(100u64),
        balance_increase: None,
        index: None,
        log_index: 9,
    };
    let op = Operation {
        operation_id: 0,
        operation_type: OperationType::DeficitCoverage,
        pool_revision: 9,
        pool_event: None,
        scaled_events: vec![transfer],
        transfer_events: Vec::new(),
        balance_transfer_events: Vec::new(),
        minted_to_treasury_amount: None,
        debt_to_cover: None,
        validation_errors: Vec::new(),
    };

    let error = reducer
        .dispatch_deficit_coverage(&op)
        .expect_err("a missing paired BalanceTransfer must refuse");
    assert!(
        matches!(error, ProcessTxError::InvalidOperation(_)),
        "the refusal keeps its typed variant: {error:?}"
    );
    assert!(
        error.to_string().contains("log 9"),
        "the refusal names the unpaired log: {error}"
    );
    assert!(
        reducer.deltas().is_empty(),
        "no fabricated scaled delta is emitted"
    );
}
