use super::{
    Operation, OperationType, ParseError, ScaledTokenEventType, TransactionOperationsParser,
};

/// The count of debt events on one operation: the single predicate the
/// borrow/repay validators read.
fn debt_event_count(op: &Operation<'_>) -> usize {
    op.scaled_events
        .iter()
        .filter(|e| e.event_type.is_debt())
        .count()
}

/// The count of collateral events on one operation.
fn collateral_event_count(op: &Operation<'_>) -> usize {
    op.scaled_events
        .iter()
        .filter(|e| e.event_type.is_collateral())
        .count()
}

/// The count of collateral burns on one operation.
fn collateral_burn_count(op: &Operation<'_>) -> usize {
    op.scaled_events
        .iter()
        .filter(|e| e.event_type.is_collateral() && e.event_type.is_burn())
        .count()
}

impl TransactionOperationsParser<'_, '_> {
    // ── the validators ───────────────────────────────────────────────────────

    /// Validate one operation: match over `OperationType`, mutating
    /// `op.validation_errors` on a miss-pattern. Validated variants are
    /// Supply/Withdraw/Borrow/Repay and the other non-liquidation operation
    /// types; liquidation, GHO-liquidation, GHO-flash-loan and unknown
    /// operations fall through unvalidated. Kept as a single fn because each
    /// arm is a few predicate checks.
    #[expect(clippy::match_same_arms)]
    pub(super) fn validate_operation(op: &mut Operation<'_>) -> Result<(), ParseError> {
        // Collect miss-pattern messages; a non-empty result refuses the parse
        // rather than leaving an unread Vec on a returned operation.
        match op.operation_type {
            OperationType::Supply => {
                let collaterals = collateral_event_count(op);
                if collaterals != 1 {
                    op.validation_errors.push(format!(
                        "SUPPLY expects 1 collateral event, got {collaterals}"
                    ));
                }
            }
            OperationType::Withdraw => {
                let burns = collateral_burn_count(op);
                if burns > 1 {
                    op.validation_errors
                        .push(format!("WITHDRAW expects ≤1 collateral burn, got {burns}"));
                }
            }
            OperationType::Borrow | OperationType::GhoBorrow => {
                let debt = debt_event_count(op);
                if debt != 1 {
                    op.validation_errors
                        .push(format!("BORROW expects 1 debt event, got {debt}"));
                }
            }
            OperationType::Repay | OperationType::GhoRepay => {
                let debt = debt_event_count(op);
                if debt != 1 {
                    op.validation_errors
                        .push(format!("REPAY expects 1 debt event, got {debt}"));
                }
            }
            OperationType::RepayWithAtokens => {
                let debt = debt_event_count(op);
                if debt != 1 {
                    op.validation_errors.push(format!(
                        "REPAY_WITH_ATOKENS expects 1 debt event, got {debt}"
                    ));
                }
                let burns = collateral_burn_count(op);
                if burns > 1 {
                    op.validation_errors.push(format!(
                        "REPAY_WITH_ATOKENS expects ≤1 collateral burn, got {burns}"
                    ));
                }
            }
            OperationType::InterestAccrual => {
                if op.scaled_events.len() != 1 {
                    op.validation_errors
                        .push("INTEREST_ACCRUAL expects 1 scaled event".into());
                }
            }
            OperationType::BalanceTransfer => {
                if op.scaled_events.len() != 1 {
                    op.validation_errors
                        .push("BALANCE_TRANSFER expects 1 scaled event".into());
                }
            }
            OperationType::DeficitCoverage => {
                if op.scaled_events.len() < 2 {
                    op.validation_errors
                        .push("DEFICIT_COVERAGE expects ≥2 (transfer + burn)".into());
                }
            }
            OperationType::MintToTreasury => {
                if op.scaled_events.len() != 1
                    || !matches!(
                        op.scaled_events[0].event_type,
                        ScaledTokenEventType::CollateralMint
                    )
                {
                    op.validation_errors
                        .push("MINT_TO_TREASURY expects 1 CollateralMint".into());
                }
            }
            OperationType::StkAaveTransfer
                if (op.scaled_events.len() != 1
                    || op.scaled_events[0].event_type
                        != ScaledTokenEventType::DiscountTransfer) =>
            {
                op.validation_errors
                    .push("STKAAVE_TRANSFER expects 1 DiscountTransfer".into());
            }
            OperationType::StkAaveTransfer => {}
            // These variants carry no standalone validator here: the
            // LiquidationCall builder owns the liquidation validators, and
            // GHO flash-loan / Unknown operations are validated by their own
            // producers. Each variant is named so a new OperationType cannot
            // join a catch-all silently.
            OperationType::Liquidation
            | OperationType::GhoLiquidation
            | OperationType::GhoFlashLoan
            | OperationType::Unknown => {}
        }
        if op.validation_errors.is_empty() {
            return Ok(());
        }
        Err(ParseError::Validation {
            operation_id: op.operation_id,
            operation: format!("{:?}", op.operation_type),
            errors: op.validation_errors.join("; "),
        })
    }
}
