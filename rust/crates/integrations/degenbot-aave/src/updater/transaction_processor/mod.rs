//! The per-tx reduction glue — the bridge from parsed `Operation`s to
//! [`CanonicalDelta`]s, each reduced against the chunk's [`ProjectionView`] and
//! applied to it before the next operation reads (ADR-105 D4). Persistence is
//! [`crate::run::apply_canonical_deltas`].
//!
//! # One rounding precedence
//!
//! The scaled-token pipeline has exactly one rounding source: the enrich stage
//! reads the Pool event's `raw_amount` and divides it through the token
//! revision's on-chain `TokenMath` row (`enricher_collateral_mint` /
//! `enricher_debt_mint` / `enricher_collateral_burn` / `enricher_debt_burn`),
//! handing the result to the processors as
//! `ScaledTokenEventData.scaled_amount`. A [`ScaledTokenProcessor`] entry point
//! stamps the delta's sign and passes the index through; it never divides, so
//! no dispatch path can re-round an amount on its way to the position row. The
//! parity-gate cross-check is the final arbiter.
//!
//! # Dispatch surface
//!
//! Every parsed `Operation` kind has a reduction path: the 5 standard pool-event
//! operations (Supply/Withdraw/Borrow/Repay/RepayWithAtokens), the standalone
//! `BalanceTransfer`, the InterestAccrual/InterestOnly paths, the liquidation
//! apply (`OperationType::Liquidation`/`GhoLiquidation`, sized by the
//! `LiquidationPatternContext` aggregation), the GHO-discount machinery (the
//! `discount_updates_by_log_index` map + `get_effective_discount_at_log_index`
//! path + the stkAAVE pre-processing), the `DeficitCoverage` paired-event
//! apply, and the `MintToTreasury` v8 `ray_div` branch.
//!
//! [`ProcessTxError::InvalidOperation`] therefore marks no unfinished feature. It
//! fires only on internal-shape exhaustiveness: an `Operation` missing a field
//! the parser guarantees (`pool_event`, `minted_to_treasury_amount`), or a
//! `ScaledTokenEventType` reaching an arm its calling dispatch already
//! excluded. It states an invariant the parse broke, never work a retry could
//! complete.
//!
//! # The reducer
//!
//! [`OperationReducer`] is this module's interface. One instance per transaction
//! owns the market/GHO context the parse and the processors are scoped by, the
//! transaction's liquidation-pattern state, the substrate the reduction reads
//! through, the [`DeltaSink`] that interleaves [`ProjectionView`] reads with delta
//! emission, and the operation-family dispatch.
//! [`OperationReducer::reduce_transaction`] is the entry point the chunk's
//! resolver calls, so no transaction-wide dependency travels through an argument
//! list.
//!
//! # Migration note
//!
//! Moving reduction behind [`OperationReducer`] is an INTERFACE refactor with no
//! storage-format change. Every delta the reducer emits is the
//! [`CanonicalDelta`] the pre-reducer dispatch produced: same source position,
//! same generation, same effect bytes, so
//! [`crate::projection::DELTA_ENCODING_VERSION`] is unchanged and no stored
//! delta needs migration.

use alloy::primitives::Address;
use degenbot_core::canonical_head::{LogRef, TxRef};
use degenbot_db::ScaledTokenPosition;
use thiserror::Error;

use crate::gho_processor::GhoProcessorError;
use crate::processors::ProcessorError;

use super::projection::{
    reduce_debt_reset, reduce_gho_refresh, reduce_scaled_balance, reduce_scaled_transfer,
    CanonicalDelta, DeltaEffect, GenerationEntity, GenerationRef, PositionState, PositionSubject,
    ProjectionError, ProjectionView,
};
use super::run::resolution::ResolutionRequest;
use super::run::substrate::ChunkSubstrate;

mod decode;
mod gho;
mod reducer;

pub use gho::GhoDiscountContext;
pub(crate) use reducer::OperationReducer;

/// Errors from [`OperationReducer::reduce_transaction`].
#[derive(Debug, Error)]
pub enum ProcessTxError {
    /// A parser failure (the `parse()` stage).
    #[error("parse error: {0}")]
    Parse(#[from] crate::operations_parser::ParseError),
    /// A substrate (`DegenbotDb::`) failure (a SELECT / get-or-create / apply).
    #[error("substrate error: {0}")]
    Substrate(#[from] degenbot_db::DbError),
    /// A `ScaledTokenProcessor` failure (ray-math overflow / delta overflow).
    #[error("processor error: {0}")]
    Processor(#[from] ProcessorError),
    /// A `UnifiedGhoProcessor` failure (ray-math / percentage-math overflow /
    /// delta overflow).
    #[error("GHO processor error: {0}")]
    GhoProcessor(#[from] GhoProcessorError),
    /// A ray-math failure from the enrichment's `ray_div`.
    #[error("ray-math error: {0}")]
    RayMath(#[from] crate::WadRayError),
    /// A projection refusal: a delta the view cannot reduce or advance.
    #[error("projection error: {0}")]
    Projection(#[from] ProjectionError),
    /// The chunk's seed holds no relational fact the parse asked for: the seed
    /// is the complete read position, so a miss refuses (ADR-105 D4).
    #[error("{0}")]
    IncompleteSeed(#[from] crate::updater::run::seed::IncompleteChunkSeed),
    /// An operation the parse could not have produced: it is missing a field the
    /// parser guarantees, or it reached a dispatch arm its own operation kind
    /// excludes. An invariant violation of one parsed operation, never work a
    /// retry could complete.
    #[error("invalid operation: {0}")]
    InvalidOperation(String),
}

/// The generation a reserve leg was resolved under (ADR-105 D6): the stable
/// logical key is the asset's leg, the generation is the revision whose rounding
/// row computed the movement.
pub(super) fn scaled_token_generation(
    asset_id: i64,
    position: ScaledTokenPosition,
    revision: u32,
) -> GenerationRef {
    GenerationRef::new(
        GenerationEntity::ScaledToken { asset_id, position },
        revision,
    )
}

/// One resolved scaled-token event, before it becomes a positioned delta: its
/// effect, the generation its arithmetic was defined under, and the block-wide
/// log index it was emitted at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedDelta {
    pub(crate) effect: DeltaEffect,
    pub(crate) generation: GenerationRef,
    pub(crate) log_index: u64,
}

/// The resolve → reduce → apply interleave for one transaction (ADR-105 D4).
///
/// Resolution seeds the view with the preceding state a reduction needs (a
/// relational read, taken outside the write transaction). Reduction is the pure
/// step in `projection::reduce`. The resulting delta is applied to the view
/// immediately, so a later operation in the same transaction reads the state the
/// earlier one established — the bad-debt write-off followed by a GHO discount
/// computation is the load-bearing case.
pub(crate) struct DeltaSink<'a> {
    tx: TxRef,
    view: &'a mut ProjectionView,
    deltas: Vec<CanonicalDelta>,
    requests: Vec<ResolutionRequest>,
}

impl<'a> DeltaSink<'a> {
    pub(crate) fn new(tx: TxRef, view: &'a mut ProjectionView) -> Self {
        Self {
            tx,
            view,
            deltas: Vec::new(),
            requests: Vec::new(),
        }
    }

    #[cfg(test)]
    pub(crate) fn view(&self) -> &ProjectionView {
        self.view
    }

    #[cfg(test)]
    pub(crate) fn deltas(&self) -> &[CanonicalDelta] {
        &self.deltas
    }

    /// Open one operation's reduction unit at its anchor: the operation stream
    /// is forward-only even though one operation's legs and the configuration
    /// effects around it may sit at earlier logs than its anchor.
    pub(crate) fn begin_operation(&mut self, anchor: LogRef) -> Result<(), ProcessTxError> {
        self.view.begin_operation(anchor)?;
        Ok(())
    }

    /// Advance the view by a delta this sink did not emit (a configuration
    /// delta of the same transaction), so the operations that follow its
    /// position read the state it established.
    pub(crate) fn advance_view(&mut self, delta: &CanonicalDelta) -> Result<(), ProcessTxError> {
        self.view.apply(delta)?;
        Ok(())
    }

    /// The preceding state a reduction reads: the view's advanced state when it
    /// holds one, else the resolved substrate state (which seeds the view).
    pub(crate) fn position_facts(
        &mut self,
        substrate: &mut ChunkSubstrate,
        subject: PositionSubject,
    ) -> Result<PositionState, ProcessTxError> {
        if let Some(state) = self.view.position_state(subject) {
            return Ok(state);
        }
        let state = substrate.position_state_or_refuse(subject.position, subject.position_id)?;
        self.view.seed_position(subject, state);
        Ok(state)
    }

    /// Emit one resolved delta: resolve its preceding state, reduce it, apply it
    /// to the view, and record it for persistence — in that order, at this
    /// event's exact position.
    pub(crate) fn emit(
        &mut self,
        substrate: &mut ChunkSubstrate,
        resolved: ResolvedDelta,
    ) -> Result<(), ProcessTxError> {
        let ResolvedDelta {
            effect,
            generation,
            log_index,
        } = resolved;
        let source = LogRef::new(self.tx, log_index);
        for subject in effect.subjects() {
            self.position_facts(substrate, subject)?;
        }
        self.view.observe_generation(generation);
        let delta = match effect {
            DeltaEffect::ScaledBalance {
                subject,
                balance_delta,
                index,
            } => {
                reduce_scaled_balance(self.view, subject, balance_delta, index, source, generation)?
            }
            DeltaEffect::ScaledTransfer {
                from,
                to,
                scaled_amount,
                index,
            } => reduce_scaled_transfer(
                self.view,
                from,
                to,
                scaled_amount,
                index,
                source,
                generation,
            )?,
            DeltaEffect::DebtPositionReset { position_id, index } => {
                reduce_debt_reset(self.view, position_id, index, source, generation)?
            }
            DeltaEffect::GhoRefreshDiscount { position_id } => {
                reduce_gho_refresh(self.view, position_id, source, generation)?
            }
            DeltaEffect::StkAaveBalanceObserved { .. }
            | DeltaEffect::GhoDiscountRefreshed { .. }
            | DeltaEffect::Configuration(_) => {
                return Err(ProcessTxError::InvalidOperation(
                    "a non-operation effect reached the operation reducer".to_string(),
                ))
            }
        };
        self.view.apply(&delta)?;
        self.deltas.push(delta);
        Ok(())
    }

    /// Emit one GHO refresh trigger: the journaled `GhoRefreshDiscount` signal
    /// at its exact position, then the follow-up resolution the signal obliges.
    /// The request carries the triggering effect's index, so the sequencer never
    /// re-derives it from the settled end-of-transaction state.
    fn emit_refresh(
        &mut self,
        substrate: &mut ChunkSubstrate,
        trigger: RefreshTrigger,
    ) -> Result<(), ProcessTxError> {
        self.emit(substrate, trigger.signal)?;
        self.requests.push(trigger.request);
        Ok(())
    }
}

/// One GHO refresh trigger: the journaled signal the movement raised and the
/// follow-up resolution it requires.
pub(super) struct RefreshTrigger {
    pub(super) signal: ResolvedDelta,
    pub(super) request: ResolutionRequest,
}

/// The market one transaction's reduction is scoped by: the ids every asset
/// lookup and position resolution read, the Pool whose events anchor the
/// operations, and the GHO deployment the configuration dispatch resolved for
/// this transaction (a per-transaction fact: an in-chunk upgrade or deprecation
/// moves it).
#[derive(Debug, Clone, Copy)]
pub(crate) struct MarketIdentity {
    pub(crate) market_id: i64,
    pub(crate) chain_id: i64,
    pub(crate) pool_address: Address,
    pub(crate) gho_token_address: Option<Address>,
    pub(crate) gho_vtoken_address: Option<Address>,
}

#[expect(clippy::expect_used, clippy::panic)]
#[cfg(test)]
#[expect(clippy::unwrap_used, clippy::too_many_lines)]
mod tests;
