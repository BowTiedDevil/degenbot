//! The backrun driver loop: the head frame feed and every runtime surface the
//! loop touches.
//!
//! Invariant surface: the loop is the only writer of the quarantine FSM and
//! the per-frame funnel's spent budget. It consumes the host-minted hub,
//! registry, and node join without owning them. The loop's one terminal fact
//! is a [`LoopEnd`], written once and handed back through
//! `DriverHandle::wait`. The frame feed and the quarantine rescue re-enter
//! through the same `run_frame` argument list, so a signature drift on either
//! call site is a compile error.

#![expect(
    clippy::expect_used,
    clippy::panic,
    reason = "driver start and loop wiring: fatal config, lock, and feed-registration failures exit the process loudly; a refused key file must carry the facet row and the file it read into that exit"
)]

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::backrun::{BackrunConfig, ObserveReason};
use alloy::eips::{BlockId, BlockNumberOrTag};
use alloy::primitives::{Address, Bytes, B256, U256};
use degenbot_eventhub::{Head, HeadSubscription};
use degenbot_rpc::pending_tx_stream::PendingTxStream;
use degenbot_rpc::provider::AlloyProvider;
use degenbot_simulation::sim::frame_replay::ReplayableTx;
use degenbot_simulation::Evm2BlockSimHandle;
use parking_lot::Mutex as ParkingMutex;

use crate::backrun_strategy::BackrunStrategy;
use crate::frame_pipeline::{
    build_block_handle, dispatch_frame, frame_trace_payload, load_fixture_frames,
    process_frame_with_prefix, trace_jsonl, FrameDispatch, FrameProduct, FrameSubmit,
    MarketContext, PipelineConfig, PricedHead,
};
use crate::gap_quarantine::{NonceConsumed, ParkedFrame, Quarantine, QuarantineDecision};
use crate::gap_quarantine_journal::{
    self, ArchivedResolution, ParkRecord, QuarantineJournal, Resolution, ResolutionArchiveRecord,
};
use degenbot_submission::dispatcher::Dispatcher;
use degenbot_submission::signer::TxSigner;
use degenbot_submission::submission_ledger::SubmissionLedger;
use degenbot_substrate::driver_spawn::{DriverStopRefusal, StopLatch, StopPosture};
use degenbot_substrate::nonce::NonceLane;

use super::driver_boot::{BackrunBootError, BackrunEcosystem, BackrunStrategyBoot};
use super::driver_policy::{
    initial_priced_head, priced_head_for_head, wallet_gas_cost, BlockFeeReader,
};
use super::node_capability::NodeCapability;

/// How long the live loop waits on the head watch before servicing the frame
/// feed. The watch resolves the instant a header arrives (~12s apart), so a
/// healthy watch leaves this to time out most iterations; the bound is loop
/// latency, not head latency.
pub(super) const HEAD_WATCH_WAIT: Duration = Duration::from_secs(2);

/// The wiring failure a feed-free live boot ends at: the arm mints its stream
/// with its source kind at boot, so a boot without one can never serve a frame.
pub(super) const MISSING_FEED: &str =
    "live backrun arm booted without its hosted pending-tx stream";

/// The terminal class of one funnel pass, as the rescue router consumes it.
///
/// A rescued frame must survive the boot fold after a transient replay
/// failure, so the two replay-seam failures are their own arms: they leave
/// the frame parked for the next frontier pass. Everything else is terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FrameOutcome {
    /// A bid was decided and dispatched; terminal once its bytes reached a
    /// channel. A bid the nonce authority blocked is [`Self::SubmitBlocked`],
    /// never this arm.
    Bid,
    /// The bid could not be signed: the lane declined the nonce stamp. The
    /// candidate is blocked, not dead — the pass parked the frame itself, so
    /// the next frontier pass re-enters it, re-solves, and signs FRESH bytes
    /// (the contended nonce is never reused).
    SubmitBlocked,
    /// The pass re-parked the frame (a same-boundary re-park can repeat; the
    /// FSM guard and journal dedup bound it).
    GapPending,
    /// No replay handle served this head (transient).
    ReplayUnavailable,
    /// A transient replay failure: an RPC hydrate, a mispriced transaction, or
    /// a retryable predecessor replay failure.
    ReplayFailed,
    /// A sequence predecessor failed structurally (unrunnable as fetched):
    /// the structural pool-pred lane owns it — record the guard WITH content,
    /// keep the frame parked, never resolve it.
    PredecessorMalformed,
    /// Any other terminal observe/drop, carrying its reason.
    Terminal(ObserveReason),
}

/// Collapse a detailed pass outcome to the rescue router's three classes.
pub(super) fn reentry_outcome(outcome: FrameOutcome) -> ReentryOutcome {
    match outcome {
        FrameOutcome::Bid | FrameOutcome::Terminal(_) => ReentryOutcome::Terminal,
        // Both a gap re-park and a nonce-blocked bid parked the frame inside
        // the pass itself, so this router neither pushes nor resolves.
        FrameOutcome::GapPending | FrameOutcome::SubmitBlocked => ReentryOutcome::Reparked,
        // `PredecessorMalformed` is routed to the structural lane before this
        // router; when reached, its fallback is the same transient re-park.
        FrameOutcome::ReplayUnavailable
        | FrameOutcome::ReplayFailed
        | FrameOutcome::PredecessorMalformed => ReentryOutcome::Transient,
    }
}

/// Map an `Observe` reason to its outcome class; the replay-seam and
/// gap-pending reasons are named by [`crate::frame_pipeline`].
///
/// The match is exhaustive on purpose: a new reason cannot reach the rescue
/// router without a reviewed class, so no frame's quarantine life is ever
/// ended by a label nobody classified.
pub(super) fn outcome_for(reason: ObserveReason) -> FrameOutcome {
    match reason {
        ObserveReason::GapPending => FrameOutcome::GapPending,
        ObserveReason::ReplayUnavailable => FrameOutcome::ReplayUnavailable,
        // `MispricedTransaction` (base fee rejected even after the disabled
        // retry) and a predecessor's retryable failure are transient: never
        // terminal and never guarded.
        ObserveReason::ReplayFailed
        | ObserveReason::MispricedTransaction
        | ObserveReason::PredecessorReplayFailed => FrameOutcome::ReplayFailed,
        ObserveReason::PredecessorMalformed => FrameOutcome::PredecessorMalformed,
        // Every remaining class is terminal: the frame's pass is over, whether
        // it observed or dropped.
        ObserveReason::KillSwitch
        | ObserveReason::AaveWorkRefused
        | ObserveReason::BudgetExhausted
        | ObserveReason::ObserveOnly
        | ObserveReason::NetAfterGasUnprofitable
        | ObserveReason::SimSkippedFixtureMode
        | ObserveReason::SimGateFailed
        | ObserveReason::NoCandidate
        | ObserveReason::NonBaseQuote
        | ObserveReason::AlreadySettled
        | ObserveReason::MalformedTransaction
        | ObserveReason::Reverted
        | ObserveReason::FamilyUnsupported
        | ObserveReason::V4Unsupported => FrameOutcome::Terminal(reason),
    }
}

/// The head a frame replays against: an Aave-dependent frame runs against its
/// admission's own anchor, pool-only work against the loop's head.
///
/// `None` is an anchor head that is not a block number. Substituting the loop's
/// head there runs the frame against a chain view its admission never saw.
pub(super) fn pinned_replay_head(loop_head: u64, anchor_head: Option<i64>) -> Option<u64> {
    match anchor_head {
        None => Some(loop_head),
        Some(pinned) => u64::try_from(pinned).ok(),
    }
}

/// How a rescued frame's re-entry ended, for journal routing.
///
/// A resolve is written only for a terminal pass; a transient replay failure
/// keeps the original park record alive and re-parks the frame so the next
/// frontier pass retries, and a park the pass wrote itself (a gap re-park or a
/// nonce-blocked bid) is its own truth.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ReentryOutcome {
    /// The frame's quarantine life is over (a bid, or a terminal observe/drop).
    Terminal,
    /// The pass re-parked the frame itself. A re-park can repeat the same gap;
    /// the FSM guard and the journal dedup bound those repeats, so this is not
    /// proof of a new boundary. A blocked
    /// bid re-parks the same way: the pass wrote the park, and one re-entry per
    /// head advance is the whole retry budget.
    Reparked,
    /// A transient replay failure; retry on the next frontier pass.
    Transient,
}

/// Apply one rescue re-entry's outcome to the journal and quarantine.
///
/// Terminal resolves after the pass (a dispatched bid or a terminal observe);
/// a pass that re-parked the frame wrote its own fresh park record, which is
/// the truth the fold reads; a transient replay failure re-parks the ORIGINAL
/// frame, whose park record still stands. Terminal and re-parking passes are
/// disjoint, so no resolve ever races a fresh park for the same hash.
pub(super) fn journal_reentry_outcome(
    frame: &ParkedFrame,
    outcome: ReentryOutcome,
    quarantine: &mut Quarantine,
    journal: Option<&mut QuarantineJournal>,
) {
    match outcome {
        ReentryOutcome::Transient => {
            quarantine.push(frame.clone());
        }
        ReentryOutcome::Reparked => {}
        ReentryOutcome::Terminal => {
            if let Some(journal) = journal {
                let resolved_unix_ms = now_unix_ms();
                if let Err(error) = journal.record_resolve(
                    frame.hash(),
                    Resolution::RescueConsumed,
                    resolved_unix_ms,
                ) {
                    tracing::warn!(%error, "quarantine resolve not journaled");
                }
                let archived = ResolutionArchiveRecord::new(
                    frame,
                    ArchivedResolution::RescueConsumed,
                    resolved_unix_ms,
                );
                if let Err(error) = journal.record_resolution(&archived) {
                    tracing::warn!(%error, "quarantine resolution not archived");
                }
            }
        }
    }
}

/// One-slot memo of the last `GapPending` park written through the park path,
/// keyed `(hash, boundary)`. The fold replaces parks by hash, so a consecutive
/// identical re-park is invisible and is skipped; a non-consecutive duplicate
/// still appends.
pub(super) type GapParkMemo = Option<(B256, u64)>;

/// The feed path's predecessor prefix: always empty. The quarantine rescue arm
/// is the only caller that supplies a hydrated prefix; a feed frame replays
/// against the head state.
pub(super) const FEED_PREFIX: &[ReplayableTx] = &[];

/// Append a `GapPending` park to the journal unless it repeats the immediately
/// preceding `(hash, boundary)` park. Returns whether the line was written.
pub(super) fn record_gap_park(
    journal: Option<&mut QuarantineJournal>,
    record: &ParkRecord,
    hash: B256,
    boundary: u64,
    memo: &mut GapParkMemo,
) -> bool {
    if *memo == Some((hash, boundary)) {
        return false;
    }
    if let Some(journal) = journal {
        if let Err(error) = journal.record_park(record) {
            tracing::warn!(tx = %hash, %error, "quarantine park not journaled");
        }
    }
    *memo = Some((hash, boundary));
    true
}

/// Park a frame whose bid nonce contention blocked, and journal the park.
///
/// The frame's own nonce is the boundary: it reached the submit stage, so that
/// nonce sits at the frontier (a frame ahead of the parent state parks at its
/// gap instead), and the re-entry therefore needs no predecessor prefix. The
/// park is durable, so a restart resumes the blocked frame, and it rides the
/// same `(hash, boundary)` journal dedup as every other park: a persistently
/// blocked frame re-enters once per head advance — never a spin — and writes
/// one park line, not one per pass.
pub(super) fn park_blocked_frame(
    ev: &degenbot_eventhub::PendingTx,
    quarantine: &mut Quarantine,
    journal: Option<&mut QuarantineJournal>,
    memo: &mut GapParkMemo,
) -> usize {
    let parked_count = quarantine.push(ParkedFrame::from_event(ev, ev.nonce));
    let record = ParkRecord::new(ev, ev.nonce, now_unix_ms());
    if !record_gap_park(journal, &record, ev.hash, ev.nonce, memo) {
        trace_jsonl(
            "quarantine",
            serde_json::json!({
                "action": "park_deduped",
                "tx": ev.hash.to_string(),
                "reason": "nonce_contended",
            }),
        );
    }
    trace_jsonl(
        "quarantine",
        serde_json::json!({
            "action": "park_blocked",
            "tx": ev.hash.to_string(),
            "claimed_nonce": ev.nonce,
            "parked": parked_count,
        }),
    );
    parked_count
}

/// Record one frame's exit in the funnel: its counter bucket and the one
/// decision INFO line. Every exit from [`run_frame`] — including the seam that
/// refuses the work before any pipeline stage runs and the decode-stage reject —
/// calls this exactly once, so no frame is a silent drop.
fn record_frame_decision(hash: B256, decision: &str, reason: Option<ObserveReason>) {
    let reason = reason.map_or("", ObserveReason::as_str);
    if let Some(pipeline) = degenbot_substrate::telemetry_port::pipeline() {
        pipeline.count_backrun_frame(decision, reason);
    }
    tracing::info!(
        tx = %hash,
        decision,
        reason,
        "backrun frame decided"
    );
}

#[expect(
    clippy::too_many_arguments,
    reason = "the frame handler takes the runtime surfaces it needs"
)]
#[expect(
    clippy::too_many_lines,
    reason = "capture -> pipeline -> dispatch reads top-to-bottom"
)]
pub(super) async fn run_frame(
    ev: &degenbot_eventhub::PendingTx,
    prefix: &[ReplayableTx],
    rt: &mut MarketContext,
    strategy: &mut BackrunStrategy,
    provider: &Arc<AlloyProvider>,
    sim_provider: &AlloyProvider,
    cfg: &BackrunConfig,
    pl: &PipelineConfig,
    handle: &mut Option<Evm2BlockSimHandle<'_>>,
    head: u64,
    priced: PricedHead,
    spent: &mut U256,
    dispatcher: &Arc<Mutex<Dispatcher>>,
    nonce_lane: &Arc<NonceLane<SubmissionLedger>>,
    signer: Option<&TxSigner>,
    gap_probe: &crate::gap_probe::GapProbe,
    quarantine: &mut Quarantine,
    mut journal: Option<&mut QuarantineJournal>,
    gap_park_memo: &mut GapParkMemo,
) -> FrameOutcome {
    // Aave work admission (ADR-112 D7 activation): NEW work crosses the
    // declared dependency's gate before it reads unpinned current state. The
    // admitted pin is THIS work unit's anchor — the frame runs against the
    // chain head and market snapshot facts it admitted at, never a later one —
    // and a refusal ends the pass here before any pipeline stage reads state.
    let aave_state = match rt.aave_gate() {
        None => None,
        Some(gate) => {
            let admitted = degenbot_db::read_session::Observation::acquire(
                &degenbot_rpc::observation::AlloyObservationProvider::new(
                    degenbot_rpc::provider::AlloyProvider::clone(provider),
                ),
            )
            .await
            .map_err(|error| format!("the chain observation could not be acquired: {error}"))
            .and_then(|observation| {
                gate.admit_new_work(observation)
                    .map_err(|refusal| refusal.to_string())
            });
            match admitted {
                Ok(pin) => Some(pin),
                Err(detail) => {
                    trace_jsonl(
                        ObserveReason::AaveWorkRefused.as_str(),
                        serde_json::json!({
                            "tx": format!("0x{:x}", ev.hash),
                            "detail": detail,
                        }),
                    );
                    record_frame_decision(ev.hash, "observe", Some(ObserveReason::AaveWorkRefused));
                    return FrameOutcome::Terminal(ObserveReason::AaveWorkRefused);
                }
            }
        }
    };
    // The work unit's anchor: the pin's own chain head for an Aave-dependent
    // frame (its admission's anchor), the loop's head for pool-only work.
    let Some(head) = pinned_replay_head(
        head,
        aave_state.as_ref().map(|pin| pin.anchor().chain_head()),
    ) else {
        trace_jsonl(
            ObserveReason::ReplayUnavailable.as_str(),
            serde_json::json!({
                "tx": format!("0x{:x}", ev.hash),
                "detail": "the admitted anchor's head is not a block number",
                "pin_head": aave_state.as_ref().map(|pin| pin.anchor().chain_head()),
            }),
        );
        record_frame_decision(ev.hash, "observe", Some(ObserveReason::ReplayUnavailable));
        return FrameOutcome::ReplayUnavailable;
    };
    // Decode-stage reject: a frame whose gas field reads zero can never
    // pass the EVM's pre-checks (`CallGasCostMoreThanGasLimit` fires
    // structurally) — dropping here keeps the pipeline histogram
    // truthful about WHICH class the frame died in.
    if ev.gas == 0 {
        trace_jsonl(
            ObserveReason::MalformedTransaction.as_str(),
            serde_json::json!({"tx": format!("0x{:x}", ev.hash), "zero_gas": true}),
        );
        record_frame_decision(
            ev.hash,
            "observe",
            Some(ObserveReason::MalformedTransaction),
        );
        return FrameOutcome::Terminal(ObserveReason::MalformedTransaction);
    }

    // Offline-review capture: the feed wire shape, verbatim in all its
    // fields (doc how-to/searchers/listen) keyed by frame hash.
    trace_jsonl("frame", frame_trace_payload(ev));
    let artifacts = process_frame_with_prefix(
        strategy,
        rt,
        provider,
        sim_provider,
        cfg,
        pl,
        handle,
        ev,
        prefix,
        head,
        priced,
        *spent,
        aave_state.as_ref(),
    )
    .await;
    trace_jsonl(
        "stages",
        serde_json::json!({
            "tx": ev.hash.to_string(),
            "stages": artifacts.stages.to_json(),
            "head": head,
            "aave": aave_state.as_ref().map(|pin| serde_json::json!({
                "chain_head": pin.anchor().chain_head(),
                "snapshot_blocks": pin.scopes().iter()
                    .map(crate::aave_state::PinnedScope::snapshot_block)
                    .collect::<Vec<_>>(),
            })),
        }),
    );
    // The decision + its inputs, offline-review readable: the tracing line
    // alone leaves the funnel's last stage out of the JSONL.
    let (decision_kind, decision_reason, decision_bid, requested_bid) = match &artifacts.product {
        FrameProduct::Bidding {
            bid_wei,
            requested_bid,
            ..
        } => ("bid", None, Some(bid_wei.to_string()), *requested_bid),
        FrameProduct::Observed { reason } | FrameProduct::Parked { reason, .. } => {
            ("observe", Some(*reason), None, U256::ZERO)
        }
        FrameProduct::Dropped { reason } => ("drop", Some(*reason), None, U256::ZERO),
    };
    trace_jsonl(
        "decide",
        serde_json::json!({
            "tx": ev.hash.to_string(),
            "decision": decision_kind,
            "reason": decision_reason.map(ObserveReason::as_str),
            "bid_wei": decision_bid,
            "composed_any": matches!(artifacts.product, FrameProduct::Bidding { .. }),
            "requested_bid": requested_bid.to_string(),
            "spent": spent.to_string(),
            "stop_file": cfg.stop_file.exists(),
        }),
    );
    record_frame_decision(ev.hash, decision_kind, decision_reason);
    if let Some((claim, expected)) = artifacts.product.park_payload() {
        let parked_count = quarantine.push(ParkedFrame::from_event(ev, expected));
        let record = ParkRecord::new(ev, expected, now_unix_ms());
        if !record_gap_park(
            journal.as_deref_mut(),
            &record,
            ev.hash,
            expected,
            gap_park_memo,
        ) {
            trace_jsonl(
                "quarantine",
                serde_json::json!({
                    "action": "park_deduped",
                    "tx": ev.hash.to_string(),
                    "expected_nonce": expected,
                }),
            );
        }
        trace_jsonl(
            "quarantine",
            serde_json::json!({
                "action": "park",
                "tx": ev.hash.to_string(),
                "claimed_nonce": claim,
                "expected_nonce": expected,
                "parked": parked_count,
                "gap": claim - expected,
            }),
        );
    }

    if artifacts.product.park_payload().is_some() {
        let probe_out = gap_probe.probe_gap(ev.from, ev.nonce).await;
        trace_jsonl(
            "gap_probe",
            serde_json::json!({
                "tx": ev.hash.to_string(),
                "sender": format!("0x{:x}", ev.from),
                "claimed_nonce": ev.nonce,
                "probe": probe_out,
            }),
        );
    }
    // The frame module owns the whole submit ordering: liveness probe on the
    // target, the mined-target gate, the candidate build, channel dispatch,
    // and the spent accounting. The driver routes only on the post-gate
    // decision.
    let decision = dispatch_frame(
        cfg,
        pl,
        ev,
        head,
        priced,
        artifacts,
        FrameSubmit {
            provider,
            dispatcher,
            nonce_lane,
            signer,
        },
        spent,
    )
    .await;
    match decision {
        FrameDispatch::SubmitBlocked => {
            let parked_count = park_blocked_frame(ev, quarantine, journal, gap_park_memo);
            tracing::info!(
                tx = %ev.hash,
                parked = parked_count,
                "bid blocked on nonce contention - frame parked for the next frontier pass"
            );
            FrameOutcome::SubmitBlocked
        }
        FrameDispatch::Decided(product) => match product {
            FrameProduct::Bidding { .. } => FrameOutcome::Bid,
            FrameProduct::Observed { reason } | FrameProduct::Parked { reason, .. } => {
                outcome_for(reason)
            }
            FrameProduct::Dropped { reason } => FrameOutcome::Terminal(reason),
        },
    }
}

/// The current wall clock in unix milliseconds.
fn now_unix_ms() -> u64 {
    degenbot_core::time::unix_ms()
}

/// One canonical block-hash read (the reorg check's truth).
async fn canonical_block_hash(provider: &AlloyProvider, block: u64) -> Option<B256> {
    provider
        .get_block(block)
        .await
        .ok()
        .flatten()
        .map(|b| b.header.hash)
}

/// Typed nonce-lane evidence gate: only a decoded `u64` counts. A transport
/// or decode error (an oversized value included) is NO evidence - the caller
/// must skip, never feed a sentinel that would read as `nonce_consumed` for
/// every tracked frame.
pub(super) fn typed_nonce_lane_evidence<E>(read: Result<u64, E>) -> Option<u64> {
    read.ok()
}

/// Raw JSON nonce-lane evidence gate kept for the strict-spelling witness
/// tests; production nonce reads arrive decoded from
/// [`AlloyProvider::get_transaction_count`].
#[cfg(test)]
pub(super) fn nonce_lane_evidence<E>(read: Result<serde_json::Value, E>) -> Option<u64> {
    crate::gap_probe::quantity_u64(&read.ok()?)
}

/// The pool-known predecessor set for one sender tick. A failed pending-lane
/// read is NO evidence: the gap stays empty, so the tick still runs its
/// latest-lane classification (a mined frontier rescues with an empty prefix
/// regardless of the pool view).
pub(super) fn pool_known_gap_for_tick(
    quarantine: &Quarantine,
    sender: Address,
    head_nonce: u64,
    pending_count: Option<u64>,
) -> Vec<u64> {
    pending_count.map_or_else(Vec::new, |pending| {
        quarantine.pool_known_gap(sender, head_nonce, pending)
    })
}

/// The body of a node hex field under the workspace's one prefix rule
/// ([`degenbot_core::hex_utils::strip_hex_prefix`]): at most one `0x`/`0X`, a
/// second refused. `trim_start_matches` stripped EVERY repeat, so a
/// `0x0x…`-spelled field read as the value it resembled — a shape no endpoint
/// returns, hydrated as though the node had said it.
fn hex_body(text: &str) -> Option<&str> {
    degenbot_core::hex_utils::strip_hex_prefix(text).ok()
}

/// Decode one `eth_getTransactionBySenderAndNonce` result into the replay
/// shape. A null result (no such tx) and a missing or unparseable field are
/// both hydration failures: the frame must never replay against a guessed
/// predecessor.
pub(super) fn decode_predecessor(
    sender: Address,
    nonce: u64,
    value: &serde_json::Value,
) -> Result<ReplayableTx, &'static str> {
    let obj = value
        .as_object()
        .ok_or("predecessor is not a transaction object")?;
    let get_str = |key: &str| obj.get(key).and_then(serde_json::Value::as_str);
    let to = match get_str("to") {
        Some(s) if !s.is_empty() => Some(s.parse::<Address>().map_err(|_| "unparseable to")?),
        _ => None,
    };
    let data_hex = get_str("input")
        .or_else(|| get_str("data"))
        .ok_or("missing data")?;
    let data = alloy::hex::decode(hex_body(data_hex).ok_or("unparseable data")?)
        .map_err(|_| "unparseable data")?;
    // One strict hex BODY read (degenbot_core::hex_utils::parse_hex_body) over the
    // raw wire value: an empty or digit-free body refuses — ruint reads "" as
    // zero, which would hydrate a replayed predecessor with a value the node
    // never sent — and a padded spelling refuses because this door never
    // trimmed.
    let value_wei = get_str("value")
        .and_then(|raw| degenbot_core::hex_utils::parse_hex_body::<U256>(raw).ok())
        .ok_or("unparseable value")?;
    let gas = u64::from_str_radix(
        hex_body(get_str("gas").ok_or("missing gas")?).ok_or("unparseable gas")?,
        16,
    )
    .map_err(|_| "unparseable gas")?;
    // A type-0 (legacy) envelope carries a single `gasPrice`; the node may
    // return that shape for the pending lookup, so accept it for both fee
    // fields. Missing both is structural: the replay cannot price from nothing.
    let parse_u128_hex =
        |raw: &str| hex_body(raw).and_then(|body| u128::from_str_radix(body, 16).ok());
    let gas_price = get_str("gasPrice").and_then(parse_u128_hex);
    let max_fee_per_gas = get_str("maxFeePerGas")
        .and_then(parse_u128_hex)
        .or(gas_price)
        .ok_or("missing maxFeePerGas and gasPrice")?;
    let max_priority_fee_per_gas = get_str("maxPriorityFeePerGas")
        .and_then(parse_u128_hex)
        .or(gas_price)
        .ok_or("missing maxPriorityFeePerGas and gasPrice")?;
    let tx_nonce = u64::from_str_radix(
        hex_body(get_str("nonce").ok_or("missing nonce")?).ok_or("unparseable nonce")?,
        16,
    )
    .map_err(|_| "unparseable nonce")?;
    if tx_nonce != nonce {
        return Err("predecessor nonce mismatch");
    }
    Ok(ReplayableTx {
        from: sender,
        to,
        value: value_wei,
        data: Bytes::from(data),
        gas_limit: gas,
        max_fee_per_gas,
        max_priority_fee_per_gas,
        nonce: tx_nonce,
    })
}

/// Why a predecessor prefix could not hydrate, split by whether a retry can
/// ever change the answer.
#[derive(Debug, Clone, PartialEq, Eq)]
enum HydrationFailure {
    /// A transport error or a null lookup: endpoint skew, retried.
    Transient(&'static str),
    /// The node returned a shape that cannot decode (or a tx object without a
    /// usable hash): permanent for the pool-pred lane. Carries the tx hashes
    /// lifted from the returned shapes (including the failing one) so the
    /// structural guard can tell a replaced predecessor from the same one.
    Structural {
        reason: &'static str,
        hashes: Vec<B256>,
    },
}

/// One hydrated predecessor prefix: the replayable txs plus their tx hashes
/// (the guard's content identity). The hash is lifted from the same node JSON
/// independently of the tx decode; a missing or zero hash is a broken shape
/// and fails the hydration `Structural`.
#[derive(Debug)]
struct HydratedPredecessors {
    txs: Vec<ReplayableTx>,
    hashes: Vec<B256>,
}

impl HydratedPredecessors {
    /// The `(nonce, hash)` content identity the re-park guard compares.
    fn content(&self) -> Vec<(u64, B256)> {
        self.txs
            .iter()
            .map(|tx| tx.nonce)
            .zip(self.hashes.iter().copied())
            .collect()
    }
}

/// Lift a predecessor's tx hash from its node JSON. A shape without a usable
/// (non-zero) hash is broken: the guard's content identity would be a lie, and
/// `B256::ZERO` could silently equal a later `B256::ZERO` and never re-arm,
/// so the caller fails the hydration `Structural` rather than zero-filling.
pub(super) fn predecessor_hash(value: &serde_json::Value) -> Option<B256> {
    value
        .get("hash")
        .and_then(serde_json::Value::as_str)
        .and_then(hex_body)
        .and_then(|body| body.parse::<B256>().ok())
        .filter(|hash| !hash.is_zero())
}

/// Hydrate the pool-pred rescue's predecessor prefix, ascending. ONE
/// `eth_getTransactionBySenderAndNonce` per nonce; any miss or decode failure
/// fails the whole prefix. The prefix exists to give the frame replay a
/// fake-mined queue, so a partially hydrated prefix is worse than none.
async fn hydrate_predecessors(
    sim: &AlloyProvider,
    sender: Address,
    nonces: &[u64],
) -> Result<HydratedPredecessors, HydrationFailure> {
    let mut prefix = HydratedPredecessors {
        txs: Vec::with_capacity(nonces.len()),
        hashes: Vec::with_capacity(nonces.len()),
    };
    for &nonce in nonces {
        let value = sim
            .get_transaction_by_sender_nonce(sender, nonce)
            .await
            .map_err(|_| HydrationFailure::Transient("predecessor lookup failed"))?;
        let Some(value) = value else {
            return Err(HydrationFailure::Transient("predecessor missing"));
        };
        // Lift the content identity first: the node returns the hash even when
        // the tx shape fails to decode, and the structural guard needs it.
        let Some(hash) = predecessor_hash(&value) else {
            return Err(HydrationFailure::Structural {
                reason: "predecessor missing hash",
                hashes: prefix.hashes,
            });
        };
        prefix.hashes.push(hash);
        let decoded = decode_predecessor(sender, nonce, &value).map_err(|reason| {
            HydrationFailure::Structural {
                reason,
                hashes: prefix.hashes.clone(),
            }
        })?;
        prefix.txs.push(decoded);
    }
    Ok(prefix)
}

/// A failed predecessor hydration is the endpoint-skew transient: the frame
/// survives and retries once the pool view and the replay view agree. No
/// resolve is written -- the original park record still stands.
pub(super) fn route_failed_hydration(
    frame: &ParkedFrame,
    quarantine: &mut Quarantine,
    journal: Option<&mut QuarantineJournal>,
) {
    journal_reentry_outcome(frame, ReentryOutcome::Transient, quarantine, journal);
}

/// A structurally undecodable predecessor permanently disqualifies the
/// pool-pred lane for this frame: re-requesting the same list returns the same
/// shape. Keep the frame tracked -- the mined frontier needs no predecessors --
/// and record the guard so the identical pool-pred rescue is suppressed until
/// the predecessor set changes.
pub(super) fn route_unhydratable_hydration(
    frame: &ParkedFrame,
    predecessors: &[u64],
    content: &[B256],
    reason: &'static str,
    quarantine: &mut Quarantine,
    journal: Option<&mut QuarantineJournal>,
) {
    journal_reentry_outcome(frame, ReentryOutcome::Transient, quarantine, journal);
    quarantine.record_unhydratable_guard_with_content(frame.hash(), predecessors, content);
    trace_jsonl(
        "quarantine",
        serde_json::json!({
            "action": "rescue_unhydratable",
            "tx": frame.hash().to_string(),
            "predecessor_nonces": predecessors,
            "reason": reason,
            "permanent": true,
        }),
    );
    tracing::warn!(
        tx = %frame.hash(),
        reason,
        "pool-pred predecessor structurally unhydratable - pool-pred lane suppressed"
    );
}

/// The node's `finalized` tag (ONE read per head advance). Never block-count
/// arithmetic: the tag tracks the real 2-epoch lag, missed slots and all.
async fn finalized_block_number(provider: &AlloyProvider) -> Option<u64> {
    provider
        .provider_arc()
        .get_block_by_number(alloy::eips::BlockNumberOrTag::Finalized)
        .await
        .ok()
        .flatten()
        .map(|b| b.header.number)
}

/// Classify a consumed nonce with ONE receipt probe on the frame's own hash:
/// a receipt is `MinedAt`; its absence is `SlotTakenAt`, resolved to the
/// same-nonce tx's carrying block when the index can see it. Evidence only:
/// both the carrying block AND its hash must come from the node's records
/// of the chain - never the observed head (a fallback anchored to the live
/// canonical head writes a block/hash the reorg check then verifies against
/// itself, an unrevivable fabricated death). `None` means no block evidence
/// could be established; the frame
/// stays tracked and the next head retries.
async fn classify_consumption(
    provider: &AlloyProvider,
    sim: &AlloyProvider,
    frame: &ParkedFrame,
) -> Option<NonceConsumed> {
    let receipt = provider
        .get_transaction_receipt(&frame.hash().to_string())
        .await
        .ok()
        .flatten();
    if let Some(receipt) = receipt {
        if let (Some(block), Some(block_hash)) = (receipt.block_number, receipt.block_hash) {
            return Some(NonceConsumed::MinedAt { block, block_hash });
        }
        return None;
    }
    let other = sim
        .get_transaction_by_sender_nonce(frame.from(), frame.claimed_nonce())
        .await
        .ok()
        .flatten();
    let resolved = other.as_ref().and_then(|value| {
        let block = value
            .get("blockNumber")
            .and_then(serde_json::Value::as_str)
            .and_then(hex_body)
            .and_then(|body| u64::from_str_radix(body, 16).ok())?;
        let block_hash = value
            .get("blockHash")
            .and_then(serde_json::Value::as_str)
            .and_then(|s| s.parse::<B256>().ok())?;
        let by = value
            .get("hash")
            .and_then(serde_json::Value::as_str)
            .and_then(|s| s.parse::<B256>().ok());
        Some((block, block_hash, by))
    });
    let (block, block_hash, by) = resolved?;
    Some(NonceConsumed::SlotTakenAt {
        block,
        block_hash,
        by,
    })
}

/// Resolve the quarantine journal path: the lane namespace when this driver
/// is hosted (another strategy may share the process), the process-global
/// state root for a standalone single-strategy boot.
pub(super) fn quarantine_journal_path(namespace_root: Option<&Path>) -> std::io::Result<PathBuf> {
    match namespace_root {
        Some(root) => Ok(root.join(gap_quarantine_journal::JOURNAL_FILE_NAME)),
        None => degenbot_runs::resolve_state_root()
            .map(|root| root.join(gap_quarantine_journal::JOURNAL_FILE_NAME)),
    }
}

/// Reload the durable quarantine journal and re-park the still-pending frames
/// exactly as they left: a tracked park re-enters tracked, a tentative park
/// re-enters tentative with its consumption evidence. Nothing is dropped for
/// age or for a closed nonce -- the head-advance FSM tick classifies closed
/// nonces (one receipt probe) and waits for finality.
///
/// Returns the append handle (None when persistence is unavailable -- a journal
/// problem must never abort the bot). A missing journal, an unreadable one, and
/// corrupt lines are all non-fatal.
fn reload_quarantine(
    quarantine: &mut Quarantine,
    namespace_root: Option<&Path>,
) -> Option<QuarantineJournal> {
    let path = match quarantine_journal_path(namespace_root) {
        Ok(path) => path,
        Err(error) => {
            tracing::warn!(%error, "quarantine journal root unavailable - persistence off");
            return None;
        }
    };
    let read = match gap_quarantine_journal::read_pending(&path) {
        Ok(read) => read,
        Err(error) => {
            tracing::warn!(%error, path = %path.display(), "quarantine journal unreadable - starting empty");
            return QuarantineJournal::open(&path).ok();
        }
    };
    if read.skipped > 0 {
        tracing::warn!(
            skipped = read.skipped,
            path = %path.display(),
            "quarantine journal corrupt lines skipped"
        );
    }
    let mut reparked: Vec<ParkRecord> = Vec::new();
    let mut tentative = 0usize;
    let mut dropped = 0usize;
    for record in &read.pending {
        match record.to_parked_frame() {
            Ok(frame) => {
                let hash = frame.hash();
                quarantine.push(frame);
                if let Some(consumed) = record.tentative {
                    quarantine.enter_tentative(hash, consumed.to_consumed());
                    tentative += 1;
                }
                reparked.push(record.clone());
            }
            Err(error) => {
                dropped += 1;
                tracing::warn!(
                    tx = %record.hash,
                    %error,
                    "quarantine reload record undecodable - dropped"
                );
            }
        }
    }
    if let Err(error) = gap_quarantine_journal::compact(&path, &reparked) {
        tracing::warn!(%error, path = %path.display(), "quarantine journal compaction failed");
    }
    tracing::info!(
        journal = %path.display(),
        loaded = read.pending.len(),
        reparked = reparked.len(),
        tentative,
        degraded = read.degraded,
        dropped,
        skipped = read.skipped,
        "quarantine journal reloaded"
    );
    QuarantineJournal::open(&path).ok()
}

/// Why the driver loop returned: the one terminal fact, total over every
/// exit the loop has.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoopEnd {
    /// A stop request (or the kill switch) ended the loop.
    Requested,
    /// The loop finished the work it booted with — a dry-run over a capture.
    Completed,
    /// The loop could not run: the wiring failure that ended it, which the
    /// host records as its tombstone.
    Failed(String),
}

#[derive(Debug)]
pub(super) struct LoopShared {
    stop: StopLatch,
    end: ParkingMutex<Option<LoopEnd>>,
}

impl LoopShared {
    pub(super) fn new(stop: StopLatch) -> Self {
        stop.declare(StopPosture::Drained);
        Self {
            stop,
            end: ParkingMutex::new(None),
        }
    }

    /// Record the loop's terminal fact exactly once and close its stop latch, so
    /// a request after the return is refused instead of resurrecting the loop.
    /// Both writes are this one door, which is why the reported end and the
    /// stop refusal can never disagree.
    pub(super) fn finish(&self, end: LoopEnd) {
        self.stop.close();
        let mut slot = self.end.lock();
        if slot.is_none() {
            *slot = Some(end);
        }
    }

    pub(super) fn ended(&self) -> Option<LoopEnd> {
        self.end.lock().clone()
    }

    pub(super) fn stop_requested(&self) -> bool {
        self.stop.requested()
    }
}

/// The loop future the handle drives. Boxed so the handle owns it without the
/// bin naming the driver's generic stack. Deliberately NOT `Send`: the loop's
/// replay stack holds `Rc`-backed buffers, so a host drives it on a dedicated
/// single-thread runtime (a standalone boot polls it inline).
type RunFuture = Pin<Box<dyn Future<Output = LoopEnd> + 'static>>;

/// A started driver loop. [`wait`](Self::wait) drives it to its terminal
/// fact; [`stop`](Self::stop) requests an early exit.
pub struct DriverHandle {
    pub(super) shared: Arc<LoopShared>,
    pub(super) run: RunFuture,
}

impl DriverHandle {
    /// How the loop ended, once it has returned.
    #[must_use]
    pub fn ended(&self) -> Option<LoopEnd> {
        self.shared.ended()
    }

    /// Request the loop stop. The flag stays armed across repeated calls;
    /// only a loop that has already returned refuses.
    ///
    /// # Errors
    ///
    /// [`DriverStopRefusal::AlreadyEnded`] once the loop has returned.
    pub fn stop(&self) -> Result<(), DriverStopRefusal> {
        self.shared.stop.request()
    }

    /// Drive the driver loop to completion and hand back how it ended. Polled
    /// inline by the bin, so a driver panic unwinds the caller rather than
    /// being swallowed by a task boundary.
    pub async fn wait(self) -> LoopEnd {
        self.run.await
    }
}

/// The owned boot products the loop needs; grouping them keeps the loop
/// signature readable and keeps the boot/loop split explicit.
struct LoopBoot {
    provider: Arc<AlloyProvider>,
    execution: crate::execution_context::ExecutionContext,
    runtime: MarketContext,
    strategy: BackrunStrategy,
    pl: PipelineConfig,
    dispatcher: Arc<Mutex<Dispatcher>>,
    nonce_lane: Arc<NonceLane<SubmissionLedger>>,
    signer: Option<TxSigner>,
    gap_probe: crate::gap_probe::GapProbe,
    sim_provider: Arc<AlloyProvider>,
    fixture_frames: Option<Vec<degenbot_eventhub::PendingTx>>,
    namespace_root: Option<PathBuf>,
    /// The hosted pending-tx stream this arm drains: the typed view over the
    /// arm's own source kind's hub ring, minted by the process's hosted
    /// sources at boot. `None` keeps a dry-run-only boot feed-free.
    stream: Option<PendingTxStream>,
    /// The price the boot proved at its head: the loop's first bid price,
    /// replaced by every head advance.
    priced: PricedHead,
}

/// The backrun driver entry point.
pub struct BackrunDriver;

impl BackrunDriver {
    /// Boot the driver and return a handle whose [`DriverHandle::wait`] runs it.
    ///
    /// The strategy-owned boot product and host-minted hub are consumed for the
    /// driver's lifetime; boot failures panic exactly as the single-driver bin
    /// did, so the caller's panic behavior is unchanged. Multiple drivers may
    /// attach to one hub: each drains its own source kind's ring, hosted once
    /// per process by the hosted sources.
    ///
    /// # Panics
    ///
    /// The driver boot panics on a malformed config (an unreadable or malformed
    /// key file, an unparseable executor/owner address, or a failed head
    /// fetch), preserving the single-driver bin's loud-failure behavior. Every
    /// key-file panic names the facet's config row AND the file it read, so the
    /// message identifies both the row to fix and the path the boot resolved.
    ///
    /// # Errors
    ///
    /// [`BackrunBootError::SimEndpoint`] when the bundle-sim endpoint cannot be
    /// turned into a client. An endpoint no transport can dial is a boot the
    /// host can report and act on, not a panic: a socket path or a
    /// scheme-spelled node is a valid answer here, and a `localhost:8545`
    /// typo is an operator error with a typed refusal.
    ///
    /// [`BackrunBootError::WalletGasPriceTransport`] or
    /// [`BackrunBootError::WalletGasPriceMissingBlock`] when the initial
    /// wallet gas-price read fails: the boot refuses rather than pricing the
    /// wallet cost from a default.
    #[expect(
        clippy::too_many_lines,
        reason = "the boot composition reads top-to-bottom: sim, signer, fixture, Aave admission, runtime, pricing"
    )]
    pub async fn start(
        strategy: BackrunStrategyBoot,
        head_source: HeadSubscription,
        namespace_root: Option<PathBuf>,
        nonce_lane: Arc<NonceLane<SubmissionLedger>>,
        stream: Option<PendingTxStream>,
        stop: StopLatch,
    ) -> Result<DriverHandle, BackrunBootError> {
        let BackrunStrategyBoot {
            ecosystem,
            cfg,
            execution,
            connector_db,
            connector_held,
            token_catalog,
            kit,
            provider,
            chain_id,
            capability,
            ..
        } = strategy;
        let provider = provider.expect("a resolved strategy boot carries its node join");
        let chain_id = chain_id.expect("a resolved strategy boot names its node join's chain");
        let capability =
            capability.expect("a resolved strategy boot carries its node join's dialer");
        let sim_provider =
            bundle_sim_provider(capability.as_ref(), &provider, &cfg, chain_id).await?;
        // The gap-boundary probe samples the chain node's pending-pool lanes
        // whenever a frame claims a nonce ahead of the parent state.
        let gap_probe = crate::gap_probe::GapProbe::new(Arc::clone(&sim_provider));

        // Bid mode legality was already decided in `decide`; the signer only
        // loads when the key material exists so observe-only runs need none.
        // A fatal key file is a panic (the single-driver bin's loud failure),
        // and two backrun facets can both name one: the message carries the
        // facet's config row and the file it read, or an operator is left
        // guessing which row to fix and which path the boot resolved.
        let facet = match ecosystem {
            BackrunEcosystem::Mevblocker => "strategy.mevblocker_backrun.key_file",
            BackrunEcosystem::Txpool => "strategy.txpool_backrun.key_file",
        };
        let signer: Option<TxSigner> = cfg.key_file.as_ref().map(|p| {
            let hex = std::fs::read_to_string(p)
                .unwrap_or_else(|error| panic!("{facet} {} is unreadable: {error}", p.display()))
                .trim()
                .to_string();
            TxSigner::from_key_hex(&hex, 1).unwrap_or_else(|error| {
                panic!("{facet} {} is not a secp256k1 key: {error}", p.display())
            })
        });

        // Dry-run (offline-review): a captured frame JSONL replaces the live
        // feed — the capture's frames are processed once, in order.
        let fixture_frames = cfg.dry_run_jsonl.as_ref().map(|p| {
            let frames = load_fixture_frames(p);
            tracing::info!(frames = frames.len(), path = %p.display(), "dry-run fixture loaded");
            frames
        });

        // The offline fixture's pinned head: with the `fixture_head` facet set
        // the dry-run replays captured frames against the chain view they were
        // pending in (the capture's `stages` records carry it) instead of the
        // live tip. `None` falls back to the fetched head.
        let fixture_head = cfg.fixture_head;
        if fixture_head.is_some() {
            tracing::info!(fixture_head = ?fixture_head, "fixture head pinned");
        }

        // The strategy runtime OWNS the frame-surviving caches (token joins,
        // warm-code cache) and views the boot-resolved kit for the ingress +
        // discovery handles; each frame gets a fresh planning Workspace scope
        // (see frame_pipeline's module doc for the split).
        // The declared Aave dependency (ADR-112 D7): the startup admission
        // runs HERE, before the driver starts, and only for a facet that
        // declared Aave market DB state — a pool-only facet composes no gate
        // and imposes no updater requirement.
        let aave_gate = crate::aave_state::compose_boot_gate(
            &cfg.aave_markets,
            connector_db.as_ref(),
            provider.as_ref(),
        )
        .await
        .map_err(BackrunBootError::AaveAdmission)?;
        let runtime = MarketContext::new(1, token_catalog, kit, cfg.connectors, cfg.cycle_max_hops)
            .with_connector_held(connector_held)
            .with_aave_gate(aave_gate);
        let strategy = BackrunStrategy::new(execution);
        // The sim oracle's caller identity: the executor is OWNER-gated
        // (`execute()` asserts msg.sender == OWNER_ADDR), so the simulated
        // call must come from the OPERATOR address -- never the target tx's
        // original sender. The bid tx itself is signed by the operator key,
        // so sim-from == tx-from. The address is the facet's declared
        // `operator` key (one typed home; its default is the deployed
        // backrun executor's owner), so this reads config, never an
        // environment of its own.
        let owner: Address = cfg
            .operator
            .parse()
            .expect("the facet's operator is a valid address");
        let boot_priced = initial_priced_head(provider.as_ref()).await?;
        let wallet_gas_cost_wei = Arc::new(std::sync::atomic::AtomicU64::new(
            u64::try_from(wallet_gas_cost(boot_priced, &cfg)).unwrap_or(u64::MAX),
        ));
        let pl = PipelineConfig {
            execution,
            owner,
            bribe_bips: cfg.bribe_bips,
            wallet_gas_cost_wei,
            gas_floor_wei: U256::from(cfg.gas_floor_wei),
            // Historical mode only when the dry-run actually pinned a head: the
            // live sim gate evaluates at `latest` and would diverge otherwise.
            fixture_mode: fixture_frames.is_some() && fixture_head.is_some(),
        };
        let fetched_head = provider.get_block_number().await.expect("head block fetch");
        // Fixture mode pins the dispatcher (and, below, the replay handle) to the
        // capture head so the scratch's reads answer the historical chain view.
        let replay_head = if fixture_frames.is_some() {
            fixture_head.unwrap_or(fetched_head)
        } else {
            fetched_head
        };
        let dispatcher = Arc::new(Mutex::new(Dispatcher::for_block(replay_head)));
        // Seed the authority from the chain's next nonce for the operator
        // account: the driver's first stamp must never re-issue a nonce the
        // chain has already consumed. A facet that loaded no signer stamps no
        // nonce, so it has nothing to seed; a signing facet whose read fails
        // refuses the boot, because zero claims the chain has consumed nothing.
        if let Some(signer) = signer.as_ref() {
            let operator_nonce = provider
                .get_transaction_count(&signer.address(), None)
                .await
                .map_err(|error| BackrunBootError::OperatorNonce {
                    chain_id,
                    reason: error.to_string(),
                })?;
            nonce_lane.authority().observe_confirmed(operator_nonce);
        }

        tracing::info!(
            bid_mode = cfg.bid_mode_legal(),
            budget = %cfg.budget_wei,
            stop_file = %cfg.stop_file.display(),
            "backrun driver starting"
        );

        let boot = LoopBoot {
            provider,
            execution,
            runtime,
            strategy,
            pl,
            dispatcher,
            nonce_lane,
            signer,
            gap_probe,
            sim_provider,
            fixture_frames,
            namespace_root,
            stream,
            priced: boot_priced,
        };
        let shared = Arc::new(LoopShared::new(stop));
        let run_shared = Arc::clone(&shared);
        let run = Box::pin(async move {
            let end = Box::pin(drive(cfg, head_source, boot, Arc::clone(&run_shared))).await;
            run_shared.finish(end.clone());
            end
        });
        Ok(DriverHandle { shared, run })
    }
}

/// The bundle-sim provider: the facet's `sim_url` when it named one, else the
/// node the driver signs against — so the sim reads the same connection by
/// default rather than opening a second one.
///
/// READ/SIM ONLY: `eth_callMany` never broadcasts, and this provider is passed
/// nothing else. The sim MUST run on an endpoint that actually serves
/// `eth_callMany`; `MEVBlocker`'s `/fast` http tier answers method-missing for
/// it, so the node is the fallback and /fast stays available as an explicit
/// override. An override is dialed by the caller's injected capability, which
/// is why a socket path is as good an answer here as an http url.
async fn bundle_sim_provider(
    capability: &dyn NodeCapability,
    node: &Arc<AlloyProvider>,
    cfg: &BackrunConfig,
    chain_id: u64,
) -> Result<Arc<AlloyProvider>, BackrunBootError> {
    let endpoint = cfg.sim_url.clone().unwrap_or_else(|| cfg.rpc_url.clone());
    if endpoint == cfg.rpc_url {
        return Ok(Arc::clone(node));
    }
    capability
        .request_provider(&endpoint, chain_id)
        .await
        .map_err(|reason| BackrunBootError::SimEndpoint { endpoint, reason })
}

/// The head-advance price gate: `head` becomes handled - dispatcher
/// advanced, the loop's cursor moved, the compose gate committed - only
/// when its price was proven fresh, and the proven `PricedHead` is what the
/// frames at that head bid at. A failed refresh hands the typed refusal back
/// with nothing touched, so the caller skips that head and nothing at it
/// composes at the previous cost. A full header prices from its own metadata,
/// so the gate needs no second read; a number-only poll reads the block
/// instead.
pub(super) async fn advance_priced_head<R: BlockFeeReader + ?Sized>(
    reader: &R,
    head: &Head,
    cfg: &BackrunConfig,
    wallet_gas_cost_wei: &AtomicU64,
    dispatcher: &Mutex<Dispatcher>,
    current_block: &mut u64,
) -> Result<PricedHead, BackrunBootError> {
    let proven = priced_head_for_head(reader, head).await?;
    wallet_gas_cost_wei.store(
        u64::try_from(wallet_gas_cost(proven, cfg)).unwrap_or(u64::MAX),
        Ordering::Relaxed,
    );
    dispatcher
        .lock()
        .expect("dispatcher mutex poisoned")
        .advance_block(proven.number);
    *current_block = proven.number;
    Ok(proven)
}

/// The loop's head step: the next observed head advance, or one paced
/// iteration with none.
///
/// A closed clock paces instead of spinning: the source can deliver no more
/// heads, and this loop never polls the chain itself.
pub(super) async fn await_head_advance(head_source: &mut HeadSubscription) -> Option<Head> {
    match tokio::time::timeout(HEAD_WATCH_WAIT, head_source.changed()).await {
        Ok(Ok(())) => head_source.borrow_and_update(),
        Ok(Err(_)) => {
            tracing::warn!("head source closed - pacing until it recovers");
            tokio::time::sleep(HEAD_WATCH_WAIT).await;
            None
        }
        Err(_) => None,
    }
}

/// The driver loop. Everything here is loop-local: the replay handle borrows
/// only the loop's own runtime, never a host handle.
#[expect(
    clippy::too_many_lines,
    reason = "the driver loop reads top-to-bottom and the slot/feed selection rides here"
)]
async fn drive(
    cfg: BackrunConfig,
    mut head_source: HeadSubscription,
    boot: LoopBoot,
    shared: Arc<LoopShared>,
) -> LoopEnd {
    let LoopBoot {
        provider,
        execution,
        mut runtime,
        mut strategy,
        pl,
        dispatcher,
        nonce_lane,
        signer,
        gap_probe,
        sim_provider,
        fixture_frames,
        namespace_root,
        stream,
        mut priced,
    } = boot;
    // The per-block replay handle: rebuilt whenever the observed head
    // advances (the scratch stack pins the head's own exact anchor — the hash
    // of the header the rebuild reads — and frames run in the NEXT block's env).
    // The sim DB's membership view is the boot
    // registry (or a state-less no-op when the discovery lane is shut); the
    // driver carries no engine state, so the divergence observer is inert.
    // The shared warm cache carries the cross-block bytecode/account caches
    // across rebuilds.
    let oracle_holder = runtime.registry().cloned();
    let oracle: &dyn degenbot_substrate::SimAnchorOracle = match oracle_holder.as_deref() {
        Some(registry) => registry,
        None => &degenbot_substrate::NO_SIM_ANCHOR,
    };
    let mut current_block = dispatcher
        .lock()
        .expect("dispatcher mutex poisoned")
        .current_block();
    let mut handle: Option<Evm2BlockSimHandle<'_>> = build_block_handle(
        &provider,
        current_block,
        priced.base_fee_next,
        &execution,
        &runtime.warm_cache,
        oracle,
    )
    .await;
    if handle.is_none() {
        tracing::warn!(
            "replay handle build failed - frames observe replay_unavailable until it recovers"
        );
    }

    let mut spent = U256::ZERO;

    let mut quarantine = Quarantine::new();

    let mut gap_park_memo: GapParkMemo = None;

    if let Some(frames) = fixture_frames {
        // Dry-run over the capture: every frame processed once, in order.
        for ev in &frames {
            if cfg.stop_file.exists() || shared.stop_requested() {
                tracing::info!("kill switch present - halting dry-run");
                return LoopEnd::Requested;
            }
            // No age gate exists: a captured frame (by definition old) runs
            // the full funnel exactly like a fresh one.
            run_frame(
                ev,
                FEED_PREFIX,
                &mut runtime,
                &mut strategy,
                &provider,
                &sim_provider,
                &cfg,
                &pl,
                &mut handle,
                current_block,
                priced,
                &mut spent,
                &dispatcher,
                &nonce_lane,
                signer.as_ref(),
                &gap_probe,
                &mut quarantine,
                None,
                &mut gap_park_memo,
            )
            .await;
        }
        tracing::info!("dry-run fixture complete - halting");
        return LoopEnd::Completed;
    }

    // Reload the durable quarantine before servicing any frame, so a restart
    // resumes the parked set.
    let mut quarantine_journal = reload_quarantine(&mut quarantine, namespace_root.as_deref());

    // Live mode: the arm drains the typed stream the process's hosted
    // sources minted for its source kind at boot — the MEVBlocker searcher
    // feed's ring or the txpool feed's, never a merged corpus. The frame
    // pipeline stays feed-agnostic over the same typed events.
    let Some(feed) = stream else {
        tracing::error!("{MISSING_FEED} - halting");
        return LoopEnd::Failed(String::from(MISSING_FEED));
    };

    // The head clock is hosted too: the session claimed the hub's one head
    // source and handed this loop its subscription at attach, so the clock is
    // always present — a closed clock paces, it never disappears.

    loop {
        if cfg.stop_file.exists() || shared.stop_requested() {
            tracing::info!("kill switch present - halting");
            break;
        }
        // The hosted head clock resolves on a header's arrival; the 2s bound
        // keeps the frame feed serviced while the head is quiet. The stale
        // fallback poller lives in the hosted sources: a stale or closed
        // source just paces this loop until the clock recovers, and the loop
        // never polls the chain itself.
        let next_head = await_head_advance(&mut head_source).await;

        if let Some(head) = next_head {
            if head.number() > current_block {
                // A failed gas-price refresh is no price evidence: the head
                // is skipped unprocessed, so nothing at it composes at the
                // previous cost and no state claims it was handled.
                match advance_priced_head(
                    provider.as_ref(),
                    &head,
                    &cfg,
                    &pl.wallet_gas_cost_wei,
                    &dispatcher,
                    &mut current_block,
                )
                .await
                {
                    Ok(proven) => priced = proven,
                    Err(error) => {
                        tracing::warn!(
                            "gas-price refresh failed - head {} skipped: {error}",
                            head.number()
                        );
                        continue;
                    }
                }
                match build_block_handle(
                    &provider,
                    head.number(),
                    priced.base_fee_next,
                    &execution,
                    &runtime.warm_cache,
                    oracle,
                )
                .await
                {
                    Some(h) => handle = Some(h),
                    None => {
                        tracing::warn!(
                            "replay handle rebuild failed - frames observe replay_unavailable"
                        );
                    }
                }

                // ── frame-liveness FSM tick ─────────────────────────────
                // 1. Classify every tracked frame whose sender nonce reached
                //    the claim: ONE receipt probe on the frame's own hash
                //    decides MinedAt vs SlotTakenAt. No clock is consulted; a
                //    classification failure leaves the frame tracked for the
                //    next head.
                for sender in quarantine.senders() {
                    // Evidence-only nonce lane: u64::MAX as a FAILURE default
                    // would fabricate consumption for every tracked frame of
                    // the sender - a failed read skips the tick, holding every
                    // frame instead.
                    let Some(head_nonce) = typed_nonce_lane_evidence(
                        sim_provider
                            .get_transaction_count(
                                &sender,
                                Some(BlockId::Number(BlockNumberOrTag::Latest)),
                            )
                            .await,
                    ) else {
                        tracing::warn!(sender = ?sender, "head-nonce read failed - sender tick skipped");
                        continue;
                    };
                    // ONE pending-lane read; a failure is NO evidence and
                    // degrades this tick to the latest-lane behavior rather
                    // than skipping the sender's frames entirely.
                    let pending_count = typed_nonce_lane_evidence(
                        sim_provider
                            .get_transaction_count(
                                &sender,
                                Some(BlockId::Number(BlockNumberOrTag::Pending)),
                            )
                            .await,
                    );
                    let pool_known_gap =
                        pool_known_gap_for_tick(&quarantine, sender, head_nonce, pending_count);
                    // With a guard recorded for this sender, fetch the
                    // pool-known predecessors' content identity so a same-nonce
                    // replacement re-arms instead of suppressing. A failed
                    // prefetch is no content evidence: the guard falls back to
                    // the nonce + boundary comparison.
                    let predecessor_content =
                        if !pool_known_gap.is_empty() && quarantine.has_guard_for_sender(sender) {
                            hydrate_predecessors(&sim_provider, sender, &pool_known_gap)
                                .await
                                .map_or_else(|_| Vec::new(), |prefix| prefix.content())
                        } else {
                            Vec::new()
                        };
                    for (frame, decision) in quarantine.poll_with_content(
                        sender,
                        head_nonce,
                        &pool_known_gap,
                        &predecessor_content,
                    ) {
                        match decision {
                            QuarantineDecision::NonceConsumed => {
                                let Some(consumed) =
                                    classify_consumption(&provider, &sim_provider, &frame).await
                                else {
                                    tracing::warn!(
                                        tx = %frame.hash(),
                                        "nonce-consumption classification failed - frame stays tracked"
                                    );
                                    continue;
                                };
                                if !quarantine.enter_tentative(frame.hash(), consumed) {
                                    continue;
                                }
                                if let Some(journal) = quarantine_journal.as_mut() {
                                    if let Err(error) = journal.record_tentative(
                                        frame.hash(),
                                        consumed,
                                        now_unix_ms(),
                                    ) {
                                        tracing::warn!(%error, "tentative record not journaled");
                                    }
                                }
                                trace_jsonl(
                                    "nonce_consumed",
                                    serde_json::json!({
                                        "tx": frame.hash().to_string(),
                                        "sender": format!("0x{:x}", frame.from()),
                                        "mined": consumed.mined(),
                                        "block": consumed.block(),
                                        "block_hash": consumed.block_hash().to_string(),
                                    }),
                                );
                                if consumed.mined() {
                                    tracing::info!(
                                        tx = %frame.hash(),
                                        reason = "already_settled",
                                        block = consumed.block(),
                                        "observe"
                                    );
                                }
                            }
                            QuarantineDecision::Rescue { predecessors } => {
                                trace_jsonl(
                                    "quarantine",
                                    serde_json::json!({
                                        "action": "rescue_reentered",
                                        "tx": frame.hash().to_string(),
                                        "predecessors": predecessors.len(),
                                        "predecessor_nonces": predecessors.clone(),
                                    }),
                                );
                                // A non-empty prefix is the pool-pred case: the
                                // gap's txs must all hydrate before the frame
                                // can advance. A transport error or a null
                                // lookup is transient; a returned shape that
                                // cannot decode is permanent for this lane.
                                let mut prefix_txs: Vec<ReplayableTx> = Vec::new();
                                let mut prefix_hashes: Vec<B256> = Vec::new();
                                if !predecessors.is_empty() {
                                    match hydrate_predecessors(
                                        &sim_provider,
                                        frame.from(),
                                        &predecessors,
                                    )
                                    .await
                                    {
                                        Ok(hydrated) => {
                                            trace_jsonl(
                                                "quarantine",
                                                serde_json::json!({
                                                    "action": "rescue_hydrated",
                                                    "tx": frame.hash().to_string(),
                                                    "predecessors": hydrated.txs.len(),
                                                }),
                                            );
                                            prefix_txs = hydrated.txs;
                                            prefix_hashes = hydrated.hashes;
                                        }
                                        Err(HydrationFailure::Transient(reason)) => {
                                            trace_jsonl(
                                                "quarantine",
                                                serde_json::json!({
                                                    "action": "rescue_hydration_failed",
                                                    "tx": frame.hash().to_string(),
                                                    "predecessor_nonces": predecessors.clone(),
                                                    "reason": reason,
                                                    "permanent": false,
                                                }),
                                            );
                                            tracing::warn!(
                                                tx = %frame.hash(),
                                                reason = reason,
                                                "pool-pred predecessor hydration failed - transient"
                                            );
                                            route_failed_hydration(
                                                &frame,
                                                &mut quarantine,
                                                quarantine_journal.as_mut(),
                                            );
                                            continue;
                                        }
                                        Err(HydrationFailure::Structural { reason, hashes }) => {
                                            route_unhydratable_hydration(
                                                &frame,
                                                &predecessors,
                                                &hashes,
                                                reason,
                                                &mut quarantine,
                                                quarantine_journal.as_mut(),
                                            );
                                            continue;
                                        }
                                    }
                                }
                                // Re-enter the funnel exactly as the feed loop
                                // does, with the same context. `run_frame`
                                // owns its own spent/consumption accounting, so
                                // nothing is double-counted here. Only a
                                // complete park is ever rescued (`poll` reports
                                // a wireless park as `WireLost`), so the event
                                // rebuild is the complete arm's alone.
                                let Some(complete) = frame.complete() else {
                                    tracing::warn!(
                                        tx = %frame.hash(),
                                        reason = frame
                                            .degraded_reason()
                                            .map_or("", crate::gap_quarantine::MissingWire::as_str),
                                        "rescue decision for a park with no wire - ignored"
                                    );
                                    continue;
                                };
                                let ev = complete.to_event();
                                let outcome = run_frame(
                                    &ev,
                                    &prefix_txs,
                                    &mut runtime,
                                    &mut strategy,
                                    &provider,
                                    &sim_provider,
                                    &cfg,
                                    &pl,
                                    &mut handle,
                                    current_block,
                                    priced,
                                    &mut spent,
                                    &dispatcher,
                                    &nonce_lane,
                                    signer.as_ref(),
                                    &gap_probe,
                                    &mut quarantine,
                                    quarantine_journal.as_mut(),
                                    &mut gap_park_memo,
                                )
                                .await;
                                // The caller observed the re-park, so it can key
                                // the suppression guard on the boundary the
                                // re-park actually carried. A nonce-blocked bid
                                // is deliberately NOT guarded: its retry is the
                                // point of the park, and an identical-rescue
                                // guard would freeze the frame until the
                                // predecessor content changed. The head clock
                                // (one polled re-entry per advance) and the
                                // journal's `(hash, boundary)` dedup are its
                                // bound instead.
                                if outcome == FrameOutcome::GapPending {
                                    if let Some(boundary) =
                                        quarantine.expected_boundary(frame.hash())
                                    {
                                        quarantine.record_repark_guard_with_content(
                                            frame.hash(),
                                            &predecessors,
                                            &prefix_hashes,
                                            boundary,
                                        );
                                    }
                                }
                                if outcome == FrameOutcome::PredecessorMalformed {
                                    // A predecessor that cannot run as fetched
                                    // blocks the pool-pred lane, not the frame:
                                    // record the structural guard WITH content so
                                    // a replaced predecessor re-arms, and keep
                                    // the frame parked (Transient). The frame's
                                    // quarantine life is never resolved.
                                    route_unhydratable_hydration(
                                        &frame,
                                        &predecessors,
                                        &prefix_hashes,
                                        "malformed_predecessor",
                                        &mut quarantine,
                                        quarantine_journal.as_mut(),
                                    );
                                } else {
                                    journal_reentry_outcome(
                                        &frame,
                                        reentry_outcome(outcome),
                                        &mut quarantine,
                                        quarantine_journal.as_mut(),
                                    );
                                }
                            }
                            QuarantineDecision::StillWaiting { unknown } => {
                                trace_jsonl(
                                    "quarantine",
                                    serde_json::json!({"action": "still_waiting",
                                        "tx": frame.hash().to_string(),
                                        "unknown_nonces": unknown,
                                    }),
                                );
                            }

                            QuarantineDecision::WireLost { reason } => {
                                // Identity only: no wire to replay, so no
                                // rescue exists. One hold per head advance; the
                                // frame stays tracked until chain proof.
                                trace_jsonl(
                                    "quarantine",
                                    serde_json::json!({"action": "wire_lost",
                                        "tx": frame.hash().to_string(),
                                        "sender": format!("0x{:x}", frame.from()),
                                        "reason": reason.as_str(),
                                        "claimed_nonce": frame.claimed_nonce(),
                                    }),
                                );
                            }
                        }
                    }
                }

                // 2. Reorg check: one canonical-hash read per DISTINCT
                //    tentative block; a mismatch (or a vanished block)
                //    revives its frames back to Tracked.
                for (block, recorded_hash) in quarantine.tentative_blocks() {
                    let canonical = canonical_block_hash(&provider, block).await;
                    for frame in quarantine.check_reorg(block, canonical) {
                        trace_jsonl(
                            "reorg_revived",
                            serde_json::json!({
                                "tx": frame.hash().to_string(),
                                "block": block,
                                "recorded_hash": recorded_hash.to_string(),
                                "canonical_hash": canonical.map(|h| h.to_string()),
                            }),
                        );
                        tracing::info!(
                            tx = %frame.hash(),
                            block,
                            "reorg revived - frame back to tracked"
                        );
                    }
                }

                // 3. Finality: ONE `finalized` tag read per head advance; a
                //    tentative block at or below the tag is dead for good.
                if let Some(finalized) = finalized_block_number(&provider).await {
                    for (frame, consumed) in quarantine.check_finalized(finalized) {
                        let (resolution, reason) = if consumed.mined() {
                            (Resolution::MinedFinalized, "mined_finalized")
                        } else {
                            (Resolution::SlotTakenFinalized, "slot_taken_finalized")
                        };
                        if let Some(journal) = quarantine_journal.as_mut() {
                            let resolved_unix_ms = now_unix_ms();
                            if let Err(error) =
                                journal.record_resolve(frame.hash(), resolution, resolved_unix_ms)
                            {
                                tracing::warn!(%error, "finalized tombstone not journaled");
                            }
                            let archived = ResolutionArchiveRecord::new(
                                &frame,
                                ArchivedResolution::from_journal(resolution),
                                resolved_unix_ms,
                            )
                            .with_consumption(consumed)
                            .with_finalized_block(finalized);
                            if let Err(error) = journal.record_resolution(&archived) {
                                tracing::warn!(%error, "finalized resolution not archived");
                            }
                        }
                        trace_jsonl(
                            "finalized",
                            serde_json::json!({
                                "tx": frame.hash().to_string(),
                                "reason": reason,
                                "mined": consumed.mined(),
                                "block": consumed.block(),
                                "finalized": finalized,
                            }),
                        );
                        tracing::info!(
                            tx = %frame.hash(),
                            mined = consumed.mined(),
                            block = consumed.block(),
                            finalized,
                            "frame finalized"
                        );
                    }
                }
            }
        }

        for ev in feed.drain() {
            if cfg.stop_file.exists() || shared.stop_requested() {
                tracing::info!("kill switch present - halting");
                break;
            }
            run_frame(
                &ev,
                FEED_PREFIX,
                &mut runtime,
                &mut strategy,
                &provider,
                &sim_provider,
                &cfg,
                &pl,
                &mut handle,
                current_block,
                priced,
                &mut spent,
                &dispatcher,
                &nonce_lane,
                signer.as_ref(),
                &gap_probe,
                &mut quarantine,
                quarantine_journal.as_mut(),
                &mut gap_park_memo,
            )
            .await;
        }
    }
    LoopEnd::Requested
}
