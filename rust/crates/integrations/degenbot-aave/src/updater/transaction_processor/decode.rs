//! Raw-log decoding for the per-tx reduction: the Pool event's ABI words, the
//! per-event-type raw-amount selector, the paired-`BalanceTransfer` override,
//! and the indexed-topic address reader.
//!
//! One rounding precedence and the dispatch surface live on the parent module's
//! docs; this leaf only turns bytes into values, so every caller (the reducer,
//! the GHO discount context, the balance-transfer pairing) reads one decoding
//! home.

use alloy::primitives::{Address, U256};
use alloy::rpc::types::Log;

use crate::operations::{Operation, OperationType, ScaledTokenEvent, ScaledTokenEventType};
use crate::updater::operations_parser::ParseError;

use super::super::projection::DeltaEffect;
use super::ResolvedDelta;

/// Extract the first data word (32 bytes) from a Pool event's `data` field.
/// This is the `raw_amount` for SUPPLY/WITHDRAW/BORROW/REPAY
/// (supplyAmount/withdrawAmount/borrowAmount/repayAmount — ABI-encoded as the
/// first word of the non-indexed `data`).
pub(super) fn extract_pool_amount_word0(pool_event: &Log) -> Result<U256, ParseError> {
    let data = pool_event.data().data.as_ref();
    if data.len() < 32 {
        return Err(ParseError::IllFormedEvent {
            log_index: event_log_index(pool_event)?,
            event: "PoolEvent",
            detail: format!(
                "data carries {} bytes, need at least 32 for word 0",
                data.len()
            ),
        });
    }
    let mut buf = [0u8; 32];
    buf.copy_from_slice(&data[0..32]);
    Ok(U256::from_be_bytes::<32>(buf))
}

/// Extract data word 1 (bytes 32..64) from a Pool event's `data` field. This
/// is the `liquidatedCollateralAmount` for a `LiquidationCall` collateral leg.
pub(super) fn extract_pool_amount_word1(pool_event: &Log) -> Result<U256, ParseError> {
    let data = pool_event.data().data.as_ref();
    if data.len() < 64 {
        return Err(ParseError::IllFormedEvent {
            log_index: event_log_index(pool_event)?,
            event: "PoolEvent",
            detail: format!(
                "data carries {} bytes, need at least 64 for word 1",
                data.len()
            ),
        });
    }
    let mut buf = [0u8; 32];
    buf.copy_from_slice(&data[32..64]);
    Ok(U256::from_be_bytes::<32>(buf))
}

/// The log's own index, refusing absence instead of folding it into log 0.
fn event_log_index(log: &Log) -> Result<u64, ParseError> {
    log.log_index.ok_or(ParseError::MissingLogIndex {
        emitter: log.address(),
    })
}

/// The per-event-type raw-amount extractor for an Operation. For standard
/// operations (Supply/Withdraw/Borrow/Repay), the `raw_amount` is data word 0.
/// For `LiquidationCall`, the `raw_amount` depends on the scaled event's type:
/// debt burn/transfer → word 0 (`debtToCover`); collateral burn/transfer →
/// word 1 (`liquidatedCollateralAmount`).
#[expect(clippy::match_same_arms)] // the debt-burn + fallback arms both return word0 (the LiquidationCall word0 = debtToCover)
pub(super) fn extract_raw_amount_for_event(
    pool_event: &Log,
    ev: &ScaledTokenEvent,
    op: &Operation,
) -> Result<U256, ParseError> {
    let is_liquidation = op.operation_type == OperationType::Liquidation
        || op.operation_type == OperationType::GhoLiquidation;
    if is_liquidation {
        match ev.event_type {
            ScaledTokenEventType::DebtBurn
            | ScaledTokenEventType::DebtTransfer
            | ScaledTokenEventType::Erc20DebtTransfer => extract_pool_amount_word0(pool_event),
            ScaledTokenEventType::CollateralMint
            | ScaledTokenEventType::CollateralBurn
            | ScaledTokenEventType::CollateralTransfer
            | ScaledTokenEventType::Erc20CollateralTransfer => {
                extract_pool_amount_word1(pool_event)
            }
            _ => extract_pool_amount_word0(pool_event),
        }
    } else {
        // The per-event selector: Supply + Borrow (and GhoBorrow) encode `user`
        // (address) at data word 0 with `amount` at word 1; Repay,
        // RepayWithAtokens, Withdraw, and GhoRepay encode `amount` at word 0.
        match op.operation_type {
            OperationType::Supply | OperationType::Borrow | OperationType::GhoBorrow => {
                extract_pool_amount_word1(pool_event)
            }
            OperationType::Repay
            | OperationType::RepayWithAtokens
            | OperationType::Withdraw
            | OperationType::GhoRepay => extract_pool_amount_word0(pool_event),
            _ => extract_pool_amount_word0(pool_event),
        }
    }
}

/// If `build_scaled_event_chunk_event` reduced a `ScaledTransfer` delta for the
/// ERC20 `Transfer` event (carrying the ERC20's UNDERLYING amount as
/// `scaled_amount`), override it with the paired `BalanceTransfer` event's
/// scaled amount (the actual scaled balance moved) and liquidity index. The
/// caller must supply the pair: an underlying amount is not a scaled amount and
/// the missing index is not zero, so there is no fallback. For Liquidation
/// paths (handled by `dispatch_liquidation`, not here) the override is a no-op.
pub(super) fn override_transfer_with_paired_bt(
    resolved: ResolvedDelta,
    scaled_amount: U256,
    index: U256,
) -> ResolvedDelta {
    let DeltaEffect::ScaledTransfer { from, to, .. } = resolved.effect else {
        return resolved;
    };
    ResolvedDelta {
        effect: DeltaEffect::ScaledTransfer {
            from,
            to,
            scaled_amount,
            index,
        },
        ..resolved
    }
}

/// Decode an aToken `BalanceTransfer(address indexed from, address indexed to,
/// uint256 value, uint256 index)` log into its raw fields.
/// Returns `(from, to, token_address, value, index)`.
pub(super) fn decode_balance_transfer_log(
    log: &Log,
) -> Option<(Address, Address, Address, U256, U256)> {
    let topics = log.topics();
    if topics.len() < 3 {
        return None;
    }
    let from = Address::from_slice(&topics[1].as_slice()[12..]);
    let to = Address::from_slice(&topics[2].as_slice()[12..]);
    let token = log.address();
    let data = log.data().data.as_ref();
    if data.len() < 64 {
        return None;
    }
    let mut buf = [0u8; 32];
    buf.copy_from_slice(&data[0..32]);
    let value = U256::from_be_bytes::<32>(buf);
    buf.copy_from_slice(&data[32..64]);
    let index = U256::from_be_bytes::<32>(buf);
    Some((from, to, token, value, index))
}

/// Extract a 20-byte `Address` from a 32-byte topic (right-aligned — the
/// Solidity `address` is left-padded to 32 bytes in an indexed topic).
pub(super) fn topic_to_address(topic: alloy::primitives::B256) -> Address {
    let bytes = topic.0;
    Address::from_slice(&bytes[12..])
}

#[cfg(test)]
#[expect(clippy::expect_used, reason = "complete fixture logs decode")]
mod tests {
    use super::*;

    use alloy::primitives::{Bytes, B256};

    use crate::updater::transaction_processor::tests::make_log;

    /// Unit test for `extract_pool_amount_word0` — the Pool event's data word 0
    /// is the `raw_amount` (supplyAmount/withdrawAmount/borrowAmount/repayAmount).
    /// This is the enricher's `raw_amount` extraction — the dispatch must
    /// hand the processor the Pool word, never `scaled_amount: None`.
    #[test]
    fn extract_pool_amount_word0_reads_data_word_0() {
        // data = [amount=0x1000 (4096), padding...] → word 0 = 4096.
        use degenbot_decoders::aave_event_decoder::AAVE_SUPPLY_TOPIC;
        let amount = U256::from(4_096u64);
        let mut data = vec![0u8; 64];
        amount
            .to_be_bytes::<32>()
            .iter()
            .enumerate()
            .for_each(|(i, b)| {
                data[i] = *b;
            });
        let log = make_log(
            0,
            Address::from([0xAA; 20]),
            vec![
                AAVE_SUPPLY_TOPIC,
                B256::left_padding_from(Address::from([0x01; 20]).as_slice()),
                B256::left_padding_from(Address::from([0x02; 20]).as_slice()),
                B256::ZERO,
            ],
            Bytes::from(data),
        );
        assert_eq!(
            extract_pool_amount_word0(&log).expect("word 0 decodes"),
            U256::from(4_096u64)
        );
    }

    /// `extract_pool_amount_word1` reads data word 1 (bytes 32..64) — the
    /// `liquidatedCollateralAmount` for `LiquidationCall`. This is the
    /// collateral-extraction path of `RawAmountExtractor::extract_liquidation_
    /// collateral`.
    #[test]
    fn extract_pool_amount_word1_reads_data_word_1() {
        use degenbot_decoders::aave_event_decoder::AAVE_LIQUIDATION_CALL_TOPIC;
        // LiquidationCall data = [debtToCover=1000, liquidatedCollateralAmount=500, liquidator, receiveAToken].
        let debt_to_cover = U256::from(1_000u64);
        let liquidated_collateral = U256::from(500u64);
        let mut data = vec![0u8; 128];
        debt_to_cover
            .to_be_bytes::<32>()
            .iter()
            .enumerate()
            .for_each(|(i, b)| {
                data[i] = *b;
            });
        liquidated_collateral
            .to_be_bytes::<32>()
            .iter()
            .enumerate()
            .for_each(|(i, b)| {
                data[32 + i] = *b;
            });
        let log = make_log(
            0,
            Address::from([0xAA; 20]),
            vec![
                AAVE_LIQUIDATION_CALL_TOPIC,
                B256::left_padding_from(Address::from([0x01; 20]).as_slice()),
                B256::left_padding_from(Address::from([0x02; 20]).as_slice()),
                B256::left_padding_from(Address::from([0x03; 20]).as_slice()),
            ],
            Bytes::from(data),
        );
        assert_eq!(
            extract_pool_amount_word0(&log).expect("word 0 decodes"),
            U256::from(1_000u64)
        );
        assert_eq!(
            extract_pool_amount_word1(&log).expect("word 1 decodes"),
            U256::from(500u64)
        );
    }

    /// A truncated Pool payload refuses instead of decoding a zero amount.
    #[test]
    fn a_short_pool_event_data_refuses_instead_of_zero() {
        use degenbot_decoders::aave_event_decoder::AAVE_SUPPLY_TOPIC;
        let log = make_log(
            7,
            Address::from([0xAA; 20]),
            vec![AAVE_SUPPLY_TOPIC],
            Bytes::from(vec![0u8; 16]),
        );
        let error = extract_pool_amount_word0(&log).expect_err("short data refuses");
        assert!(
            matches!(error, ParseError::IllFormedEvent { .. }),
            "{error:?}"
        );
        let error = extract_pool_amount_word1(&log).expect_err("short data refuses");
        assert!(
            matches!(error, ParseError::IllFormedEvent { .. }),
            "{error:?}"
        );
    }
}
