//! The concurrent soak's frame seam.
//!
//! The one harness door onto the REAL `run_frame` work-admission path: a
//! gated Aave-declared context, a pool-only context, one frame value, and one
//! frame pass. The concurrent acceptance soak composes these beside the real
//! continuous updater (which lives with the composition roots, not here): this
//! module carries NO dependency on any integration crate, by the architecture
//! gates' design — the strategy plane never reaches a lending integration.
//!
//! The seam classifies a pass only as far as the soak's verdicts need: whether
//! the Aave work-admission seam refused it before any pipeline stage ran, and
//! which terminal reason ended it otherwise.

use std::sync::{Arc, Mutex};

use alloy::primitives::{address, Address, B256, U256};
use degenbot_eventhub::PendingTx;
use degenbot_rpc::provider::AlloyProvider;
use degenbot_submission::dispatcher::Dispatcher;
use degenbot_submission::submission_ledger::SubmissionLedger;
use degenbot_substrate::nonce::{LanePolicy, NonceAuthority, NonceLane, StrategyId};
use degenbot_substrate::pool_ingress::VerifyLevel;
use degenbot_substrate::SimAnchorState;
use std::sync::atomic::AtomicU64;

use super::driver_loop::{run_frame, FrameOutcome, GapParkMemo, FEED_PREFIX};
use crate::aave_state::AaveStateGate;
use crate::backrun::{MevblockerBackrun, ObserveReason};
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

/// The runtime context one soak lane drives: gated when the strategy declares
/// its Aave market DB state, ungated (pool-only) when it declares nothing.
#[must_use]
pub fn context(gate: Option<Arc<AaveStateGate>>) -> MarketContext {
    let mut rt = MarketContext::new(
        1,
        None,
        StrategyKit::resolve(None, None, None, None, VerifyLevel::default(), None),
        8,
        4,
    );
    if let Some(gate) = gate {
        rt = rt.with_aave_gate(Some(gate));
    }
    rt
}

fn lane() -> Arc<NonceLane<SubmissionLedger>> {
    let authority = Arc::new(NonceAuthority::new(0));
    Arc::new(authority.mint_lane(
        StrategyId::new("m26c-soak"),
        Arc::new(SubmissionLedger::new()),
        LanePolicy::default(),
    ))
}

/// ONE frame through the real `run_frame` seam: the work-admission gate
/// first, then the pipeline against the frame's own admitted pin.
pub async fn drive_frame(
    rt: &mut MarketContext,
    provider: &Arc<AlloyProvider>,
    head: u64,
    ev: &PendingTx,
) -> SoakFrame {
    let execution =
        ExecutionContext::ethereum(address!("0x30b28ed8aa581fbc0191c3b532b0697773070e97"));
    let mut strategy = BackrunStrategy::new(execution);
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
    let anchor_state = SimAnchorState::default();
    let Ok(priced) = priced_head_at(provider.as_ref(), head, HeadEvidence::Unread).await else {
        return SoakFrame {
            aave_refused: false,
            terminal: Some("wallet_gas_price_refused"),
        };
    };
    let mut handle = build_block_handle(
        provider,
        head,
        priced.base_fee_next,
        &execution,
        &rt.warm_cache,
        &anchor_state,
    )
    .await;
    let mut spent = U256::ZERO;
    let dispatcher = Arc::new(Mutex::new(Dispatcher::for_block(head)));
    let nonce_lane = lane();
    let gap_probe = GapProbe::new(Arc::clone(provider));
    let mut quarantine = Quarantine::new();
    let mut memo: GapParkMemo = None;
    let outcome = Box::pin(run_frame(
        ev,
        FEED_PREFIX,
        rt,
        &mut strategy,
        provider,
        provider,
        &knobs,
        &pl,
        &mut handle,
        head,
        priced,
        &mut spent,
        &dispatcher,
        &nonce_lane,
        None,
        &gap_probe,
        &mut quarantine,
        None,
        &mut memo,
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
