use super::util::{clone_scaled_event, EventDisposition, EventOwnership};
use super::{
    aave_event_decoder, addr_to_hex, parse_address, Address, DecodedAaveEvent, HashSet, Log,
    Operation, OperationType, ParseError, ScaledTokenEvent, ScaledTokenEventType,
    TransactionOperationsParser, U256,
};

impl<'a> TransactionOperationsParser<'a, '_> {
    /// Collect mint-to-treasury operations from the scaled events. Stores the
    /// raw underlying amount; the single `ray_div` conversion into the scaled
    /// amount lives in `transaction_processor::reducer::dispatch_mint_to_treasury`.
    pub(super) fn create_mint_to_treasury_operations(
        &mut self,
        scaled_events: &[ScaledTokenEvent<'a>],
        assigned_indices: &mut HashSet<u64>,
        next_op_id: &mut u32,
        minted_to_treasury_events: &[&'a Log],
    ) -> Result<Vec<Operation<'a>>, ParseError> {
        let mut operations: Vec<Operation<'a>> = Vec::new();
        for ev in scaled_events {
            if assigned_indices.contains(&ev.log_index) {
                continue;
            }
            if ev.event_type != ScaledTokenEventType::CollateralMint {
                continue;
            }
            // Only CollateralMint where caller == Pool (mintToTreasury indicator).
            if ev.caller_address != Some(self.pool_address) {
                continue;
            }
            // Determine the underlying asset (the Mint event's aToken → asset row).
            // A seed hole or a corrupt stored address is a refusal, never an
            // unknown asset: interpreting it as the zero address would silently
            // attach the mint to no reserve (ADR-105 D4).
            let token_hex = addr_to_hex(ev.token_address);
            let asset_row = self
                .substrate
                .lookup_asset_row("a_token", &token_hex)?
                .ok_or_else(|| {
                    ParseError::Substrate(format!(
                        "MintToTreasury: no aToken asset for {token_hex} in market {}",
                        self.market_id
                    ))
                })?;
            let underlying_addr =
                parse_address(&asset_row.underlying_token_address).ok_or_else(|| {
                    ParseError::Substrate(format!(
                    "MintToTreasury: asset id={} underlying_token_address {:?} is not an address",
                    asset_row.id, asset_row.underlying_token_address
                ))
                })?;

            // Extract the amountMinted from the MintedToTreasury log matching
            // this underlying asset.
            let mut minted_amount: Option<U256> = None;
            for mt_ev in minted_to_treasury_events {
                if let Some(DecodedAaveEvent::MintedToTreasury(m)) =
                    aave_event_decoder::decode_aave_log(mt_ev)
                {
                    if m.reserve == underlying_addr {
                        minted_amount = Some(m.amount_minted);
                        break;
                    }
                }
            }

            // Store the MintedToTreasury event's `amount_minted` as the
            // raw UNDERLYING amount on the operation (regardless of pool
            // revision) — pre-scaling here makes `dispatch_mint_to_treasury`
            // convert AGAIN. Pinned by
            // `mint_to_treasury_dp3_does_not_pre_scale_then_dispatch_single_converts`.
            let resolved = minted_amount;

            assigned_indices.insert(ev.log_index);
            let op_id = *next_op_id;
            *next_op_id += 1;
            operations.push(Operation {
                operation_id: op_id,
                operation_type: OperationType::MintToTreasury,
                pool_revision: self.pool_revision,
                pool_event: None,
                scaled_events: vec![clone_scaled_event(ev)],
                transfer_events: Vec::new(),
                balance_transfer_events: Vec::new(),
                minted_to_treasury_amount: resolved,
                debt_to_cover: None,
                validation_errors: Vec::new(),
            });
        }
        Ok(operations)
    }

    /// `DEFICIT_CREATED` → Unknown — `DEFICIT_CREATED` must not interfere
    /// with liquidation processing downstream.
    pub(super) fn create_deficit_operation(
        &self,
        operation_id: u32,
        deficit_event: &'a Log,
    ) -> Operation<'a> {
        Operation {
            operation_id,
            operation_type: OperationType::Unknown,
            pool_revision: self.pool_revision,
            pool_event: Some(deficit_event),
            scaled_events: Vec::new(),
            transfer_events: Vec::new(),
            balance_transfer_events: Vec::new(),
            minted_to_treasury_amount: None,
            debt_to_cover: None,
            validation_errors: Vec::new(),
        }
    }

    /// Deficit-coverage `BalanceTransfer` + Burn pair, plus the
    /// `Erc20-Transfer` + `BalanceTransfer` + Burn triplet matching (the
    /// parity-sensitive triplet insertion).
    /// # Errors
    ///
    /// [`ParseError::IllFormedEvent`] when a `BalanceTransfer` carries no target
    /// address; a missing side would otherwise pair against the zero address.
    pub(super) fn create_deficit_coverage_operations(
        &self,
        scaled_events: &[ScaledTokenEvent<'a>],
        assigned_indices: &mut HashSet<u64>,
        next_op_id: &mut u32,
    ) -> Result<Vec<Operation<'a>>, ParseError> {
        let mut operations: Vec<Operation<'a>> = Vec::new();
        let mut local_assigned: HashSet<u64> = HashSet::new();

        // Find all unassigned BalanceTransfers (aToken-side, including ERC20).
        let balance_transfers: Vec<&ScaledTokenEvent<'a>> = scaled_events
            .iter()
            .filter(|ev| {
                (ev.event_type == ScaledTokenEventType::CollateralTransfer
                    || ev.event_type == ScaledTokenEventType::Erc20CollateralTransfer)
                    && !assigned_indices.contains(&ev.log_index)
                    && !local_assigned.contains(&ev.log_index)
            })
            .collect();

        for bt_ev in balance_transfers {
            // For each BalanceTransfer, look for a paired CollateralBurn.
            let bt_target = bt_ev
                .target_address
                .ok_or_else(|| ParseError::IllFormedEvent {
                    log_index: bt_ev.log_index,
                    event: "BalanceTransfer",
                    detail: "BalanceTransfer carries no target_address".to_string(),
                })?;
            let paired_burn: Option<&ScaledTokenEvent<'a>> = scaled_events.iter().find(|burn_ev| {
                if assigned_indices.contains(&burn_ev.log_index)
                    || local_assigned.contains(&burn_ev.log_index)
                {
                    return false;
                }
                if burn_ev.event_type != ScaledTokenEventType::CollateralBurn {
                    return false;
                }
                if burn_ev.user_address != bt_target {
                    return false;
                }
                burn_ev.token_address == bt_ev.token_address
            });

            // DeficitCoverage: the bt_ev is required to be
            // Erc20CollateralTransfer for the triplet middle-insertion. If
            // paired_burn is Some, build the op.
            let paired = if let Some(burn) = paired_burn {
                let mut paired_events: Vec<ScaledTokenEvent<'a>> =
                    vec![clone_scaled_event(bt_ev), clone_scaled_event(burn)];
                // The triplet requires bt_ev.event_type ==
                // Erc20CollateralTransfer here; an additional look for a
                // matching BalanceTransfer (with index field) for the same
                // transfer — inserted between transfer + burn.
                let mut bt_events: Vec<&'a Log> = Vec::new();
                if bt_ev.event_type == ScaledTokenEventType::Erc20CollateralTransfer {
                    for other_ev in scaled_events {
                        if assigned_indices.contains(&other_ev.log_index)
                            || local_assigned.contains(&other_ev.log_index)
                        {
                            continue;
                        }
                        if other_ev.event_type != ScaledTokenEventType::CollateralTransfer {
                            continue;
                        }
                        if other_ev.from_address != bt_ev.from_address {
                            continue;
                        }
                        paired_events.insert(1, clone_scaled_event(other_ev));
                        bt_events.push(other_ev.log);
                        local_assigned.insert(other_ev.log_index);
                        break;
                    }
                }
                let op_id = *next_op_id;
                *next_op_id += 1;
                assigned_indices.insert(bt_ev.log_index);
                assigned_indices.insert(burn.log_index);
                operations.push(Operation {
                    operation_id: op_id,
                    operation_type: OperationType::DeficitCoverage,
                    pool_revision: self.pool_revision,
                    pool_event: None,
                    scaled_events: paired_events,
                    transfer_events: Vec::new(),
                    balance_transfer_events: bt_events,
                    minted_to_treasury_amount: None,
                    debt_to_cover: None,
                    validation_errors: Vec::new(),
                });
                true
            } else {
                false
            };
            // Only mark the bt_ev assigned when it was actually paired into
            // a DeficitCoverage op. Unpaired transfers (no paired burn — the
            // normal aToken-transfer case) fall through to
            // create_transfer_operations as standalone BalanceTransfer ops.
            if paired {
                local_assigned.insert(bt_ev.log_index);
            }
        }

        // Merge local_assigned back into assigned_indices.
        assigned_indices.extend(local_assigned.iter().copied());
        Ok(operations)
    }

    /// Unassigned `CollateralMint` / `DebtMint` / `GhoDebtMint` events → pure
    /// interest accrual operations. Includes dust mints from discounts.
    pub(super) fn create_interest_accrual_operations(
        &self,
        scaled_events: &[ScaledTokenEvent<'a>],
        assigned_indices: &mut HashSet<u64>,
        next_op_id: &mut u32,
    ) -> Vec<Operation<'a>> {
        let mut operations: Vec<Operation<'a>> = Vec::new();
        let mut local_assigned: HashSet<u64> = HashSet::new();
        for ev in scaled_events {
            if assigned_indices.contains(&ev.log_index) || local_assigned.contains(&ev.log_index) {
                continue;
            }
            if ev.event_type != ScaledTokenEventType::CollateralMint
                && ev.event_type != ScaledTokenEventType::DebtMint
                && ev.event_type != ScaledTokenEventType::GhoDebtMint
            {
                continue;
            }
            // Pair with the closest PRECEDING unassigned Transfer event (from
            // ZERO_ADDRESS to this user on the same token). Aave emits the
            // Transfer immediately before its Mint, so log order is part of
            // the identity: two accrual mints cannot swap or steal transfers.
            let mut best_transfer: Option<&ScaledTokenEvent<'a>> = None;
            for transfer_ev in scaled_events {
                if transfer_ev.log_index >= ev.log_index {
                    continue;
                }
                let from_zero = transfer_ev.from_address == Some(Address::ZERO);
                let Some(target) = transfer_ev.target_address else {
                    continue;
                };
                if transfer_ev.event_type != ScaledTokenEventType::CollateralTransfer
                    && transfer_ev.event_type != ScaledTokenEventType::Erc20CollateralTransfer
                {
                    continue;
                }
                if !from_zero || target != ev.user_address {
                    continue;
                }
                if transfer_ev.token_address != ev.token_address {
                    continue;
                }
                if assigned_indices.contains(&transfer_ev.log_index)
                    || local_assigned.contains(&transfer_ev.log_index)
                {
                    continue;
                }
                if transfer_ev.amount > ev.amount {
                    continue;
                }
                if best_transfer.is_none_or(|best| transfer_ev.log_index > best.log_index) {
                    best_transfer = Some(transfer_ev);
                }
            }
            let mut transfer_events: Vec<&'a Log> = Vec::new();
            if let Some(transfer_ev) = best_transfer {
                transfer_events.push(transfer_ev.log);
                local_assigned.insert(transfer_ev.log_index);
            }
            let op_id = *next_op_id;
            *next_op_id += 1;
            operations.push(Operation {
                operation_id: op_id,
                operation_type: OperationType::InterestAccrual,
                pool_revision: self.pool_revision,
                pool_event: None,
                scaled_events: vec![clone_scaled_event(ev)],
                transfer_events,
                balance_transfer_events: Vec::new(),
                minted_to_treasury_amount: None,
                debt_to_cover: None,
                validation_errors: Vec::new(),
            });
            local_assigned.insert(ev.log_index);
        }
        operations
    }

    /// Unassigned movement reports → standalone `BalanceTransfer` (or
    /// `StkAaveTransfer`) operations.
    ///
    /// The carrier is the movement's index-less ERC20 `Transfer` report
    /// ([`EventDisposition::StandaloneTransfer`]); the scaled
    /// `BalanceTransfer` report of the same movement rides
    /// `balance_transfer_events` so the apply path can use its scaled value and
    /// liquidity index. A duplicate report of that movement
    /// ([`EventDisposition::DuplicateCarrier`]) never emits, and a movement
    /// whose scaled report an earlier operation already claimed (the
    /// liquidation protocol-fee movement) belongs to that operation — emitting
    /// an operation for either would apply the movement twice.
    pub(super) fn create_transfer_operations(
        pool_revision: u32,
        scaled_events: &[ScaledTokenEvent<'a>],
        ownership: &EventOwnership,
        assigned_indices: &HashSet<u64>,
        next_op_id: &mut u32,
    ) -> Vec<Operation<'a>> {
        let mut operations: Vec<Operation<'a>> = Vec::new();
        for ev in scaled_events {
            if assigned_indices.contains(&ev.log_index) {
                continue;
            }
            let Some(EventDisposition::StandaloneTransfer { scaled_partner }) =
                ownership.disposition(ev.log_index)
            else {
                continue;
            };
            assert!(
                ev.index.is_none(),
                "a standalone carrier is the index-less ERC20 Transfer report"
            );
            if scaled_partner.is_some_and(|partner| assigned_indices.contains(&partner)) {
                continue;
            }
            let balance_transfer_events: Vec<&'a Log> = scaled_events
                .iter()
                .filter(|other| Some(other.log_index) == scaled_partner)
                .map(|other| other.log)
                .collect();
            let op_type = if ev.event_type == ScaledTokenEventType::DiscountTransfer {
                OperationType::StkAaveTransfer
            } else {
                OperationType::BalanceTransfer
            };
            let op_id = *next_op_id;
            *next_op_id += 1;
            operations.push(Operation {
                operation_id: op_id,
                operation_type: op_type,
                pool_revision,
                pool_event: None,
                scaled_events: vec![clone_scaled_event(ev)],
                transfer_events: Vec::new(),
                balance_transfer_events,
                minted_to_treasury_amount: None,
                debt_to_cover: None,
                validation_errors: Vec::new(),
            });
        }
        operations
    }
}
