//! The operation reducer: one instance per transaction, owning the market/GHO
//! identity the parse and processors are scoped by, the transaction's
//! liquidation-pattern state, the substrate the reduction reads through, the
//! [`super::DeltaSink`] that interleaves projection reads with delta emission,
//! and every operation-family dispatch arm.
//!
//! One rounding precedence, the dispatch surface, and the `InvalidOperation`
//! contract live on the parent module's docs.

use std::collections::HashMap;

use alloy::primitives::{Address, U256};
use alloy::rpc::types::Log;
use degenbot_db::ScaledTokenPosition;

use crate::gho_processor::UnifiedGhoProcessor;
use crate::operations::{
    LiquidationPattern, LiquidationPatternContext, Operation, OperationType, ScaledTokenEvent,
    ScaledTokenEventType,
};
use crate::operations_parser::{
    addr_to_hex, log_idx_value, parse_address, TransactionOperationsParser,
};
use crate::processors::{
    enricher_collateral_burn, enricher_collateral_mint, enricher_debt_burn, enricher_debt_mint,
    ScaledTokenEventData, ScaledTokenProcessor,
};
use crate::ray_div;

use super::decode::{
    decode_balance_transfer_log, extract_pool_amount_word0, extract_raw_amount_for_event,
    override_transfer_with_paired_bt,
};
use degenbot_core::canonical_head::{LogRef, TxRef};

use super::super::evidence::TransactionEvidence;
use super::super::projection::{
    CanonicalDelta, DeltaEffect, GenerationRef, PositionState, PositionSubject, ProjectionView,
};
use super::super::run::resolution::{ResolutionRequest, TransactionReduction};
use super::super::run::substrate::ChunkSubstrate;
use super::gho::GhoDiscountContext;
use super::{
    scaled_token_generation, DeltaSink, MarketIdentity, ProcessTxError, RefreshTrigger,
    ResolvedDelta,
};

/// The per-Operation sort key (mirror of `_get_operation_sort_key`). Operations
/// with a `pool_event` sort by its `logIndex`; operations without (the phase-4
/// post-loop appends — InterestAccrual/MintToTreasury/BalanceTransfer/
/// `DeficitCoverage`) sort by their minimum `scaled_event` `logIndex`.
fn resolve_gho_prev_index(
    prev_balance: U256,
    prev_index: Option<U256>,
    current_index: U256,
    position_id: i64,
) -> Result<U256, ProcessTxError> {
    match prev_index {
        Some(index) => Ok(index),
        None if prev_balance == U256::ZERO => Ok(current_index),
        None => Err(ProcessTxError::InvalidOperation(format!(
            "GHO debt position id={position_id} holds balance {prev_balance} with no last_index; its accrual basis is unknown"
        ))),
    }
}

fn required_index(ev: &ScaledTokenEvent<'_>, context: &str) -> Result<U256, ProcessTxError> {
    ev.index.ok_or_else(|| {
        ProcessTxError::InvalidOperation(format!(
            "{context}: {:?} event at log {} carries no index",
            ev.event_type, ev.log_index
        ))
    })
}

fn required_balance_increase(
    ev: &ScaledTokenEvent<'_>,
    context: &str,
) -> Result<U256, ProcessTxError> {
    ev.balance_increase.ok_or_else(|| {
        ProcessTxError::InvalidOperation(format!(
            "{context}: {:?} event at log {} carries no balance_increase",
            ev.event_type, ev.log_index
        ))
    })
}

fn operation_sort_key(op: &Operation) -> Result<u64, ProcessTxError> {
    if let Some(pool_event) = op.pool_event {
        Ok(log_idx_value(pool_event)?)
    } else if op.scaled_events.is_empty() {
        Ok(0)
    } else {
        op.scaled_events
            .iter()
            .map(|e| e.log_index)
            .min()
            .ok_or_else(|| {
                ProcessTxError::InvalidOperation(
                    "operation has no pool_event and no scaled event to position it".to_string(),
                )
            })
    }
}

/// One transaction's operation reduction: the market/GHO identity the parse and
/// the processors are scoped by, the GHO discount snapshot the effective discount
/// resolves against, the substrate the reduction reads through, the [`DeltaSink`]
/// that interleaves the projection view with the deltas it emits, and the
/// liquidation-pattern state the bad-debt aggregation resolves against.
pub(crate) struct OperationReducer<'a> {
    market: MarketIdentity,
    discounts: &'a HashMap<Address, U256>,
    substrate: &'a mut ChunkSubstrate,
    sink: DeltaSink<'a>,
    pub(super) liq_patterns: LiquidationPatternContext,
}

impl<'a> OperationReducer<'a> {
    /// The reducer for one transaction: its market/GHO identity, its position in
    /// the chain, the discount snapshot the GHO events resolve against, and the
    /// chunk's substrate + projection read position.
    pub(crate) fn new(
        market: MarketIdentity,
        tx: TxRef,
        discounts: &'a HashMap<Address, U256>,
        substrate: &'a mut ChunkSubstrate,
        view: &'a mut ProjectionView,
    ) -> Self {
        Self {
            market,
            discounts,
            substrate,
            sink: DeltaSink::new(tx, view),
            liq_patterns: LiquidationPatternContext::default(),
        }
    }

    /// The per-tx entry point the orchestrator calls: parses the tx logs into
    /// `Operation`s and reduces each operation's constituent scaled-token events
    /// into [`CanonicalDelta`]s (the enricher → reducer pipeline), advancing the
    /// chunk's projection view as it goes. Returns the transaction's ordered
    /// deltas for the orchestrator to persist via
    /// [`crate::run::apply_canonical_deltas`].
    ///
    /// The view is the chunk's forward-only projection read position: every delta
    /// is applied to it as it is reduced, so a later operation in this transaction
    /// reads the state an earlier one established (ADR-105 D4). Every substrate
    /// lookup goes through the chunk connection the substrate holds (the
    /// chunk-atomicity invariant).
    ///
    /// `configuration_deltas` are the transaction's already-reduced configuration
    /// effects: they advance the view at their own positions, never ahead of them,
    /// so a same-transaction upgrade is observed by the operations that follow it
    /// and not by the ones that precede it.
    ///
    /// # Errors
    ///
    /// Returns [`ProcessTxError`] on any parse / substrate / processor / ray-math
    /// failure, or [`ProcessTxError::InvalidOperation`] when an `Operation` reaches
    /// the dispatch missing a field the parser guarantees.
    pub(crate) fn reduce_transaction(
        &mut self,
        evidence: &TransactionEvidence,
        configuration_deltas: &[CanonicalDelta],
    ) -> Result<TransactionReduction, ProcessTxError> {
        let mut parser = TransactionOperationsParser::new(
            self.market.market_id,
            self.market.chain_id,
            self.market.pool_address,
            self.market.gho_token_address,
            self.market.gho_vtoken_address,
            &mut *self.substrate,
        )?;
        let tx_logs: Vec<&Log> = evidence.logs();
        let parsed = parser.parse_evidence(evidence, evidence.tx().hash().0)?;
        // The GHO-discount context is one scan of the transaction's logs (the
        // `DISCOUNT_PERCENT_UPDATED` map + the `DEFICIT_CREATED` bad-debt set)
        // over the orchestrator's pre-fetched discount snapshot.
        let gho_ctx = GhoDiscountContext::new(
            &tx_logs,
            self.discounts,
            self.market.gho_vtoken_address,
            self.market.pool_address,
        )?;
        // The per-tx liquidation-pattern context (the port of
        // `_preprocess_liquidation_aggregates` → `detect_liquidation_patterns`)
        // drives the COMBINED_BURN aggregated-burn + Mint-skip behavior: N
        // liquidations of one `(user, debt_v_token)` share one burn.
        self.build_liquidation_patterns(&parsed.operations)?;
        // Sort the parsed operations by pool_event logIndex (or the minimum
        // scaled_event log_index for the no-pool-event appends — InterestAccrual /
        // MintToTreasury) — the order the DB rows are stamped in.
        let mut sorted_ops: Vec<(&Operation, u64)> = Vec::with_capacity(parsed.operations.len());
        for op in &parsed.operations {
            sorted_ops.push((op, operation_sort_key(op)?));
        }
        sorted_ops.sort_by_key(|(_, position)| *position);
        let mut next_configuration = 0;
        for (op, position) in &sorted_ops {
            let position = *position;
            self.begin_operation(position)?;
            while let Some(delta) = configuration_deltas.get(next_configuration) {
                if delta.source().index() > position {
                    break;
                }
                self.advance_view(delta)?;
                next_configuration += 1;
            }
            self.dispatch_operation(op, &gho_ctx)?;
        }
        for delta in &configuration_deltas[next_configuration..] {
            self.advance_view(delta)?;
        }
        Ok(self.take_reduction())
    }

    /// Open the operation reduction unit anchored at `position`, the position the
    /// operation's own event (or minimum leg) names.
    fn begin_operation(&mut self, position: u64) -> Result<(), ProcessTxError> {
        let tx = self.sink.tx;
        self.sink.begin_operation(LogRef::new(tx, position))
    }

    /// Advance the view by a delta this reducer did not emit (a configuration
    /// delta of the same transaction) so the operations after its position read
    /// the state it established.
    fn advance_view(&mut self, delta: &CanonicalDelta) -> Result<(), ProcessTxError> {
        self.sink.advance_view(delta)
    }

    /// The preceding state a reduction reads: the view's advanced state when it
    /// holds one, else the resolved substrate state (which seeds the view).
    fn position_facts(
        &mut self,
        subject: PositionSubject,
    ) -> Result<PositionState, ProcessTxError> {
        self.sink.position_facts(self.substrate, subject)
    }

    /// Emit one resolved delta through the view interleave: resolve its preceding
    /// state, reduce it, apply it to the view, and record it for persistence.
    fn emit(&mut self, resolved: ResolvedDelta) -> Result<(), ProcessTxError> {
        self.sink.emit(self.substrate, resolved)
    }

    /// Emit one GHO refresh trigger: the journaled signal at its exact position
    /// and the follow-up resolution that carries the triggering effect's index.
    fn emit_refresh(&mut self, trigger: RefreshTrigger) -> Result<(), ProcessTxError> {
        self.sink.emit_refresh(self.substrate, trigger)
    }

    fn take_reduction(&mut self) -> TransactionReduction {
        TransactionReduction {
            deltas: std::mem::take(&mut self.sink.deltas),
            requests: std::mem::take(&mut self.sink.requests),
        }
    }

    #[cfg(test)]
    pub(crate) fn deltas(&self) -> &[CanonicalDelta] {
        self.sink.deltas()
    }

    #[cfg(test)]
    pub(crate) fn view(&self) -> &ProjectionView {
        self.sink.view()
    }
}

impl OperationReducer<'_> {
    /// Build the per-tx liquidation-pattern context. Groups the tx's liquidation
    /// ops by
    /// `(user, debt_v_token)`, attaches the matched debt burns (by vToken emitter
    /// address), and computes the SINGLE / `COMBINED_BURN` / `SEPARATE_BURNS` pattern
    /// per group.
    ///
    /// The `debt_v_token` for each `LiquidationCall` is resolved from the call's
    /// indexed `debtAsset` (topic 2) via the asset substrate (underlying → vToken
    /// mirrors `_get_v_token_for_asset`). The matched burns' `debt_v_token` is
    /// their vToken emitter (`ev.token_address`), which equals the
    /// `LiquidationCall`'s resolved vToken — so burns attach to the same group.
    ///
    /// Non-liquidation ops are skipped. A liquidation op whose anchor lacks its
    /// four indexed topics, whose debt reserve the seed cannot resolve, or whose
    /// asset row carries an unparseable vToken address refuses the transaction
    /// instead of degrading to the per-op path, because a silently skipped
    /// aggregation would dispatch N liquidations where the chain emitted one
    /// aggregated burn (ADR-105 D4).
    ///
    /// # Errors
    ///
    /// A missing seed fact refuses with the typed incomplete-seed error; a
    /// malformed anchor or asset row refuses as an invalid operation or a
    /// decode error naming the row.
    pub(super) fn build_liquidation_patterns(
        &mut self,
        operations: &[Operation<'_>],
    ) -> Result<(), ProcessTxError> {
        let mut ctx = LiquidationPatternContext::default();
        // 1. Group liquidations by (user, debt_v_token); record each call's
        //    `(operation_id, debt_to_cover, pool_event_log_index)`.
        for op in operations {
            if !matches!(
                op.operation_type,
                OperationType::Liquidation | OperationType::GhoLiquidation
            ) {
                continue;
            }
            let Some(pool_event) = op.pool_event else {
                return Err(ProcessTxError::InvalidOperation(format!(
                    "liquidation op {:?} has no pool_event (LiquidationCall missing)",
                    op.operation_type
                )));
            };
            let topics = pool_event.topics();
            if topics.len() < 4 {
                return Err(ProcessTxError::InvalidOperation(format!(
                    "liquidation op {:?} carries {} topics (need 4 indexed LiquidationCall topics)",
                    op.operation_type,
                    topics.len()
                )));
            }
            let user = Address::from_word(topics[3]);
            let debt_asset = Address::from_word(topics[2]);
            let debt_hex = addr_to_hex(debt_asset);
            let Some(row) = self.substrate.lookup_asset_row("underlying", &debt_hex)? else {
                return Err(ProcessTxError::Substrate(degenbot_db::DbError::Decode(
                    format!(
                        "no underlying asset for liquidation debt asset {debt_hex} in market {}",
                        self.market.market_id
                    ),
                )));
            };
            let Some(v_token) = parse_address(&row.v_token_address) else {
                return Err(ProcessTxError::Substrate(degenbot_db::DbError::Decode(
                    format!(
                        "asset id={} v_token_address {:?} does not parse as an address",
                        row.id, row.v_token_address
                    ),
                )));
            };
            let key = (user, v_token);
            let group = ctx.groups.entry(key).or_default();
            let Some(debt_to_cover) = op.debt_to_cover else {
                return Err(ProcessTxError::InvalidOperation(format!(
                    "liquidation op {} ({:?}) carries no debt_to_cover (LiquidationCall debtToCover missing)",
                    op.operation_id, op.operation_type
                )));
            };
            group
                .liquidations
                .push((op.operation_id, debt_to_cover, log_idx_value(pool_event)?));
            // 2. Attach the debt movements carried by THIS op's `scaled_events`
            //    (the parser already matched them via `collect_debt_movements`;
            //    the movement's vToken emitter IS the group's `debt_v_token`).
            //    SKIP a movement whose `(user, v_token)` key is NOT already an
            //    existing liquidation group. This is critical: a standalone
            //    (non-liquidation) repay burn, or a movement whose vToken doesn't
            //    match the LC's debt vToken, must NOT create a spurious
            //    0-liquidation group — such a group classifies as `CombinedBurn`
            //    with `total_debt_to_cover() == 0`, and `dispatch_liquidation`'s
            //    COMBINED_BURN override would size the movement by 0 (the GHO
            //    debt-burn zeroing bug). Dedup by log_index — the per-op iteration
            //    can only ever see each movement once (the parser attaches it to a
            //    single op).
            for ev in &op.scaled_events {
                if ev.is_debt_movement() {
                    let movement_key = (ev.user_address, ev.token_address);
                    let Some(g) = ctx.groups.get_mut(&movement_key) else {
                        continue;
                    };
                    if !g.debt_movements.iter().any(|(li, _)| *li == ev.log_index) {
                        g.debt_movements.push((ev.log_index, ev.amount));
                    }
                }
            }
        }
        // 3. Detect the pattern per group (`LiquidationGroup::detect_pattern`).
        for (key, group) in &ctx.groups {
            ctx.patterns.insert(*key, group.detect_pattern());
        }
        self.liq_patterns = ctx;
        Ok(())
    }

    /// Dispatch a single Operation's scaled-token events → [`CanonicalDelta`]s —
    /// the per-event-type dispatch loop.
    pub(super) fn dispatch_operation(
        &mut self,
        op: &Operation<'_>,
        gho_ctx: &GhoDiscountContext<'_>,
    ) -> Result<(), ProcessTxError> {
        match op.operation_type {
            OperationType::Supply
            | OperationType::Withdraw
            | OperationType::Borrow
            | OperationType::Repay
            | OperationType::RepayWithAtokens => self.dispatch_standard(op),
            OperationType::BalanceTransfer => self.dispatch_balance_transfer(op),
            // Standalone interest accrual (amount == balance_increase). Delta = 0
            // (only the index updates — the apply fn reconciles `last_index`).
            // The Operation carries the scaled events; pass them through as
            // zero-delta mints/burns so the position's `last_index` advances.
            OperationType::InterestAccrual => self.dispatch_interest_accrual(op, gho_ctx),
            OperationType::Liquidation => self.dispatch_liquidation(op, gho_ctx),
            OperationType::GhoLiquidation => self.dispatch_gho_liquidation(op, gho_ctx),
            OperationType::GhoBorrow | OperationType::GhoRepay | OperationType::GhoFlashLoan => {
                self.dispatch_gho_standard(op, gho_ctx)
            }
            OperationType::DeficitCoverage => self.dispatch_deficit_coverage(op),
            OperationType::MintToTreasury => self.dispatch_mint_to_treasury(op),
            OperationType::StkAaveTransfer => {
                // Pre-processed by the orchestrator (the stkAAVE transfers run
                // BEFORE GHO operations for the discount computation); no apply
                // here. The orchestrator constructs `ConfigurationEffect::StkAaveStaked`
                // / `StkAaveRedeem` directly from the decoded ERC20 Transfer.
                Ok(())
            }
            OperationType::Unknown => {
                // DEFICIT_CREATED stays UNKNOWN to avoid interfering with
                // liquidation processing downstream — no apply, no event.
                Ok(())
            }
        }
    }

    /// Dispatch the 5 standard pool-event operations (Supply/Withdraw/Borrow/
    /// Repay/RepayWithAtokens). Each Operation's `scaled_events` carry the matched
    /// aToken/vToken Mint/Burn events; the Pool event's `data` word 0 is the
    /// `raw_amount` (supplyAmount/withdrawAmount/borrowAmount/repayAmount).
    pub(super) fn dispatch_standard(&mut self, op: &Operation<'_>) -> Result<(), ProcessTxError> {
        let pool_event = op.pool_event.ok_or_else(|| {
            ProcessTxError::InvalidOperation(format!(
                "standard op {:?} has no pool_event — enricher cannot extract raw_amount",
                op.operation_type
            ))
        })?;
        // Sort scaled_events by logIndex (mirror of `_process_operation`).
        let mut scaled: Vec<&ScaledTokenEvent> = op.scaled_events.iter().collect();
        scaled.sort_by_key(|e| e.log_index);
        for ev in &scaled {
            // Use the per-event-type raw-amount extractor (the standard path
            // resolves to word 0; the liquidation path, handled in
            // `dispatch_liquidation`, resolves per event type).
            let ev_raw = extract_raw_amount_for_event(pool_event, ev, op)?;
            let resolved = self.build_scaled_event_chunk_event(ev, op, ev_raw, None)?;
            self.emit(resolved)?;
        }
        Ok(())
    }

    /// Reduce a single scaled-token event into a resolved delta (the
    /// Mint-exceeds → Burn edge + the standard Mint/Burn/Transfer paths). The
    /// `raw_amount` is the Pool event's amount (the enricher's `raw_amount`);
    /// the `scaled_amount` is computed as `ray_div(raw_amount, index,
    /// strategy)` from the Pool word — never `scaled_amount: None`, which would
    /// let the processor recompute from `value ± balance_increase`.
    #[expect(clippy::too_many_lines)]
    fn build_scaled_event_chunk_event(
        &mut self,
        ev: &ScaledTokenEvent,
        op: &Operation<'_>,
        raw_amount: U256,
        paired_index: Option<U256>,
    ) -> Result<ResolvedDelta, ProcessTxError> {
        let missing_field = |field: &str| {
            ProcessTxError::InvalidOperation(format!(
                "{field} missing on {:?} event at log {}",
                ev.event_type, ev.log_index
            ))
        };
        let market_id = self.market.market_id;
        // Resolve the emitter's AssetRow (id + revisions + sibling addresses).
        let token_addr_str = addr_to_hex(ev.token_address);
        let token_type = match ev.event_type {
            ScaledTokenEventType::CollateralMint
            | ScaledTokenEventType::CollateralBurn
            | ScaledTokenEventType::CollateralTransfer
            | ScaledTokenEventType::Erc20CollateralTransfer => "a_token",
            ScaledTokenEventType::DebtMint
            | ScaledTokenEventType::DebtBurn
            | ScaledTokenEventType::DebtTransfer
            | ScaledTokenEventType::GhoDebtMint
            | ScaledTokenEventType::GhoDebtBurn
            | ScaledTokenEventType::GhoDebtTransfer => "v_token",
            _ => {
                return Err(ProcessTxError::InvalidOperation(format!(
                    "non-scaled-token event_type {:?} in standard op",
                    ev.event_type
                )));
            }
        };
        let asset = self
            .substrate
            .lookup_asset_row(token_type, &token_addr_str)?
            .ok_or_else(|| {
                ProcessTxError::Substrate(degenbot_db::DbError::Decode(format!(
                    "no asset for token {token_addr_str} ({token_type}) in market {market_id}"
                )))
            })?;

        // Per-event diagnostic trace: emits the dispatch inputs so the
        // Mint-vs-Burn variant and the enriched `raw_amount` (`value`,
        // `balance_increase`, `index`) can be compared per event, keyed by
        // `log_index` to the per-tx balance trace.
        degenbot_core::diag!(
            domain = aave,
            li = ev.log_index,
            op = ?op.operation_type,
            ev = ?ev.event_type,
            user = %alloy::hex::encode(ev.user_address),
            raw = %raw_amount,
            value = %ev.amount,
            balinc = ?ev.balance_increase,
            idx = ?ev.index,
            "AAVE-EVTRACE"
        );

        // The processor only stamps the delta's sign — the rounding arrives in the
        // enriched `scaled_amount` each arm below computes from the token
        // revision's TokenMath row — so the side is the whole difference.
        let (position, processor) = if token_type == "a_token" {
            (
                ScaledTokenPosition::Collateral,
                ScaledTokenProcessor::collateral(),
            )
        } else {
            (ScaledTokenPosition::Debt, ScaledTokenProcessor::debt())
        };
        // The generation the movement's rounding row belongs to (ADR-105 D6): the
        // reserve leg's own revision, resolved from the asset row the event's
        // emitter classified.
        let generation = scaled_token_generation(
            asset.id,
            position,
            if token_type == "a_token" {
                asset.a_token_revision
            } else {
                asset.v_token_revision
            },
        );
        let subject = |position_id| PositionSubject {
            position,
            position_id,
        };

        match ev.event_type {
            ScaledTokenEventType::CollateralMint
            | ScaledTokenEventType::DebtMint
            | ScaledTokenEventType::GhoDebtMint => {
                let balance_increase = ev
                    .balance_increase
                    .ok_or_else(|| missing_field("balance_increase"))?;
                let index = ev.index.ok_or_else(|| missing_field("index"))?;
                // DEBT-REPAY interest-exceeds edge: a `DebtMint` event inside a
                // `Repay`/`RepayWithAtokens` op where accrued interest >
                // repayAmount — the vToken contract emits a Mint whose NET effect
                // is burning the scaled repayment amount (Aave V3 `_burnScaled`:
                // the Mint-of-the-payed-interest falsifies the simple `value <
                // balance_increase` reading). The dispatch does NOT route this
                // through `process_mint_event`: it decodes `repayAmount` from the
                // Repay pool event, computes the burn's scaled amount as
                // `ray_div_floor(repayAmount, index)` for V4/V5, and dispatches a
                // `DebtBurn` sized by that value. The Pool word is the amount
                // that couples to chain, because the event's own `value` is rounded
                // relative to `balance_increase - repayAmount` by ±1 wei — at block
                // 23_093_579 (`repayAmount = 10_000_000`, `balance_increase =
                // 461_000_000`, Mint `value = 451_000_001`) `balance_increase -
                // value` floor-divides to 8_437_165 where the Pool word floor-divides
                // to 8_437_166; one wei per repay accumulates until the final full
                // repay underflows the scaled balance.
                let is_debt_repay_mint_edge = token_type == "v_token"
                    && matches!(ev.event_type, ScaledTokenEventType::DebtMint)
                    && matches!(
                        op.operation_type,
                        OperationType::Repay
                            | OperationType::RepayWithAtokens
                            | OperationType::Liquidation
                            | OperationType::GhoLiquidation
                            | OperationType::GhoRepay
                    )
                    && ev.amount < balance_increase;
                // The interest-exceeds edge for aToken: a WITHDRAW, a
                // REPAY_WITH_ATOKENS or a liquidation where
                // `amount < balance_increase` — the Mint is emitted as an effective
                // Burn, sized by the Pool's own word for that operation.
                let is_collateral_interest_exceeds_edge = matches!(
                    op.operation_type,
                    OperationType::Withdraw
                        | OperationType::RepayWithAtokens
                        | OperationType::Liquidation
                        | OperationType::GhoLiquidation
                ) && ev.amount < balance_increase;
                if is_debt_repay_mint_edge {
                    // Treat the Mint as a DebtBurn, sized by the Pool word: the
                    // enriched `scaled_amount = ray_div(raw_amount, index, FLOOR)` —
                    // the burn rides the Pool word.
                    //
                    // `enricher_debt_burn(v_token_revision)` is the on-chain
                    // TokenMath row for the burn leg (`ray_div_floor` at rev ≥ 4);
                    // rev ≤ 3 divides `HALF_UP` (`HalfUpRoundingMath`).
                    let scaled_amount = ray_div(
                        raw_amount,
                        index,
                        enricher_debt_burn(asset.v_token_revision).into(),
                    )?;
                    let event_data = ScaledTokenEventData {
                        value: ev.amount,
                        balance_increase,
                        index,
                        scaled_amount: Some(scaled_amount),
                    };
                    let result = processor.process_debt_burn(&event_data, None)?;
                    let position_id =
                        self.resolve_position_id(position, ev.user_address, asset.id)?;
                    Ok(ResolvedDelta {
                        effect: DeltaEffect::ScaledBalance {
                            subject: subject(position_id),
                            balance_delta: result.balance_delta,
                            index: result.new_index,
                        },
                        generation,
                        log_index: ev.log_index,
                    })
                } else if is_collateral_interest_exceeds_edge {
                    // Treat the Mint as a Burn, sized by the Pool word through the
                    // COLLATERAL BURN TokenMath row (`enricher_collateral_burn` =
                    // `ExplicitRoundingMath.get_collateral_burn_scaled_amount =
                    // ray_div_ceil`, rev ≥ 4). The enriched amount rides the event
                    // datum, which is the burn path's precedence too: this route and
                    // the `CollateralBurn` route below compute the identical delta,
                    // so the `scaled_delta` argument stays `None` here.
                    let scaled_amount = ray_div(
                        raw_amount,
                        index,
                        enricher_collateral_burn(asset.a_token_revision).into(),
                    )?;
                    let event_data = ScaledTokenEventData {
                        value: ev.amount,
                        balance_increase,
                        index,
                        scaled_amount: Some(scaled_amount),
                    };
                    let result = processor.process_collateral_burn(&event_data, None)?;
                    let position_id =
                        self.resolve_position_id(position, ev.user_address, asset.id)?;
                    Ok(ResolvedDelta {
                        effect: DeltaEffect::ScaledBalance {
                            subject: subject(position_id),
                            balance_delta: result.balance_delta,
                            index: result.new_index,
                        },
                        generation,
                        log_index: ev.log_index,
                    })
                } else {
                    // Standard mint path: aToken → `process_collateral_mint`,
                    // vToken → `process_debt_mint`.
                    //
                    // The rounding is the token revision's on-chain TokenMath row.
                    // The collateral-mint row is FLOOR at rev ≥ 4 (Pool rev_9
                    // `getATokenMintScaledAmount = rayDivFloor`), so a shared
                    // mint/burn `HALF_UP` division lands +1 wei above chain whenever
                    // `(raw_amount * RAY) % index > index // 2`.
                    let enricher_mode = if token_type == "v_token" {
                        enricher_debt_mint(asset.v_token_revision)
                    } else {
                        enricher_collateral_mint(asset.a_token_revision)
                    };
                    let scaled_amount = ray_div(raw_amount, index, enricher_mode.into())?;
                    let event_data = ScaledTokenEventData {
                        value: ev.amount,
                        balance_increase,
                        index,
                        scaled_amount: Some(scaled_amount),
                    };
                    let result = if token_type == "v_token" {
                        processor.process_debt_mint(&event_data)
                    } else {
                        processor.process_collateral_mint(&event_data)
                    }?;
                    let position_id =
                        self.resolve_position_id(position, ev.user_address, asset.id)?;
                    Ok(ResolvedDelta {
                        effect: DeltaEffect::ScaledBalance {
                            subject: subject(position_id),
                            balance_delta: result.balance_delta,
                            index: result.new_index,
                        },
                        generation,
                        log_index: ev.log_index,
                    })
                }
            }
            ScaledTokenEventType::CollateralBurn
            | ScaledTokenEventType::DebtBurn
            | ScaledTokenEventType::GhoDebtBurn => {
                let balance_increase = ev
                    .balance_increase
                    .ok_or_else(|| missing_field("balance_increase"))?;
                let index = ev.index.ok_or_else(|| missing_field("index"))?;
                // Each side negates the enriched amount, so the arm only selects
                // which TokenMath row computed it: the debt-burn row divides FLOOR
                // (`get_debt_burn_scaled_amount`) and the collateral-burn row CEIL
                // (`get_collateral_burn_scaled_amount`) at rev ≥ 4; both divide
                // `HALF_UP` below that.
                let enricher_mode = if token_type == "v_token" {
                    enricher_debt_burn(asset.v_token_revision)
                } else {
                    enricher_collateral_burn(asset.a_token_revision)
                };
                let scaled_amount = ray_div(raw_amount, index, enricher_mode.into())?;
                let event_data = ScaledTokenEventData {
                    value: ev.amount,
                    balance_increase,
                    index,
                    scaled_amount: Some(scaled_amount),
                };
                let result = if token_type == "v_token" {
                    // The enriched amount is the Pool word — `debtToCover` for a
                    // `LiquidationCall`, `repayAmount` for a `Repay` — divided by the
                    // debt-burn row. It rides the event, so
                    // every dispatch path (standard repay, non-bad-debt liquidation,
                    // deficit coverage, balance transfer, interest accrual) reaches
                    // the processor with one precedence, and no operation type can
                    // route an event to a `value + balance_increase` recompute.
                    processor.process_debt_burn(&event_data, None)
                } else {
                    processor.process_collateral_burn(&event_data, None)
                }?;
                let position_id = self.resolve_position_id(position, ev.user_address, asset.id)?;
                Ok(ResolvedDelta {
                    effect: DeltaEffect::ScaledBalance {
                        subject: subject(position_id),
                        balance_delta: result.balance_delta,
                        index: result.new_index,
                    },
                    generation,
                    log_index: ev.log_index,
                })
            }
            ScaledTokenEventType::CollateralTransfer
            | ScaledTokenEventType::Erc20CollateralTransfer => {
                // The aToken BalanceTransfer (collateral moved between users).
                // The `from` position is always resolved — the SENDER side is
                // written unconditionally (this matches the 2
                // pre-existing 0-address collateral rows on 0x83F2 / 0xD533 in
                // the recorded gold + Rust). The `to` position is resolved ONLY
                // when `to_addr != ZERO_ADDRESS` (the recorded-gold guard skips
                // the recipient leg for a zero target). Burn-to-zero legs
                // (`Transfer(from=user, to=0x0, amount)` = dust from a direct
                // aToken `transfer()` drop to the burn address) must NOT create
                // a 0x0 collateral row.
                let from_addr = ev
                    .from_address
                    .ok_or_else(|| missing_field("from_address"))?;
                let to_addr = ev
                    .target_address
                    .ok_or_else(|| missing_field("target_address"))?;
                let index = ev
                    .index
                    .or(paired_index)
                    .ok_or_else(|| missing_field("index"))?;
                let from_position_id =
                    self.resolve_position_id(ScaledTokenPosition::Collateral, from_addr, asset.id)?;
                let to_position_id = if to_addr == Address::ZERO {
                    None
                } else {
                    Some(self.resolve_position_id(
                        ScaledTokenPosition::Collateral,
                        to_addr,
                        asset.id,
                    )?)
                };
                Ok(ResolvedDelta {
                    effect: DeltaEffect::ScaledTransfer {
                        from: subject(from_position_id),
                        to: to_position_id.map(subject),
                        scaled_amount: ev.amount,
                        index,
                    },
                    generation,
                    log_index: ev.log_index,
                })
            }
            _ => Err(ProcessTxError::InvalidOperation(format!(
                "event_type {:?} not handled in standard op",
                ev.event_type
            ))),
        }
    }

    /// Dispatch a standalone `BalanceTransfer` operation (no Pool event). The
    /// scaled event in `op.scaled_events` is the ERC20 `Transfer` (no index).
    /// Paired `BalanceTransfer` event(s) on `op.balance_transfer_events` carry
    /// the SCALED balance being moved (+ the liquidity index) — those are the
    /// authoritative inputs for credit/debit + `last_index` advancement
    /// The BT's SCALED amount and index are the only valid inputs: dispatching
    /// the ERC20's UNDERLYING amount with `transfer_index=0` debits more than the
    /// credited scaled balance whenever the liquidity index is not 1, and the
    /// uint128-negative guard rejects it.
    pub(super) fn dispatch_balance_transfer(
        &mut self,
        op: &Operation<'_>,
    ) -> Result<(), ProcessTxError> {
        let mut scaled: Vec<&ScaledTokenEvent> = op.scaled_events.iter().collect();
        scaled.sort_by_key(|e| e.log_index);
        for ev in &scaled {
            // Find the paired BalanceTransfer event for this ERC20 transfer
            // (matched by token address + from + to — mirrors
            // `_match_paired_balance_transfer`). `create_transfer_operations` pairs
            // at most one BT per ERC20, so the first match wins.
            let from_addr = ev.from_address.ok_or_else(|| {
                ProcessTxError::InvalidOperation(format!(
                    "standalone BalanceTransfer op {} log {} carries no from_address",
                    op.operation_id, ev.log_index
                ))
            })?;
            let to_addr = ev.target_address.ok_or_else(|| {
                ProcessTxError::InvalidOperation(format!(
                    "standalone BalanceTransfer op {} log {} carries no target_address",
                    op.operation_id, ev.log_index
                ))
            })?;
            let bt_pair = op.balance_transfer_events.iter().find_map(|bt_log| {
                match decode_balance_transfer_log(bt_log) {
                    Some((bt_from, bt_to, bt_token, bt_value, bt_index))
                        if bt_token == ev.token_address
                            && bt_from == from_addr
                            && bt_to == to_addr =>
                    {
                        Some((bt_value, bt_index))
                    }
                    _ => None,
                }
            });
            let Some((scaled_amount, index)) = bt_pair else {
                return Err(ProcessTxError::InvalidOperation(format!(
                    "standalone BalanceTransfer op {} carries ERC20 transfer log {} with no paired BalanceTransfer event",
                    op.operation_id, ev.log_index
                )));
            };
            let raw_amount = ev.amount;
            let resolved = self.build_scaled_event_chunk_event(ev, op, raw_amount, Some(index))?;
            let resolved = override_transfer_with_paired_bt(resolved, scaled_amount, index);
            self.emit(resolved)?;
        }
        Ok(())
    }

    /// Dispatch an `InterestAccrual` operation (amount == `balance_increase` →
    /// delta = 0; only the position's `last_index` advances). The enricher passes
    /// `scaled_amount: Some(0)` (the accrued-interest-only path — the balance
    /// doesn't change, but the index does).
    pub(super) fn dispatch_interest_accrual(
        &mut self,
        op: &Operation<'_>,
        gho_ctx: &GhoDiscountContext<'_>,
    ) -> Result<(), ProcessTxError> {
        let market_id = self.market.market_id;
        // ALL GHO vToken Mints — including interest accrual + the
        // discount "dust mints" — route through the GHO discount processor.
        // The per-event dispatch does NOT branch on operation_type (only on
        // event_type). So a
        // `GhoDebtMint` inside an `InterestAccrual` op takes the SAME path as one
        // inside a `GhoBorrow` op.
        let mut scaled: Vec<&ScaledTokenEvent> = op.scaled_events.iter().collect();
        scaled.sort_by_key(|e| e.log_index);
        for ev in &scaled {
            let is_gho = self
                .market
                .gho_vtoken_address
                .is_some_and(|addr| addr == ev.token_address)
                || matches!(
                    ev.event_type,
                    ScaledTokenEventType::GhoDebtMint
                        | ScaledTokenEventType::GhoDebtBurn
                        | ScaledTokenEventType::GhoDebtTransfer
                );
            if is_gho {
                // Interest accrual does not change the scaled balance, so the
                // interest-accrual enricher sets `scaled_amount = 0` for ALL
                // events. This matters for the
                // BORROW branch of `process_gho_debt_mint` (hit by dust mints where
                // `balance_increase == 0 < value`): V5+ uses `scaled_amount` there,
                // so it MUST be 0 (NOT `ray_div(raw_amount, index)`
                // which `build_gho_chunk_event` would compute for pool-event ops).
                // The discount math (delta for V1-V3 / pure-interest-accrual) is
                // verified byte-exact vs the Python gold at 18M.
                let (resolved, refresh) =
                    self.build_gho_chunk_event(ev, op, op.pool_event, Some(U256::ZERO), gho_ctx)?;
                self.emit(resolved)?;
                if let Some(refresh) = refresh {
                    self.emit_refresh(refresh)?;
                }
                continue;
            }
            let token_addr_str = addr_to_hex(ev.token_address);
            let token_type = match ev.event_type {
                ScaledTokenEventType::CollateralMint | ScaledTokenEventType::CollateralBurn => {
                    "a_token"
                }
                ScaledTokenEventType::DebtMint | ScaledTokenEventType::DebtBurn => "v_token",
                _ => {
                    return Err(ProcessTxError::InvalidOperation(format!(
                        "interest-accrual event_type {:?}",
                        ev.event_type
                    )));
                }
            };
            let asset = self
                .substrate
                .lookup_asset_row(token_type, &token_addr_str)?
                .ok_or_else(|| {
                    ProcessTxError::Substrate(degenbot_db::DbError::Decode(format!(
                        "no asset for token {token_addr_str} ({token_type}) in market {market_id}"
                    )))
                })?;
            let index = required_index(ev, "interest accrual")?;
            let balance_increase = required_balance_increase(ev, "interest accrual")?;
            let event_data = ScaledTokenEventData {
                value: ev.amount,
                balance_increase,
                index,
                scaled_amount: Some(U256::ZERO), // interest-only → delta 0
            };
            let (position, result) = if token_type == "a_token" {
                let r = ScaledTokenProcessor::collateral().process_collateral_mint(&event_data)?;
                (ScaledTokenPosition::Collateral, r)
            } else {
                let r = ScaledTokenProcessor::debt().process_debt_mint(&event_data)?;
                (ScaledTokenPosition::Debt, r)
            };
            let position_id = self.resolve_position_id(position, ev.user_address, asset.id)?;
            self.emit(ResolvedDelta {
                effect: DeltaEffect::ScaledBalance {
                    subject: PositionSubject {
                        position,
                        position_id,
                    },
                    balance_delta: result.balance_delta,
                    index: result.new_index,
                },
                generation: scaled_token_generation(
                    asset.id,
                    position,
                    if token_type == "a_token" {
                        asset.a_token_revision
                    } else {
                        asset.v_token_revision
                    },
                ),
                log_index: ev.log_index,
            })?;
        }
        Ok(())
    }
}

impl OperationReducer<'_> {
    /// Dispatch the GHO Borrow/Repay/FlashLoan operations. Mirrors the GHO branch
    /// of `_process_debt_mint_with_match` / `_process_debt_burn_with_match`. Each
    /// GHO scaled event is routed through the [`UnifiedGhoProcessor`] (NOT the
    /// standard `ScaledTokenProcessor::debt_*` — the GHO processor carries the
    /// discount surface + the V4-ROUNDING divergence). The `actual_repay_amount`
    /// is threaded through from a paired `Repay` pool event for `GhoRepay` (the
    /// 1-wei rounding-error avoidance param).
    fn dispatch_gho_standard(
        &mut self,
        op: &Operation<'_>,
        gho_ctx: &GhoDiscountContext<'_>,
    ) -> Result<(), ProcessTxError> {
        let pool_event = op.pool_event;
        let mut scaled: Vec<&ScaledTokenEvent> = op.scaled_events.iter().collect();
        scaled.sort_by_key(|e| e.log_index);
        for ev in &scaled {
            // Only GHO vToken events route through the GHO processor. Non-GHO
            // events (e.g. a paired collateral aToken event in a FlashLoan) fall
            // back to the standard builder.
            let is_gho = self
                .market
                .gho_vtoken_address
                .is_some_and(|addr| addr == ev.token_address)
                || matches!(
                    ev.event_type,
                    ScaledTokenEventType::GhoDebtMint
                        | ScaledTokenEventType::GhoDebtBurn
                        | ScaledTokenEventType::GhoDebtTransfer
                );
            if !is_gho {
                // A non-GHO scaled event within a GHO operation (e.g. the
                // collateral leg of a GHO FlashLoan) → standard builder.
                let raw = match pool_event {
                    Some(pool_event) => extract_pool_amount_word0(pool_event)?,
                    None => ev.amount,
                };
                let resolved = self.build_scaled_event_chunk_event(ev, op, raw, None)?;
                self.emit(resolved)?;
                continue;
            }
            let (resolved, refresh) =
                self.build_gho_chunk_event(ev, op, pool_event, None, gho_ctx)?;
            self.emit(resolved)?;
            if let Some(refresh) = refresh {
                self.emit_refresh(refresh)?;
            }
        }
        Ok(())
    }
    /// The single bad-debt reset owner shared by both liquidation dispatch paths:
    /// reduce the write-off and apply it to the view at once, so the reset's own
    /// position and the state a later same-transaction GHO event reads cannot
    /// diverge.
    fn emit_bad_debt_reset(
        &mut self,
        position_id: i64,
        new_index: U256,
        generation: GenerationRef,
        log_index: u64,
    ) -> Result<(), ProcessTxError> {
        self.emit(ResolvedDelta {
            effect: DeltaEffect::DebtPositionReset {
                position_id,
                index: new_index,
            },
            generation,
            log_index,
        })
    }

    /// Dispatch the GHO `LiquidationCall`: the collateral leg goes through the
    /// standard builder (aToken); each GHO debt report goes through
    /// [`UnifiedGhoProcessor`] sized from its own `LiquidationCall`'s
    /// `debtToCover` — a leg's interest-exceeds `Mint` is a movement like any
    /// `Burn` ([`ScaledTokenEvent::is_debt_movement`]), so the group states one
    /// report per leg.
    fn dispatch_gho_liquidation(
        &mut self,
        op: &Operation<'_>,
        gho_ctx: &GhoDiscountContext<'_>,
    ) -> Result<(), ProcessTxError> {
        let market_id = self.market.market_id;
        let pool_event = op.pool_event.ok_or_else(|| {
            ProcessTxError::InvalidOperation(format!(
                "GHO liquidation op {:?} has no pool_event (LiquidationCall missing)",
                op.operation_type
            ))
        })?;
        let mut scaled: Vec<&ScaledTokenEvent> = op.scaled_events.iter().collect();
        scaled.sort_by_key(|e| e.log_index);
        for ev in &scaled {
            let is_gho = self
                .market
                .gho_vtoken_address
                .is_some_and(|addr| addr == ev.token_address)
                || matches!(
                    ev.event_type,
                    ScaledTokenEventType::GhoDebtMint
                        | ScaledTokenEventType::GhoDebtBurn
                        | ScaledTokenEventType::GhoDebtTransfer
                );
            if is_gho {
                // The bad-debt check: a `DEFICIT_CREATED` event for the user in
                // this tx means the contract burned the ENTIRE remaining GHO debt
                // (not just `debtToCover`) → set the position balance to 0 + advance
                // `last_index`. The delta-based apply may be off by 1 wei here: the
                // contract zeroes a balance, the apply derives a delta.
                if gho_ctx.is_bad_debt(ev.user_address) {
                    let asset = self.lookup_gho_debt_asset(ev)?;
                    let position_id = self.resolve_position_id(
                        ScaledTokenPosition::Debt,
                        ev.user_address,
                        asset.id,
                    )?;
                    self.emit_bad_debt_reset(
                        position_id,
                        required_index(ev, "bad-debt reset")?,
                        scaled_token_generation(
                            asset.id,
                            ScaledTokenPosition::Debt,
                            asset.v_token_revision,
                        ),
                        ev.log_index,
                    )?;
                    continue;
                }
                let (resolved, refresh) =
                    self.build_gho_chunk_event(ev, op, Some(pool_event), None, gho_ctx)?;
                self.emit(resolved)?;
                if let Some(refresh) = refresh {
                    self.emit_refresh(refresh)?;
                }
            } else {
                // Non-GHO event within a GHO liquidation: either the aToken
                // collateral leg, OR a stranded non-GHO vToken `DebtBurn` (the
                // `is_gho` guard above excludes only the GHO vToken). A stranded
                // non-GHO debt burn whose user had a `DEFICIT_CREATED` in this tx
                // is a bad-debt write-off: the contract burns the ENTIRE remaining
                // debt, so reset the position to zero and advance `last_index`
                // before `build_scaled_event_chunk_event` can size a DebtBurn from
                // the enriched `debtToCover` sentinel.
                let is_debt = matches!(
                    ev.event_type,
                    ScaledTokenEventType::DebtBurn
                        | ScaledTokenEventType::DebtTransfer
                        | ScaledTokenEventType::Erc20DebtTransfer
                );
                if is_debt && gho_ctx.is_bad_debt(ev.user_address) {
                    let token_addr_str = addr_to_hex(ev.token_address);
                    let asset = self
                        .substrate
                        .lookup_asset_row("v_token", &token_addr_str)?
                        .ok_or_else(|| {
                            ProcessTxError::Substrate(degenbot_db::DbError::Decode(format!(
                                "no vToken asset for token {token_addr_str} in market {market_id}"
                            )))
                        })?;
                    let position_id = self.resolve_position_id(
                        ScaledTokenPosition::Debt,
                        ev.user_address,
                        asset.id,
                    )?;
                    self.emit_bad_debt_reset(
                        position_id,
                        required_index(ev, "bad-debt reset")?,
                        scaled_token_generation(
                            asset.id,
                            ScaledTokenPosition::Debt,
                            asset.v_token_revision,
                        ),
                        ev.log_index,
                    )?;
                    continue;
                }
                // The collateral leg (or a non-bad-debt stranded debt burn) →
                // standard builder.
                let ev_raw = extract_raw_amount_for_event(pool_event, ev, op)?;
                let resolved = self.build_scaled_event_chunk_event(ev, op, ev_raw, None)?;
                self.emit(resolved)?;
            }
        }
        Ok(())
    }
    /// Reduce a single GHO scaled-token event into a resolved delta via the
    /// [`UnifiedGhoProcessor`]. Mirrors the GHO branch of
    /// `_process_debt_mint_with_match` / `_process_debt_burn_with_match`. Resolves
    /// the effective discount + threads the `actual_repay_amount` (for `GhoRepay`),
    /// and reads the position's preceding state from the projection view — the
    /// state an earlier event in this transaction established.
    #[expect(clippy::too_many_lines)]
    fn build_gho_chunk_event(
        &mut self,
        ev: &ScaledTokenEvent,
        op: &Operation<'_>,
        pool_event: Option<&Log>,
        scaled_amount_override: Option<U256>,
        gho_ctx: &GhoDiscountContext<'_>,
    ) -> Result<(ResolvedDelta, Option<RefreshTrigger>), ProcessTxError> {
        let asset = self.lookup_gho_debt_asset(ev)?;
        let processor = UnifiedGhoProcessor::new(asset.v_token_revision);
        let balance_increase = required_balance_increase(ev, "GHO event")?;
        let index = required_index(ev, "GHO event")?;
        // The enricher's `scaled_amount`. For pool-event ops (Borrow/Repay/
        // Liquidation) `None` → compute `ray_div(raw_amount, index, strategy)`
        // (the strategy is the per-revision GHO mint/burn rounding). For
        // interest-accrual ops the caller passes `Some(0)` — Python's
        // interest-accrual enricher sets `scaled_amount = 0` always, + the BORROW
        // branch (dust mints) uses it for V5+.
        let scaled_amount = if let Some(s) = scaled_amount_override {
            Some(s)
        } else {
            let raw_amount = match pool_event {
                Some(pe) => extract_raw_amount_for_event(pe, ev, op)?,
                None => ev.amount,
            };
            let strat = crate::gho_processor::gho_strategy(asset.v_token_revision);
            // The rounding mode derives from the operation's shape, never from
            // the event magnitudes:
            //
            //   • GhoBorrow → the MINT strategy row (CEIL for V5)
            //   • GhoRepay → the BURN strategy row (FLOOR for V5)
            //   • the other GHO-carrying ops → event-type-based (MINT for
            //     GhoDebtMint, BURN for GhoDebtBurn)
            //
            // The heuristic
            // `if ev.amount >= balance_increase { MINT } else { BURN }` reads a GHO
            // REPAY (GhoDebtBurn) whose `Burn.value > Burn.balanceIncrease`
            // (typical when the user repays the principal, not just interest) as a
            // MINT, so it CEILs and burns 1 wei more than the FLOOR row per burn;
            // across several GHO Burns in one chunk that accumulates into a wei
            // underflow at the final full repay — the uint128-negative guard
            // blocks it.
            //
            // The deriving `ray_div` call uses the chosen
            // per-op per-event rounding mode. Note the dispatch_gho_liquidation
            // path already handles bad-debt via `DebtPositionReset` (before reaching
            // this compute).
            let rounding_mode = match op.operation_type {
                OperationType::GhoBorrow => strat.mint,
                OperationType::GhoRepay => strat.burn,
                _ => {
                    if ev.event_type == ScaledTokenEventType::GhoDebtMint {
                        strat.mint
                    } else {
                        strat.burn
                    }
                }
            };
            Some(ray_div(raw_amount, index, rounding_mode.into())?)
        };
        let event_data = ScaledTokenEventData {
            value: ev.amount,
            balance_increase,
            index,
            scaled_amount,
        };
        // Thread the leg's own repay amount from the Pool event that states it:
        // `Repay.amount` for a GhoRepay, `LiquidationCall.debtToCover` for a
        // GhoLiquidation leg. `_burnScaled` divides THAT amount at the debt-burn
        // rounding row and reports its `value` as a `ray_mul` of the quotient, so
        // a scaled repayment derived from the event's fields can sit one scaled
        // unit below what the contract burned.
        let actual_repay_amount = match op.operation_type {
            OperationType::GhoRepay | OperationType::GhoLiquidation => match pool_event {
                Some(pool_event) => Some(extract_pool_amount_word0(pool_event)?),
                None => None,
            },
            _ => None,
        };
        let position_id =
            self.resolve_position_id(ScaledTokenPosition::Debt, ev.user_address, asset.id)?;
        let subject = PositionSubject {
            position: ScaledTokenPosition::Debt,
            position_id,
        };
        let generation =
            scaled_token_generation(asset.id, ScaledTokenPosition::Debt, asset.v_token_revision);
        // Read the position's actual prev balance + last_index — the GHO
        // processor's `accrue_debt_on_action` + `get_discounted_balance` NEED
        // them to compute the discount-scaled amount (the standard
        // `ScaledTokenProcessor` does not — GHO is the exception). Mirrors the
        // Python's read of `debt_position.balance` / `.last_index`.
        //
        // THE INTERLEAVED READ POSITION:
        // when a single tx has multiple GHO events for the same position
        // (e.g., borrow + accrued-interest Mint + zero-noop Mint in the same
        // transaction), each event MUST read the running
        // `prev_balance` + `prev_index` — re-reading the pre-transaction state on
        // every event re-applies the `accrue_debt_on_action` `discount_scaled`
        // burn once per event, because `balance_increase` looks non-zero against a
        // stale `prev_index`. The view holds exactly the state the earlier events
        // of this transaction established (including a bad-debt reset's zeroed
        // balance), and the reduction below reads it.
        let (prev_balance, index_opt) = self.position_facts(subject)?;
        let prev_index = resolve_gho_prev_index(prev_balance, index_opt, index, position_id)?;
        let effective_discount =
            gho_ctx.effective_discount(ev.user_address, ev.log_index, asset.v_token_revision);
        let refresh = |position_id, index| RefreshTrigger {
            signal: ResolvedDelta {
                effect: DeltaEffect::GhoRefreshDiscount { position_id },
                generation,
                log_index: ev.log_index,
            },
            request: ResolutionRequest::RefreshGhoDiscount {
                source: LogRef::new(self.sink.tx, ev.log_index),
                position_id,
                index,
            },
        };

        let (resolved, refresh) = match ev.event_type {
            ScaledTokenEventType::GhoDebtMint => {
                let result = processor.process_gho_debt_mint(
                    &event_data,
                    prev_balance,
                    prev_index,
                    effective_discount,
                    actual_repay_amount,
                )?;
                let refresh = result
                    .should_refresh_discount
                    .then(|| refresh(position_id, result.new_index));
                let resolved = ResolvedDelta {
                    effect: DeltaEffect::ScaledBalance {
                        subject,
                        balance_delta: result.balance_delta,
                        index: result.new_index,
                    },
                    generation,
                    log_index: ev.log_index,
                };
                (resolved, refresh)
            }
            ScaledTokenEventType::GhoDebtBurn | ScaledTokenEventType::GhoDebtTransfer => {
                let result = processor.process_gho_debt_burn(
                    &event_data,
                    prev_balance,
                    prev_index,
                    effective_discount,
                )?;
                let refresh = result
                    .should_refresh_discount
                    .then(|| refresh(position_id, result.new_index));
                let resolved = ResolvedDelta {
                    effect: DeltaEffect::ScaledBalance {
                        subject,
                        balance_delta: result.balance_delta,
                        index: result.new_index,
                    },
                    generation,
                    log_index: ev.log_index,
                };
                (resolved, refresh)
            }
            _ => {
                return Err(ProcessTxError::InvalidOperation(format!(
                    "GHO event_type {:?} not a GHO debt event",
                    ev.event_type
                )));
            }
        };

        Ok((resolved, refresh))
    }

    /// Look up the GHO debt asset for a scaled event's emitter (the vToken).
    /// Returns the [`AssetRow`] (id + revisions + underlying address).
    fn lookup_gho_debt_asset(
        &mut self,
        ev: &ScaledTokenEvent,
    ) -> Result<degenbot_db::AssetRow, ProcessTxError> {
        let market_id = self.market.market_id;
        let token_addr_str = addr_to_hex(ev.token_address);
        self.substrate
            .lookup_asset_row("v_token", &token_addr_str)?
            .ok_or_else(|| {
                ProcessTxError::Substrate(degenbot_db::DbError::Decode(format!(
                    "no GHO vToken asset for token {token_addr_str} in market {market_id}"
                )))
            })
    }

    /// Dispatch the non-GHO `LiquidationCall`. Checks the bad-debt override FIRST:
    /// a `DEFICIT_CREATED` event for the user in this tx means the contract burned
    /// the ENTIRE remaining debt (`user_liquidation_count` is NOT consulted) → set
    /// the position balance to 0 + advance `last_index`. Else, the per-event-type
    /// raw-amount extractor (debt → word 0, collateral → word 1).
    ///
    /// The bad-debt reset applies to BOTH GHO and non-GHO debt burns: a GHO debt
    /// burn attached to a non-GHO `LiquidationCall` (via `collect_debt_movements`'
    /// single-liquidation "collect all burns" branch) never reaches
    /// `dispatch_gho_liquidation`, so the reset here is the only zeroing path.
    pub(super) fn dispatch_liquidation(
        &mut self,
        op: &Operation<'_>,
        gho_ctx: &GhoDiscountContext<'_>,
    ) -> Result<(), ProcessTxError> {
        let market_id = self.market.market_id;
        let pool_event = op.pool_event.ok_or_else(|| {
            ProcessTxError::InvalidOperation(format!(
                "liquidation op {:?} has no pool_event (LiquidationCall missing)",
                op.operation_type
            ))
        })?;
        let mut scaled: Vec<&ScaledTokenEvent> = op.scaled_events.iter().collect();
        scaled.sort_by_key(|e| e.log_index);
        for ev in &scaled {
            // The bad-debt check applies only to debt events (the collateral leg
            // is unaffected — bad-debt writes off the DEBT, not the collateral).
            // The bad-debt reset applies to every debt burn in a
            // Liquidation/GhoLiquidation op, including `GhoDebtBurn`: a GHO debt
            // burn attached to a NON-GHO LiquidationCall (the parser's
            // `collect_debt_movements` single-liquidation branch attaches ALL of
            // the user's debt burns) never reaches `dispatch_gho_liquidation`, so
            // omitting it here would size it from the non-GHO LiquidationCall's
            // `debtToCover` instead of resetting the position.
            let is_debt = matches!(
                ev.event_type,
                ScaledTokenEventType::DebtBurn
                    | ScaledTokenEventType::DebtTransfer
                    | ScaledTokenEventType::Erc20DebtTransfer
                    | ScaledTokenEventType::GhoDebtBurn
                    | ScaledTokenEventType::GhoDebtTransfer
            );
            if is_debt && gho_ctx.is_bad_debt(ev.user_address) {
                let token_addr_str = addr_to_hex(ev.token_address);
                let asset = self
                    .substrate
                    .lookup_asset_row("v_token", &token_addr_str)?
                    .ok_or_else(|| {
                        ProcessTxError::Substrate(degenbot_db::DbError::Decode(format!(
                            "no vToken asset for token {token_addr_str} in market {market_id}"
                        )))
                    })?;
                let position_id =
                    self.resolve_position_id(ScaledTokenPosition::Debt, ev.user_address, asset.id)?;
                self.emit_bad_debt_reset(
                    position_id,
                    required_index(ev, "bad-debt reset")?,
                    scaled_token_generation(
                        asset.id,
                        ScaledTokenPosition::Debt,
                        asset.v_token_revision,
                    ),
                    ev.log_index,
                )?;
                continue;
            }
            // The per-event-type raw-amount extractor resolves debt movement/transfer
            // → word 0, collateral burn/transfer → word 1.
            let ev_raw = extract_raw_amount_for_event(pool_event, ev, op)?;
            // `CombinedBurn` means the group emitted fewer debt movements than it
            // has legs, so its movements report the whole group rather than one
            // leg each: the chain's `_burnDebtTokens` runs once per leg, every leg
            // divides its OWN `debtToCover` at the debt-burn rounding row, and the
            // stored movement is the sum of those divisions. The group's first
            // movement therefore states one delta per leg, and every sibling
            // movement is a report of that same reduction — never a movement, and
            // never the carrier of another leg's word.
            if ev.is_debt_movement()
                && self
                    .liq_patterns
                    .get_pattern(ev.user_address, ev.token_address)
                    == Some(LiquidationPattern::CombinedBurn)
            {
                let (user, debt_v_token) = (ev.user_address, ev.token_address);
                if self.liq_patterns.is_processed(user, debt_v_token) {
                    continue;
                }
                let legs = self
                    .liq_patterns
                    .get_group(user, debt_v_token)
                    .map(|group| {
                        group
                            .liquidations
                            .iter()
                            .map(|&(_, debt_to_cover, _)| debt_to_cover)
                            .collect::<Vec<U256>>()
                    });
                if let Some(legs) = legs {
                    self.liq_patterns.mark_processed(user, debt_v_token);
                    for leg_raw in legs.into_iter().filter(|leg_raw| !leg_raw.is_zero()) {
                        let resolved =
                            self.build_scaled_event_chunk_event(ev, op, leg_raw, None)?;
                        self.emit(resolved)?;
                    }
                    continue;
                }
            }
            let resolved = self.build_scaled_event_chunk_event(ev, op, ev_raw, None)?;
            self.emit(resolved)?;
        }
        Ok(())
    }

    /// Dispatch the `DeficitCoverage` paired-event apply (Umbrella protocol):
    /// process transfer events first (credit the user's collateral position),
    /// then burn events (debit, including accrued interest). The burn's
    /// `scaled_amount` is computed directly from the burn's `amount` + `index` —
    /// the deficit-coverage burn includes interest accrued between the transfer
    /// + the burn within the same tx, so the enriched path must be skipped.
    pub(super) fn dispatch_deficit_coverage(
        &mut self,
        op: &Operation<'_>,
    ) -> Result<(), ProcessTxError> {
        let mut scaled: Vec<&ScaledTokenEvent> = op.scaled_events.iter().collect();
        scaled.sort_by_key(|e| e.log_index);
        // Two-pass: transfers first (credit), then burns (debit). The BT-variant
        // `CollateralTransfer` is in `op.balance_transfer_events` and is skipped;
        // only the unscaled ERC20 `Erc20CollateralTransfer` is processed, paired
        // with its `BalanceTransfer` log, using the BT's SCALED value — NOT the
        // unscaled ERC20 amount.
        //
        // The two transfer variants carry the same logical delta at different
        // scales (`CollateralTransfer` (BT, scaled value) +
        // `Erc20CollateralTransfer` (ERC20 Transfer, UNSCALED value)), so
        // dispatching both with `scaled_amount = ev.amount` applies
        // `unscaled + scaled` — when the unscaled amount exceeds the position's
        // scaled balance the uint128-negative guard fires (the balance is uint128
        // on-chain — see AToken.rev_1.sol:1714, linearity checked; this guard is
        // CORRECT).
        //
        // The dispatch:
        //   - SKIP the `CollateralTransfer` (BT) variant entirely (the BT log is
        //     also in `op.balance_transfer_events`, paired with the ERC20 Transfer
        //     that handles the delta).
        //   - For the `Erc20CollateralTransfer` event, pair with the BT log via
        //     `op.balance_transfer_events` (mirrors `dispatch_balance_transfer`'s
        //     `find_map` lookup — same matching `bt_token + bt_from + bt_to`),
        //     then `override_transfer_with_paired_bt` to override scaled_amount
        //     with the BT's scaled value + transfer_index with the BT's index.
        //   - The deficit-coverage Burn still goes through the burn path below.
        for ev in &scaled {
            if matches!(
                ev.event_type,
                ScaledTokenEventType::CollateralTransfer
                    | ScaledTokenEventType::Erc20CollateralTransfer
            ) {
                // The `CollateralTransfer` (BT) variant — it's already in
                // `op.balance_transfer_events` (the orchestrator's `create_deficit_coverage_operations`
                // inserts `bt_events` exactly from the BT-variant events). The
                // paired ERC20 Transfer handles the delta via the BT pair below.
                if ev.event_type == ScaledTokenEventType::CollateralTransfer {
                    continue;
                }
                // The `Erc20CollateralTransfer` (ERC20 Transfer, unscaled) — pair
                // with the BT log in `op.balance_transfer_events` (same matching
                // as `dispatch_balance_transfer`'s `find_map` lookup — `bt_token +
                // bt_from + bt_to`; the BT log is the DeficitCoverage's
                // middle-inserted paired BT).
                let from_addr = ev.from_address.ok_or_else(|| {
                    ProcessTxError::InvalidOperation(format!(
                        "DeficitCoverage op {} log {} carries no from_address",
                        op.operation_id, ev.log_index
                    ))
                })?;
                let to_addr = ev.target_address.ok_or_else(|| {
                    ProcessTxError::InvalidOperation(format!(
                        "DeficitCoverage op {} log {} carries no target_address",
                        op.operation_id, ev.log_index
                    ))
                })?;
                let bt_pair = op.balance_transfer_events.iter().find_map(|bt_log| {
                    match decode_balance_transfer_log(bt_log) {
                        Some((bt_from, bt_to, bt_token, bt_value, bt_index))
                            if bt_token == ev.token_address
                                && bt_from == from_addr
                                && bt_to == to_addr =>
                        {
                            Some((bt_value, bt_index))
                        }
                        _ => None,
                    }
                });
                let Some((scaled_amount, index)) = bt_pair else {
                    return Err(ProcessTxError::InvalidOperation(format!(
                        "DeficitCoverage op {} carries ERC20 transfer log {} with no paired BalanceTransfer event",
                        op.operation_id, ev.log_index
                    )));
                };
                let raw_amount = ev.amount;
                let resolved =
                    self.build_scaled_event_chunk_event(ev, op, raw_amount, Some(index))?;
                let resolved = override_transfer_with_paired_bt(resolved, scaled_amount, index);
                self.emit(resolved)?;
            }
        }
        for ev in &scaled {
            if matches!(ev.event_type, ScaledTokenEventType::CollateralBurn) {
                // The deficit-coverage burn: compute `scaled_amount` directly from
                // the burn's `amount` (the raw value) + `index` (the collateral-burn
                // strategy). Skip enrichment validation — the burn includes interest
                // accrued between the transfer + the burn.
                let resolved = self.build_scaled_event_chunk_event(ev, op, ev.amount, None)?;
                self.emit(resolved)?;
            }
        }
        Ok(())
    }

    /// Dispatch the `MintToTreasury` operation. Mirrors
    /// `_calculate_mint_to_treasury_scaled_amount` — the
    /// `PoolMath::underlying_to_scaled_collateral` revision split:
    /// - rev >= 9: `ray_div_ceil(amountMinted, liquidity_index)` (reverse of `ray_mul_floor`).
    /// - rev <= 8: `ray_div(amountMinted, liquidity_index, HALF_UP)` (reverse of `ray_mul` half-up).
    ///   The `amountMinted` field is on `op.minted_to_treasury_amount`.
    pub(crate) fn dispatch_mint_to_treasury(
        &mut self,
        op: &Operation<'_>,
    ) -> Result<(), ProcessTxError> {
        let market_id = self.market.market_id;
        let minted_amount = op.minted_to_treasury_amount.ok_or_else(|| {
            ProcessTxError::InvalidOperation(
                "MintToTreasury op has no `minted_to_treasury_amount` (DP3 field)".into(),
            )
        })?;
        let mut scaled: Vec<&ScaledTokenEvent> = op.scaled_events.iter().collect();
        scaled.sort_by_key(|e| e.log_index);
        for ev in &scaled {
            let token_addr_str = addr_to_hex(ev.token_address);
            let asset = self
                .substrate
                .lookup_asset_row("a_token", &token_addr_str)?
                .ok_or_else(|| {
                    ProcessTxError::Substrate(degenbot_db::DbError::Decode(format!(
                        "no aToken asset for {token_addr_str} in market {market_id}"
                    )))
                })?;
            let index = required_index(ev, "mint to treasury")?;
            let balance_increase = required_balance_increase(ev, "mint to treasury")?;
            // The revision split: a flooring Pool revision → CEIL, before it →
            // HALF_UP.
            let scaled_amount =
                if crate::updater::revision::scaled_amount_flooring(op.pool_revision) {
                    crate::ray_div_ceil(minted_amount, index)?
                } else {
                    ray_div(minted_amount, index, Some(crate::RayRounding::HalfUp))?
                };
            let processor = ScaledTokenProcessor::collateral();
            let event_data = ScaledTokenEventData {
                value: ev.amount,
                balance_increase,
                index,
                scaled_amount: Some(scaled_amount),
            };
            let result = processor.process_collateral_mint(&event_data)?;
            let position_id = self.resolve_position_id(
                ScaledTokenPosition::Collateral,
                ev.user_address,
                asset.id,
            )?;
            self.emit(ResolvedDelta {
                effect: DeltaEffect::ScaledBalance {
                    subject: PositionSubject {
                        position: ScaledTokenPosition::Collateral,
                        position_id,
                    },
                    balance_delta: result.balance_delta,
                    index: result.new_index,
                },
                generation: scaled_token_generation(
                    asset.id,
                    ScaledTokenPosition::Collateral,
                    asset.a_token_revision,
                ),
                log_index: ev.log_index,
            })?;
        }
        Ok(())
    }

    /// The position id for `(user, asset)` from the seed's interned identities:
    /// the user and its position rows were created before the chunk's
    /// transaction opened, so this performs no SQL and an unseeded identity is
    /// an `IncompleteChunkSeed` refusal, never an id minted mid-resolution.
    fn resolve_position_id(
        &mut self,
        position: ScaledTokenPosition,
        user_address: Address,
        asset_id: i64,
    ) -> Result<i64, ProcessTxError> {
        let user_addr_str = addr_to_hex(user_address);
        let user_id = self.substrate.user_id_or_create(
            &user_addr_str,
            0, // gho_discount — effective discount resolution lives in the GHO-discount context
        )?;
        let position_id = match position {
            ScaledTokenPosition::Collateral => self.substrate.position_id_or_create(
                ScaledTokenPosition::Collateral,
                user_id,
                asset_id,
            )?,
            ScaledTokenPosition::Debt => self.substrate.position_id_or_create(
                ScaledTokenPosition::Debt,
                user_id,
                asset_id,
            )?,
        };
        Ok(position_id)
    }
}

#[cfg(test)]
#[expect(clippy::expect_used, reason = "fixture assertions fail loudly")]
mod tests {
    use super::*;

    use alloy::primitives::{Bytes, B256};

    use crate::updater::transaction_processor::tests::make_log;

    /// Unit test for `operation_sort_key` — operations with a `pool_event`
    /// sort by its `logIndex`; operations without sort by their minimum
    /// `scaled_event` `logIndex`.
    #[test]
    fn operation_sort_key_uses_pool_event_log_index() {
        use degenbot_decoders::aave_event_decoder::AAVE_SUPPLY_TOPIC;
        let pool_log = make_log(
            5,
            Address::ZERO,
            vec![AAVE_SUPPLY_TOPIC, B256::ZERO, B256::ZERO, B256::ZERO],
            Bytes::default(),
        );
        // Mirror an Operation with a pool_event at logIndex 5.
        let op_with_pool = Operation {
            operation_id: 0,
            operation_type: OperationType::Supply,
            pool_revision: 9,
            pool_event: Some(&pool_log),
            scaled_events: Vec::new(),
            transfer_events: Vec::new(),
            balance_transfer_events: Vec::new(),
            minted_to_treasury_amount: None,
            debt_to_cover: None,
            validation_errors: Vec::new(),
        };
        assert_eq!(
            operation_sort_key(&op_with_pool).expect("the event carries an index"),
            5
        );
    }

    /// A GHO position with a nonzero balance and a NULL `last_index` has no
    /// accrual basis: refusing beats treating it as already carrying the
    /// current index and silently zeroing accrual. A brand-new zero balance has
    /// nothing to accrue, so the current index is a valid basis.
    #[test]
    fn a_nonzero_gho_position_with_no_last_index_refuses_accrual() {
        let error = resolve_gho_prev_index(U256::from(10u64), None, U256::from(21u64), 7)
            .expect_err("a nonzero NULL-last_index position refuses");
        assert!(
            matches!(error, ProcessTxError::InvalidOperation(ref message) if message.contains("no last_index")),
            "got {error:?}"
        );
        assert_eq!(
            resolve_gho_prev_index(U256::ZERO, None, U256::from(21u64), 7)
                .expect("a fresh zero balance has no accrual"),
            U256::from(21u64)
        );
    }
}
