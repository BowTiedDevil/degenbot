//! The concurrent soak's frame seam.
//!
//! The one harness door onto the REAL `run_frame` work-admission path: a
//! gated Aave-declared context and a pool-only context built from the
//! composition root's resolved strategy boot (chain id, token catalog, DB arm,
//! registry, verify level, and caps), one frame value, and one frame pass. The
//! concurrent acceptance soak composes these beside the real
//! continuous updater (which lives with the composition roots, not here): this
//! module carries NO dependency on any integration crate, by the architecture
//! gates' design — the strategy plane never reaches a lending integration.
//!
//! The seam classifies a pass only as far as the soak's verdicts need: whether
//! the Aave work-admission seam refused it before any pipeline stage ran, and
//! which terminal reason ended it otherwise.

use std::sync::{Arc, Mutex};

use alloy::primitives::{address, Address, B256, U256};
use degenbot_db::held_read::HeldRead;
use degenbot_db::read_session::{Observe, TokenCatalog};
use degenbot_eventhub::PendingTx;
use degenbot_rpc::provider::AlloyProvider;
use degenbot_submission::dispatcher::Dispatcher;
use degenbot_submission::submission_ledger::SubmissionLedger;
use degenbot_substrate::nonce::{LanePolicy, NonceAuthority, NonceLane, StrategyId};
use degenbot_substrate::SimAnchorState;
use std::sync::atomic::AtomicU64;

use super::driver_boot::{BackrunBootError, BackrunStrategyBoot};
use super::driver_loop::{run_frame, FrameOutcome, GapParkMemo, FEED_PREFIX};
use crate::aave_state::AaveStateGate;
use crate::backrun::{BackrunConfig, MevblockerBackrun, ObserveReason};
use crate::backrun_strategy::BackrunStrategy;
use crate::execution_context::ExecutionContext;
use crate::frame_pipeline::{build_block_handle, PipelineConfig};
use crate::gap_probe::GapProbe;
use crate::gap_quarantine::Quarantine;
use crate::market_context::MarketContext;
use crate::strategy_kit::StrategyKit;

use super::driver_policy::{priced_head_at, HeadEvidence};

/// What one frame pass through the real seam reached.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SoakFrame {
    /// The Aave work-admission seam refused the pass before any state read.
    pub aave_refused: bool,
    /// The terminal reason that ended the pass, when it ended terminally.
    pub terminal: Option<&'static str>,
}

/// The soak's frame: one pending transaction, unique per `seq`.
#[must_use]
pub fn frame(seq: u64) -> PendingTx {
    PendingTx {
        chain_id: 1,
        from: Address::repeat_byte(0x11),
        to: Some(Address::repeat_byte(0x22)),
        value: U256::ZERO,
        data: alloy::primitives::Bytes::new(),
        gas: 100_000,
        max_fee_per_gas: 1_000_000_000,
        max_priority_fee_per_gas: 1,
        nonce: 0,
        hash: B256::from(U256::from(0x50a0_0000_0000_0000u64.wrapping_add(seq))),
        access_list: serde_json::json!([]),
        tx_type: 2,
        received_unix_ms: 0,
        raw_signed_tx: None,
    }
}

/// The boot-resolved pieces one soak lane's context carries: the same chain id,
/// token catalog, strategy kit (DB arm + registry + verify level), and caps a
/// production backrun driver boots with.
pub struct ContextBoot {
    /// The chain the soak's boot resolution named.
    pub chain_id: i64,
    /// The boot's coherent token catalog, when the boot read a database.
    pub tokens: Option<Arc<TokenCatalog>>,
    /// The boot-resolved strategy kit (ingress, DB arm, discovery, verify level).
    pub kit: StrategyKit,
    /// The facet's discovery fan-out cap.
    pub connector_cap: usize,
    /// The facet's hop-depth cap.
    pub cycle_max_hops: usize,
    /// The boot's frozen connector DB cut, kept alive beside the ingress.
    pub connector_held: Option<Arc<HeldRead<Observe>>>,
}

impl ContextBoot {
    /// Take the boot-resolved pieces from the production strategy boot product
    /// the composition root built (`BackrunBootResources::strategy_boot`), so
    /// the soak context cannot invent defaults the driver never boots with.
    ///
    /// # Errors
    ///
    /// The boot's own typed refusal when the product carries one, or
    /// [`BackrunBootError::NodeJoin`] when no chain id was resolved or it does
    /// not fit the context's `i64`.
    pub fn from_strategy_boot(boot: BackrunStrategyBoot) -> Result<Self, BackrunBootError> {
        if let Some(error) = boot.boot_error.clone() {
            return Err(error);
        }
        let chain_id = boot.chain_id.ok_or_else(|| {
            BackrunBootError::NodeJoin(String::from(
                "the strategy boot carries no resolved chain id",
            ))
        })?;
        let chain_id = i64::try_from(chain_id).map_err(|_| {
            BackrunBootError::NodeJoin(format!("chain id {chain_id} does not fit the context key"))
        })?;
        Ok(Self {
            chain_id,
            tokens: boot.token_catalog,
            kit: boot.kit,
            connector_cap: boot.cfg.connectors,
            cycle_max_hops: boot.cfg.cycle_max_hops,
            connector_held: boot.connector_held,
        })
    }
}

/// The runtime context one soak lane drives: gated when the strategy declares
/// its Aave market DB state, ungated (pool-only) when it declares nothing.
#[must_use]
pub fn context(boot: ContextBoot, gate: Option<Arc<AaveStateGate>>) -> MarketContext {
    MarketContext::new(
        boot.chain_id,
        boot.tokens,
        boot.kit,
        boot.connector_cap,
        boot.cycle_max_hops,
    )
    .with_connector_held(boot.connector_held)
    .with_aave_gate(gate)
}

fn lane() -> Arc<NonceLane<SubmissionLedger>> {
    let authority = Arc::new(NonceAuthority::new(0));
    Arc::new(authority.mint_lane(
        StrategyId::new("soak"),
        Arc::new(SubmissionLedger::new()),
        LanePolicy::default(),
    ))
}

/// The persistent loop state one soak lane drives: the strategy, knobs, and
/// pipeline config the production driver boots with, plus the dispatcher,
/// nonce lane, quarantine, park memo, and spent counter the loop writes across
/// frames. Two consecutive frames therefore share loop state (a park, a rescue
/// re-entry, budget accumulation) instead of each minting a fresh one.
pub struct SoakLane {
    provider: Arc<AlloyProvider>,
    execution: ExecutionContext,
    strategy: BackrunStrategy,
    knobs: BackrunConfig,
    pl: PipelineConfig,
    anchor_state: SimAnchorState,
    spent: U256,
    dispatcher: Arc<Mutex<Dispatcher>>,
    nonce_lane: Arc<NonceLane<SubmissionLedger>>,
    gap_probe: GapProbe,
    quarantine: Quarantine,
    memo: GapParkMemo,
}

impl SoakLane {
    /// Build the lane state the production driver boots with, at the first
    /// frame's head.
    #[must_use]
    pub fn new(provider: Arc<AlloyProvider>, head: u64) -> Self {
        let execution =
            ExecutionContext::ethereum(address!("0x30b28ed8aa581fbc0191c3b532b0697773070e97"));
        let knobs =
            MevblockerBackrun::from_config(&degenbot_config::BotConfig::default(), String::new())
                .into_config();
        let pl = PipelineConfig {
            execution,
            owner: address!("0x5c603b8a137a40426e0ddfa981ec10c245af080e"),
            bribe_bips: 0,
            wallet_gas_cost_wei: Arc::new(AtomicU64::new(0)),
            gas_floor_wei: U256::ZERO,
            fixture_mode: false,
        };
        Self {
            gap_probe: GapProbe::new(Arc::clone(&provider)),
            provider,
            execution,
            strategy: BackrunStrategy::new(execution),
            knobs,
            pl,
            anchor_state: SimAnchorState::default(),
            spent: U256::ZERO,
            dispatcher: Arc::new(Mutex::new(Dispatcher::for_block(head))),
            nonce_lane: lane(),
            quarantine: Quarantine::new(),
            memo: None,
        }
    }

    /// ONE frame through the real `run_frame` seam: the work-admission gate
    /// first, then the pipeline against the frame's own admitted pin, under
    /// this lane's persistent loop state.
    pub async fn drive_frame(
        &mut self,
        rt: &mut MarketContext,
        head: u64,
        ev: &PendingTx,
    ) -> SoakFrame {
        let current = self
            .dispatcher
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .current_block();
        if current != head {
            self.dispatcher
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .advance_block(head);
        }
        let Ok(priced) = priced_head_at(self.provider.as_ref(), head, HeadEvidence::Unread).await
        else {
            return SoakFrame {
                aave_refused: false,
                terminal: Some("wallet_gas_price_refused"),
            };
        };
        let provider = self.provider.clone();
        let mut handle = build_block_handle(
            &provider,
            head,
            priced.base_fee_next,
            &self.execution,
            &rt.warm_cache,
            &self.anchor_state,
        )
        .await;
        let outcome = Box::pin(run_frame(
            ev,
            FEED_PREFIX,
            rt,
            &mut self.strategy,
            &provider,
            &provider,
            &self.knobs,
            &self.pl,
            &mut handle,
            head,
            priced,
            &mut self.spent,
            &self.dispatcher,
            &self.nonce_lane,
            None,
            &self.gap_probe,
            &mut self.quarantine,
            None,
            &mut self.memo,
        ))
        .await;
        let (aave_refused, terminal) = match outcome {
            FrameOutcome::Terminal(ObserveReason::AaveWorkRefused) => (true, None),
            FrameOutcome::Terminal(reason) => (false, Some(reason.as_str())),
            _ => (false, None),
        };
        SoakFrame {
            aave_refused,
            terminal,
        }
    }
}

#[cfg(test)]
mod context_tests {
    use super::{context, ContextBoot};
    use crate::strategy_kit::StrategyKit;
    use degenbot_substrate::pool_ingress::VerifyLevel;

    /// The soak context carries the boot's chain id, caps, and verify policy —
    /// not hard-coded production placeholders.
    #[test]
    fn soak_context_preserves_the_boot_configuration_it_was_handed() {
        let kit = StrategyKit::resolve(None, None, None, None, VerifyLevel::Strict, None);
        let runtime = context(
            ContextBoot {
                chain_id: 8_453,
                tokens: None,
                kit,
                connector_cap: 13,
                cycle_max_hops: 5,
                connector_held: None,
            },
            None,
        );
        assert_eq!(runtime.chain_id, 8_453);
        assert_eq!(runtime.connector_cap, 13);
        assert_eq!(runtime.cycle_max_hops, 5);
        assert_eq!(runtime.verify_level(), VerifyLevel::Strict);
    }
}
