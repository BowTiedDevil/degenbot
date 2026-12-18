//! The `dispatch_and_submit` orchestration + `eth_sendRawTransaction`
//! broadcast + `eth_feeHistory` percentile fetch.
//!
//! The submit tail of a dispatched candidate: the mutual-exclusivity guard, the
//! `dry_run` / `inject_code` skip, the claim nonce, the fee finalization, the
//! access-list re-computation, sign + broadcast, the pool reservation, and the
//! monitor spawn — plus the block-apply `eth_feeHistory` fetch.
//!
//! This is the orchestration that owns the GIL release across the async
//! sign+broadcast slice (ADR-005 — "Python is the cockpit, Rust is the
//! engine"). Owning the sign+broadcast in Rust releases the GIL across the
//! per-tx RPCs (the "GIL?" win).
//!

// Solidity/EVM + Rust-ecosystem identifiers (eth_sendRawTransaction,
// eth_feeHistory, EIP-1559, maxFeePerGas, etc.) are ubiquitous here.

use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, Mutex};

use alloy::eips::{BlockId, BlockNumberOrTag};
use alloy::primitives::{Address, Bytes, B256, U256};
use alloy::rpc::types::TransactionRequest;
use serde_json::json;

use degenbot_execution::CandidateId;
use degenbot_rpc::provider::AlloyProvider;

use crate::delivery::{classify_delivery_failure, DeliveryFailureClass, DeliveryVerdict};
use crate::dispatcher::{Dispatcher, PoolKey};
use crate::fee::finalize_fees;
use crate::monitor::{
    monitor_pending_transaction_default, MonitorOutcome, ReceiptProbe, SubmittedTx,
};
use crate::params::TxParams;
use crate::signer::TxSigner;
use crate::submission_ledger::SubmissionLedger;
use degenbot_substrate::nonce::{
    BroadcastExpiryVerdict, DeclineKind, HeldFees, NonceLane, NonceLease,
};

// ─────────────────────────────────────────────────────────────────────────
// The submit candidate (decoupled from the Simulation `SimResult`)
// ─────────────────────────────────────────────────────────────────────────

/// A pre-submit candidate — the profitable sim result + the resolved path
/// pools (the keys for mutual-exclusivity).
///
/// Decoupled from the simulation crate's `SimResult` on purpose, and it stays
/// decoupled: submission consumes a candidate's economics (profit, gas, fees),
/// its ready-to-sign calldata, and the pools it touches — not the simulation
/// crate's state and journal payloads — so reaching for sim types here would
/// widen this crate's dependency surface to the simulation engine stack and freeze the
/// submit seam against a shape only one caller produces. The umbrella `Bot` /
/// Python driver maps `SimResult` → `SubmitCandidate` at the seam instead
/// (resolving the `path_pools` from `path_info.hops` — `pool_id_hex` for V4,
/// `pool_address` for V2/V3).
///
/// The dispatch fan-out's `gas_profitable` row `(candidate_id, gross, net, gas,
/// tx_params, path_info)` — the record the submit loop iterates.
#[derive(Debug, Clone)]
pub struct SubmitCandidate {
    /// The candidate identity — the solver path bound to the deployment that
    /// produced this result and will send this transaction.
    pub candidate_id: CandidateId,
    /// Gross profit before gas (wei), as the deployment's Assess priced it: the
    /// built-in reports the retained figure the `execute` receipt measures
    /// (`gross_profit − bribe_paid`), and a foreign adapter reports its own.
    pub gross_profit: U256,
    /// Net profit = `gross - gas*(base_fee_next + priority_fee)` (wei).
    pub net_profit: U256,
    /// The simulate's `gasUsed` for the `execute()` call (UN-inflated).
    pub gas_used: u64,
    /// The priority fee the result was priced with: the deployment's own `FeePolicy` fee - the fixed floor by default, the strategy-computed market fee when the deployment selects `FeeSizing::MarketAware`.
    pub priority_fee: u128,
    /// The base fee of the next block (`base_fee_next`).
    pub base_fee_next: u128,
    /// The `execute()` calldata (selector + ABI-wrapped `(bytes, uint256)`).
    pub execute_calldata: Bytes,
    /// The native value (wei) sent with the transaction — the deployment's
    /// Encode part decided it: a contract funded from its own balance sends
    /// none, one that prepays sends its `msg.value`. It travels beside the
    /// calldata because the encoded transaction is one fact.
    pub value: U256,
    /// The transaction's `to`: the execution target of the deployment that
    /// encoded it. A heterogeneous session routes each candidate to its own
    /// contract, so the join stamps the DEPLOYMENT's target here — never a
    /// session-global executor address.
    pub execution_target: Address,
    /// The pre-sim access list (the V2/V3 slot reads warmup). Re-computed by
    /// the submit orchestration with the updated nonce/fees for accuracy —
    /// if that re-computation fails, this list is kept: a failed refresh must
    /// not discard a list that still warms the calls.
    pub access_list: Option<alloy::rpc::types::AccessList>,
    /// The pools this path touches, for mutual-exclusivity: each hop's
    /// `pool_id_hex` for V4, its `pool_address` otherwise.
    pub path_pools: HashSet<PoolKey>,
}

/// Per-candidate `MEVBlocker` bundle context (the bid wiring).
///
/// docs.mevblocker.io/how-to/searchers/bid: the backrun leaves ONLY via
/// `eth_sendBundle` on `wss://searchers.mevblocker.io`, carrying the pending
/// target's hash as `txs[0]` and the signed backrun as `txs[1]`, pinned to
/// the target's block. When this context is present the public mempool and
/// any other relay are BYPASSED — single-destination auction entry.
#[derive(Debug, Clone)]
pub struct BundleTarget {
    /// The searcher WS endpoint (the same socket the feed subscribes on).
    pub stream_url: String,
    /// The pending target transaction's hash (the feed frame's `hash`).
    pub target_tx_hash: B256,
    /// The block the bundle is valid for (dispatch head + 1).
    pub block_number: u64,
}

/// Where one signed transaction is sent.
#[derive(Debug, Clone)]
pub enum SubmissionTarget {
    /// The `MEVBlocker` bundle channel: `eth_sendBundle` on the searcher WS
    /// carrying the pending target's hash as `txs[0]` and the signed backrun
    /// as `txs[1]`, pinned to the target's block. The public mempool and any
    /// other relay are BYPASSED.
    Bundle(BundleTarget),
    /// The public mempool broadcast: the signed bytes fan out to every listed
    /// relay (the read provider when none is listed).
    Public,
    /// The Flashbots-compatible builder-relay bundle: the TARGET's verbatim
    /// signed bytes + the signed backrun as one `eth_sendBundle` HTTPS POST
    /// to every relay (no auction host in the path, no public raw fan-out).
    BuilderRelay {
        /// The builder relay URLs, in fan-out order.
        relays: Vec<String>,
        /// The target tx's verbatim signed bytes (the txpool frame's `raw`).
        target_raw: alloy::primitives::Bytes,
        /// The block the bundle is valid for (dispatch head + 1).
        block_number: u64,
    },
}

/// The bundle relay round-trip budget. One-shot per bid; a dropped bid is a
/// no-cost miss under the revert shield, never a hang.
const BUNDLE_RELAY_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(750);

// ─────────────────────────────────────────────────────────────────────────
// The submit outcome
// ─────────────────────────────────────────────────────────────────────────

/// The typed Skip reason for a not-submitted candidate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkipReason {
    /// Pools already claimed by an in-flight or committed tx this batch.
    PoolsClaimed,
    /// `dry_run` is active — the live submission is skipped. Pools are still
    /// committed to, so the dry-run respects mutual exclusivity.
    DryRun,
    /// `inject_code` is active — the injected contract doesn't exist on-chain,
    /// so live submission is unsafe.
    InjectCode,
    /// The broadcast attempt failed or its delivery fate is unknown — the
    /// record returned for both a definitive failure and a delivery-classifier
    /// `Hold` (the ledger record parked in `DeliveryUnknown`, the nonce still
    /// held because the bytes may be live).
    ///
    /// The candidate is not recorded as submitted; the delivery classifier's
    /// verdict decides whether its nonce stays held or is released.
    BroadcastFailed(String),
    /// The batch could not obtain a nonce: the lane's stamp was declined,
    /// because another strategy holds the slot or because a reservation sits
    /// below the confirmed head.
    ///
    /// The candidate in hand and every candidate behind it in the batch are
    /// recorded with this reason. Nonce contention blocks a candidate, it does
    /// not kill it: a blocked candidate is a retry candidate for its strategy,
    /// while a broadcast failure or a pool collision is final.
    NonceContended,
}

/// The per-candidate submit record (ports the loop's submit + skip outcomes).
#[derive(Debug, Clone, PartialEq)]
pub enum SubmitRecord {
    /// The tx was broadcast — the resulting `tx_hash` + claimed `nonce`.
    Submitted {
        /// The candidate whose transaction was broadcast.
        candidate_id: CandidateId,
        tx_hash: B256,
        nonce: u64,
    },
    /// The candidate was skipped — the typed reason.
    Skipped {
        /// The candidate that did not broadcast.
        candidate_id: CandidateId,
        reason: SkipReason,
    },
}

/// The dispatch+submit outcome — the per-candidate records (ports the loop's
/// accumulated `submitted`/`skipped` tallies the Python logs as the
/// `[dispatch]` summary).
///
/// `records` is the single result channel: [`Self::submitted_count`] and
/// [`Self::skipped_count`] derive from it. The `instruments::record`
/// census events written alongside in `dispatch_and_submit` are a telemetry
/// projection of the same events, not a second result store.
#[derive(Debug, Default)]
pub struct SubmitOutcome {
    /// The per-candidate records, in submit order (profit-descending).
    pub records: Vec<SubmitRecord>,
}

impl SubmitOutcome {
    /// Count of candidates actually broadcast (ports `len(submitted)`).
    #[must_use]
    pub fn submitted_count(&self) -> usize {
        self.records
            .iter()
            .filter(|r| matches!(r, SubmitRecord::Submitted { .. }))
            .count()
    }

    /// Count of candidates skipped (ports the `continue` branches).
    #[must_use]
    pub fn skipped_count(&self) -> usize {
        self.records
            .iter()
            .filter(|r| matches!(r, SubmitRecord::Skipped { .. }))
            .count()
    }
}

// ─────────────────────────────────────────────────────────────────────────
// The submit orchestration
// ─────────────────────────────────────────────────────────────────────────

/// The 1.5× gas safety margin (`int(gas_used * 1.5)`) applied to the
/// simulate's `gasUsed` when building the [`TxParams`].
const GAS_SAFETY_MARGIN: f64 = 1.5;

/// A wei amount as `f64` (saturating at `u128::MAX`; dashboards chart
/// magnitudes, not exact wei). The one wei-to-float conversion for this module.
#[expect(clippy::cast_precision_loss)]
fn wei_to_f64(value: alloy::primitives::U256) -> f64 {
    u128::try_from(value).unwrap_or(u128::MAX) as f64
}

/// A candidate's net profit as `f64` wei.
fn candidate_net_wei(candidate: &SubmitCandidate) -> f64 {
    wei_to_f64(candidate.net_profit)
}

// ─────────────────────────────────────────────────────────────────────────
// The submit pipeline stages
// ─────────────────────────────────────────────────────────────────────────

/// What one submit stage decided for the candidate in hand.
///
/// The payload is generic because the stages carry different things forward:
/// the pre-nonce guards carry nothing, [`SubmitBatch::stamp_nonce`] carries the
/// nonce lease, [`SubmitBatch::build_tx_params`] and
/// [`SubmitBatch::recompute_access_list`] carry the [`TxParams`] carrier, and
/// [`SubmitBatch::deliver`] carries the broadcast hash.
///
/// The third arm is why these stages are not a `Result<_, SkipReason>`: a
/// refused nonce stamp stops the WHOLE batch, while a skip is a per-candidate
/// outcome. A single error type would have to spell the batch abort as a skip
/// reason no consumer acts on.
enum StepVerdict<T> {
    /// Hand the payload to the next stage.
    Continue(T),
    /// Do not submit this candidate — the typed reason, recorded as a skip.
    Skip(SkipReason),
    /// Stop the batch where it stands. The reason is per-candidate: the
    /// candidate in hand and every candidate behind it are recorded with it,
    /// so a stopped batch never drops a candidate without an outcome.
    AbortBatch(SkipReason),
}

/// The batch-scoped state the pipeline stages mutate.
///
/// `committed_pools` is this batch's claim set: the pools of every candidate
/// submitted so far, plus the ones a `dry_run` / `inject_code` skip claimed —
/// a dry run still respects mutual exclusivity. It is distinct from the
/// dispatcher's `pending_pools`, which tracks the cross-batch claims of
/// in-flight transactions.
#[derive(Default)]
struct BatchState {
    committed_pools: HashSet<PoolKey>,
}

impl BatchState {
    /// Claim `pools` for the rest of the batch.
    fn commit(&mut self, pools: &HashSet<PoolKey>) {
        self.committed_pools.extend(pools.iter().cloned());
    }
}

/// One dispatch batch: the invariant per-batch inputs every stage reads, and
/// the ordered pipeline those stages form.
///
/// Every stage runs in this order for each candidate:
///
/// 1. [`Self::sort`] — best-first by net profit.
/// 2. [`Self::record_candidate_economics`] — the per-candidate census prologue.
/// 3. [`Self::guard_mutual_exclusion`] — a claimed pool skips the candidate.
/// 4. [`Self::guard_dry_run`] — a dry run claims the pools and skips.
/// 5. [`Self::guard_inject_code`] — injected code claims the pools and skips.
/// 6. [`Self::stamp_nonce`] — lease the nonce; a refusal stops the batch.
/// 7. [`Self::build_tx_params`] then [`Self::recompute_access_list`] — one
///    [`TxParams`] carrier, mutated across both stages.
/// 8. [`Self::sign_and_record`] — sign, then record the signed stamp.
/// 9. [`Self::deliver`] — the three delivery arms.
/// 10. [`Self::reserve_and_record`] then [`Self::spawn_monitor`] — the
///     commitment.
///
/// The per-batch claim set is NOT a field: [`BatchState`] is threaded through
/// the stages as an explicit argument, so a stage that reaches across candidates
/// says so in its signature. The stages after [`Self::sign_and_record`] cannot
/// skip a candidate — they always continue, and their verdict exists so the
/// loop reads as one pipeline.
/// One delivered submission's identity.
///
/// `tx_hash` is the only hash a receipt probe can resolve: it is the hash of
/// the signed bytes (or the node's echo of it). A bundle channel's own bundle id
/// names an auction entry no chain object carries, so it never travels here —
/// feeding it to the receipt probe is what left a landed backrun unconfirmable
/// and eventually released a consumed nonce. The wire trace keeps that id; this
/// carrier keeps only what the monitor can track.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DeliveredTx {
    /// The submitted transaction's hash — what [`SubmitBatch::spawn_monitor`]
    /// tracks.
    tx_hash: B256,
}

struct SubmitBatch<'a> {
    dispatcher: &'a Arc<Mutex<Dispatcher>>,
    provider: &'a AlloyProvider,
    signer: &'a TxSigner,
    probe: Arc<dyn ReceiptProbe + Send + Sync>,
    nonce_lane: &'a Arc<NonceLane<SubmissionLedger>>,
    current_block: u64,
    dry_run: bool,
    inject_code: bool,
    extra_broadcast: &'a [Arc<AlloyProvider>],
    target: &'a SubmissionTarget,
}

impl SubmitBatch<'_> {
    /// Stage 1 — sort by net profit descending, best-first.
    ///
    /// The dispatch fan-out already sorts (`gas_profitable.sort(key=net,
    /// reverse=True)`); re-asserted here so a caller handing un-sorted
    /// candidates still submits best-first. `sort_by_key` is stable, so equally
    /// profitable candidates keep their input order.
    fn sort(candidates: &mut [SubmitCandidate]) {
        candidates.sort_by_key(|c| std::cmp::Reverse(c.net_profit));
    }

    /// Stage 2 — the per-candidate economics + gas census sample.
    ///
    /// `f64` wei: dashboards chart magnitudes, not exact wei (clamped at
    /// `u128::MAX`).
    fn record_candidate_economics(candidate: &SubmitCandidate) {
        let gross = wei_to_f64(candidate.gross_profit);
        let net = candidate_net_wei(candidate);
        degenbot_bot::instruments::record(
            degenbot_bot::instruments::CensusEvent::CandidateEconomics {
                gross_wei: gross,
                net_wei: net,
            },
        );
        degenbot_bot::instruments::record(degenbot_bot::instruments::CensusEvent::CandidateGas {
            gas: candidate.gas_used,
        });
    }

    /// Stage 3 — mutual-exclusivity guard.
    ///
    /// A resolved pool already claimed by an in-flight transaction
    /// ([`Dispatcher::is_path_blocked`]) or by an earlier candidate of this
    /// batch skips the candidate. The lock is held only for that synchronous
    /// call — never across an `.await`.
    fn guard_mutual_exclusion(
        &self,
        candidate: &SubmitCandidate,
        path_pools: &HashSet<PoolKey>,
        state: &BatchState,
    ) -> StepVerdict<()> {
        #[expect(clippy::expect_used)] // poisoned sync-guard = process bug; panic loudly
        let blocked = self
            .dispatcher
            .lock()
            .expect("dispatcher mutex poisoned")
            .is_path_blocked(path_pools, &state.committed_pools);
        if !blocked {
            return StepVerdict::Continue(());
        }
        degenbot_bot::instruments::record(degenbot_bot::instruments::CensusEvent::SubmitOutcome {
            outcome: "skipped_pools_claimed",
        });
        degenbot_bot::instruments::record(degenbot_bot::instruments::CensusEvent::ProfitMissed {
            wei: candidate_net_wei(candidate),
        });
        StepVerdict::Skip(SkipReason::PoolsClaimed)
    }

    /// Stage 4 — the `dry_run` guard: skip the live submission.
    ///
    /// The pools are still claimed, so a dry run respects mutual exclusivity
    /// exactly as a live batch does. No profit-missed sample: a dry run is a
    /// mode, not missed money.
    fn guard_dry_run(
        &self,
        path_pools: &HashSet<PoolKey>,
        state: &mut BatchState,
    ) -> StepVerdict<()> {
        if !self.dry_run {
            return StepVerdict::Continue(());
        }
        degenbot_bot::instruments::record(degenbot_bot::instruments::CensusEvent::SubmitOutcome {
            outcome: "skipped_dry_run",
        });
        state.commit(path_pools);
        StepVerdict::Skip(SkipReason::DryRun)
    }

    /// Stage 5 — the `inject_code` guard: the injected contract does not exist
    /// on-chain, so a live submission would target an absent executor.
    ///
    /// The pools are claimed as a live batch would claim them.
    fn guard_inject_code(
        &self,
        candidate: &SubmitCandidate,
        path_pools: &HashSet<PoolKey>,
        state: &mut BatchState,
    ) -> StepVerdict<()> {
        if !self.inject_code {
            return StepVerdict::Continue(());
        }
        degenbot_bot::instruments::record(degenbot_bot::instruments::CensusEvent::SubmitOutcome {
            outcome: "skipped_inject_code",
        });
        degenbot_bot::instruments::record(degenbot_bot::instruments::CensusEvent::ProfitMissed {
            wei: candidate_net_wei(candidate),
        });
        state.commit(path_pools);
        StepVerdict::Skip(SkipReason::InjectCode)
    }

    /// Stage 6 — stamp the sign-time nonce from the process-wide authority.
    ///
    /// The lane's default policy repackages past the strategy's own stale
    /// reservation. A non-stale decline aborts the batch: the alternative is
    /// signing against a nonce the authority refused. The abort carries the
    /// nonce-contention reason, so every candidate it stops is recorded as
    /// blocked rather than dropped.
    fn stamp_nonce(&self) -> StepVerdict<NonceLease> {
        match self.nonce_lane.stamp() {
            Ok(lease) => StepVerdict::Continue(lease),
            Err(decline) => {
                if decline == DeclineKind::DeliveryUnknownHold {
                    // The lane is parked, not broken: its own unresolved
                    // delivery owns the slot, so these candidates wait for
                    // chain evidence or an explicit replacement instead of
                    // signing over a possibly-live transaction.
                    degenbot_bot::instruments::record(
                        degenbot_bot::instruments::CensusEvent::DeliverySlotParked {
                            strategy: self.nonce_lane.label(),
                        },
                    );
                }
                StepVerdict::AbortBatch(SkipReason::NonceContended)
            }
        }
    }

    /// Stage 7a — build the [`TxParams`] carrier and finalize its fees.
    ///
    /// `gas_limit = int(gas_used * 1.5)` (the 1.5× safety margin); the
    /// truncating cast matches the Python `int()` for any realistic gas value.
    /// The candidate's pre-sim access list rides along until
    /// [`Self::recompute_access_list`] replaces it.
    ///
    /// # Errors
    ///
    /// [`crate::SubmissionError::FeeOverflow`] when the fee finalization
    /// exceeds the EIP-1559 field widths.
    fn build_tx_params(
        candidate: &SubmitCandidate,
        nonce: u64,
    ) -> Result<StepVerdict<TxParams>, crate::SubmissionError> {
        #[expect(
            clippy::cast_precision_loss,
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss
        )]
        let gas_limit = (candidate.gas_used as f64 * GAS_SAFETY_MARGIN) as u64;
        let mut tx_params = TxParams::new(
            candidate.execution_target,
            candidate.execute_calldata.clone(),
            gas_limit,
            nonce,
        );
        // The deployment's Encode part sized the call's native value; the
        // signed transaction carries it verbatim.
        tx_params.value = candidate.value;
        if let Some(access_list) = &candidate.access_list {
            tx_params.access_list = access_list.clone();
        }
        finalize_fees(
            &mut tx_params,
            candidate.base_fee_next,
            candidate.priority_fee,
        )?;
        Ok(StepVerdict::Continue(tx_params))
    }

    /// Stage 7b — re-compute the access list against the finalized nonce and
    /// fees, handing back the same carrier it was given.
    ///
    /// A failed `eth_createAccessList` keeps the pre-sim list but is COUNTED
    /// and logged: a recompute that never succeeds is operationally visible
    /// rather than indistinguishable from one that always did. Lock-free — the
    /// RPC is a pure provider call.
    async fn recompute_access_list(&self, mut tx_params: TxParams) -> StepVerdict<TxParams> {
        let request = build_transaction_request(&tx_params, self.signer);
        match self
            .provider
            .eth_create_access_list(&request, BlockId::Number(BlockNumberOrTag::Latest))
            .await
        {
            Ok(access_list_result) => {
                tx_params.access_list = access_list_result.access_list;
            }
            Err(error) => {
                tracing::warn!(
                    %error,
                    nonce = tx_params.nonce,
                    "eth_createAccessList recompute failed; keeping the pre-sim access list"
                );
                degenbot_bot::instruments::record(
                    degenbot_bot::instruments::CensusEvent::SubmitAccessListFallback,
                );
            }
        }
        StepVerdict::Continue(tx_params)
    }

    /// Stage 8 — sign the transaction, record the signed stamp in the lane's
    /// ledger, and hand the raw bytes to delivery.
    ///
    /// The signed hash is the identity head reconciliation and the monitor read
    /// back. The bundle arm keys its ledger entry by the TARGET's hash instead:
    /// that bid is identified by the transaction it backruns.
    ///
    /// # Errors
    ///
    /// [`crate::SubmissionError::Sign`] for a corrupt signing key, and
    /// [`crate::SubmissionError::Nonce`] when the lane's ledger refuses the
    /// signed-stamp record.
    fn sign_and_record(
        &self,
        tx_params: &TxParams,
        lease: &NonceLease,
    ) -> Result<StepVerdict<Bytes>, crate::SubmissionError> {
        // Synchronous ECDSA — no `.await`, no lock.
        let raw_signed = self.signer.sign_eip1559(tx_params)?;
        // Record the freshly signed submission in the per-head ledger against
        // the authority-granted nonce, so the head feed can reconcile exactly
        // what was built.
        let signed_hash = alloy::primitives::keccak256(&raw_signed);
        let target_hash = match self.target {
            SubmissionTarget::Bundle(bundle_target) => bundle_target.target_tx_hash,
            // Both non-auction arms identify the submission by the freshly
            // signed backrun's hash.
            SubmissionTarget::BuilderRelay { .. } | SubmissionTarget::Public => signed_hash,
        };
        self.nonce_lane
            .record_signed(lease, target_hash, signed_hash, self.current_block, None)
            .map_err(|e| crate::SubmissionError::Nonce(e.to_string()))?;
        Ok(StepVerdict::Continue(raw_signed))
    }

    /// Stage 9 — send the signed bytes down the submission target's channel.
    ///
    /// The three arms are deliberately NOT one code path behind a delivery
    /// strategy: they differ in which destination sees the bytes, in what an
    /// acceptance commits to, and in the evidence a failed attempt carries.
    /// Each arm supplies its own evidence slice to
    /// [`crate::delivery::classify_delivery_failure`] and acts on the verdict
    /// through [`Self::conclude_failed_delivery`]; the verdict-to-nonce policy
    /// is shared, the evidence is the arm's.
    ///
    /// # Errors
    ///
    /// [`crate::SubmissionError::Nonce`] when an accepted (or promoted)
    /// transmission cannot be recorded on both nonce books, or when the ledger
    /// refuses a delivery-unknown hold.
    async fn deliver(
        &self,
        candidate: &SubmitCandidate,
        raw_signed: &Bytes,
        lease: &NonceLease,
        held_fees: HeldFees,
    ) -> Result<StepVerdict<DeliveredTx>, crate::SubmissionError> {
        match self.target {
            SubmissionTarget::Bundle(bundle_target) => {
                self.deliver_bundle(candidate, bundle_target, raw_signed, lease, held_fees)
                    .await
            }
            SubmissionTarget::BuilderRelay {
                relays,
                target_raw,
                block_number,
            } => {
                self.deliver_builder_relay(
                    candidate,
                    relays,
                    target_raw,
                    *block_number,
                    raw_signed,
                    lease,
                    held_fees,
                )
                .await
            }
            SubmissionTarget::Public => {
                self.deliver_public(candidate, raw_signed, lease, held_fees)
                    .await
            }
        }
    }

    /// Stage 9, arm 1 — the `MEVBlocker` bid channel.
    ///
    /// `eth_sendBundle` over the searcher WS with `txs = [target hash, signed
    /// backrun]`, pinned to the target's block with a deterministic
    /// `replacementUuid`. The signed bytes never touch the public mempool or
    /// another relay on this path: the auction entry is single-destination (the
    /// searcher docs' how-to/searchers/bid). The executor's coinbase bribe
    /// (packed config, recipient 0) is the `fee_recipient` payment those docs
    /// require.
    ///
    /// Failure policy: the bid is pinned to exactly one block and the auction
    /// books a bid only by acknowledging it, so a round trip that ends without
    /// an acknowledgement leaves no bid for that block — and no later block can
    /// include a bid pinned to a passed one. The pin is the bid's whole
    /// liveness window, which is what makes this arm's evidence definitive
    /// (`DeliveryFailureClass::NotAdmitted`) and the verdict `Release`.
    ///
    /// # Errors
    ///
    /// [`crate::SubmissionError::Nonce`] when an accepted bid cannot be
    /// promoted to a broadcast.
    async fn deliver_bundle(
        &self,
        candidate: &SubmitCandidate,
        bundle_target: &BundleTarget,
        raw_signed: &Bytes,
        lease: &NonceLease,
        held_fees: HeldFees,
    ) -> Result<StepVerdict<DeliveredTx>, crate::SubmissionError> {
        let bid = crate::bundle::BundleBid {
            target_tx_hash: bundle_target.target_tx_hash,
            backrun_raw: raw_signed.clone(),
            block_number: bundle_target.block_number,
            replacement_uuid: crate::bundle::replacement_uuid_for(
                bundle_target.target_tx_hash,
                bundle_target.block_number,
            ),
        };
        match crate::bundle::send_request(
            &bundle_target.stream_url,
            crate::bundle::eth_send_bundle_request(&bid),
            BUNDLE_RELAY_TIMEOUT,
        )
        .await
        {
            Ok(resp) => {
                // `eth_sendBundle`'s result is the AUCTION's bundle id, not a
                // transaction hash: the receipt probe could never resolve it.
                // The id goes to the wire trace only, and the monitor gets the
                // signed bytes' hash — never the auction's identity.
                let bundle_id: Option<alloy::primitives::B256> = resp
                    .get("result")
                    .and_then(serde_json::Value::as_str)
                    .and_then(|raw| alloy::hex::FromHex::from_hex(raw).ok());
                let tx_hash = alloy::primitives::keccak256(raw_signed);
                degenbot_bot::instruments::record(
                    degenbot_bot::instruments::CensusEvent::SubmitOutcome {
                        outcome: "bundle_accepted",
                    },
                );
                crate::bundle::trace_wire_jsonl(
                    "bundle_accepted",
                    &json!({
                        "path_id": candidate.candidate_id.path_id(),
                        "deployment_id": candidate.candidate_id.deployment_id().value(),
                        "bundle_id": bundle_id.map(|id| format!("0x{id}")),
                        "tx_hash": format!("0x{tx_hash}"),
                        "target": format!("0x{}", bundle_target.target_tx_hash),
                        "block": bundle_target.block_number,
                    }),
                );
                self.promote_broadcast(lease)?;
                Ok(StepVerdict::Continue(DeliveredTx { tx_hash }))
            }
            Err(e) => {
                degenbot_bot::telemetry::record_exception(
                    degenbot_bot::telemetry::error_kind::SUBMIT_FAILURE,
                    format_args!(
                        "candidate {} mevblocker bundle rejected: {e}",
                        candidate.candidate_id
                    ),
                );
                crate::bundle::trace_wire_jsonl(
                    "bundle_wire_error",
                    &json!({
                        "path_id": candidate.candidate_id.path_id(),
                        "deployment_id": candidate.candidate_id.deployment_id().value(),
                        "target": format!("0x{}", bundle_target.target_tx_hash),
                        "block": bundle_target.block_number,
                        "error": format!("{e}"),
                    }),
                );
                // No acknowledgement for a bid pinned to one block: definitive
                // non-liveness for that slot, so the classifier releases the
                // lease.
                self.conclude_failed_delivery(
                    candidate,
                    &[DeliveryFailureClass::NotAdmitted],
                    lease,
                    raw_signed,
                    held_fees,
                    format!("mevblocker bundle rejected: {e}"),
                )
            }
        }
    }

    /// Stage 9, arm 2 — the Flashbots-compatible builder-relay bundle.
    ///
    /// The TARGET's verbatim signed bytes plus the signed backrun as one
    /// `eth_sendBundle` HTTPS POST to every relay; any single relay acceptance
    /// submits the bundle, so an all-rejected round is a skip. The
    /// `X-Flashbots-Signature` header is derived per request from the exact JSON
    /// body, which is why a signing failure fails this arm before any relay sees
    /// a bundle.
    ///
    /// Failure policy: no relay holds the bundle, and the bundle is pinned to
    /// one block — the same liveness bound the auction arm reads, so the
    /// evidence is definitive (`DeliveryFailureClass::NotAdmitted`) and the
    /// verdict is `Release`.
    ///
    /// # Errors
    ///
    /// [`crate::SubmissionError::Nonce`] when an accepted bundle cannot be
    /// promoted to a broadcast.
    #[expect(
        clippy::too_many_arguments,
        reason = "the arm's inputs are the bundle's own fields (the pinned target's \
                  verbatim bytes and block, the relay list) plus the signed submission and \
                  its hold facts; a carrier struct would restate the SubmissionTarget variant"
    )]
    async fn deliver_builder_relay(
        &self,
        candidate: &SubmitCandidate,
        relays: &[String],
        target_raw: &Bytes,
        block_number: u64,
        raw_signed: &Bytes,
        lease: &NonceLease,
        held_fees: HeldFees,
    ) -> Result<StepVerdict<DeliveredTx>, crate::SubmissionError> {
        let bundle = crate::relay::BuilderRelayBundle {
            target_raw: target_raw.clone(),
            backrun_raw: raw_signed.clone(),
            block_number,
        };
        let body = crate::relay::builder_bundle_request(&bundle);
        let header = match crate::relay::flashbots_signature_header(self.signer, &body.to_string())
        {
            Ok(header) => header,
            Err(e) => {
                degenbot_bot::telemetry::record_exception(
                    degenbot_bot::telemetry::error_kind::SUBMIT_FAILURE,
                    format_args!(
                        "candidate {} relay signature failed: {e}",
                        candidate.candidate_id
                    ),
                );
                // No relay ever saw a bundle, so nothing was admitted for the
                // pinned block: definitive non-liveness.
                return self.conclude_failed_delivery(
                    candidate,
                    &[DeliveryFailureClass::NotAdmitted],
                    lease,
                    raw_signed,
                    held_fees,
                    format!("relay sign failed: {e}"),
                );
            }
        };
        let outcomes = crate::relay::send_bundle_to_relays(relays, &body, &header).await;
        if crate::relay::accepted_count(&outcomes) > 0 {
            degenbot_bot::instruments::record(
                degenbot_bot::instruments::CensusEvent::SubmitOutcome {
                    outcome: "builder_relay_accepted",
                },
            );
            self.promote_broadcast(lease)?;
            return Ok(StepVerdict::Continue(DeliveredTx {
                tx_hash: alloy::primitives::keccak256(raw_signed),
            }));
        }
        degenbot_bot::telemetry::record_exception(
            degenbot_bot::telemetry::error_kind::SUBMIT_FAILURE,
            format_args!(
                "candidate {} every builder relay rejected the bundle",
                candidate.candidate_id
            ),
        );
        // Every relay refused to admit the bundle for its pinned block: the
        // same definitive non-liveness the auction arm reads.
        self.conclude_failed_delivery(
            candidate,
            &[DeliveryFailureClass::NotAdmitted],
            lease,
            raw_signed,
            held_fees,
            "every builder relay rejected the bundle".to_string(),
        )
    }

    /// Stage 9, arm 3 — the raw fan-out.
    ///
    /// The SAME signed bytes go to every relay in `extra_broadcast` PLUS the
    /// read provider (the public fallback), deduplicated by identity: the extra
    /// list is additive, never a replacement for the read provider. First
    /// acceptance defines the tracked hash.
    ///
    /// Failure policy: [`crate::delivery::classify_delivery_failure`] decides
    /// from every attempt's class. A unanimously definitive refusal releases the
    /// lease; a node that already holds the bytes promotes the submission to a
    /// tracked broadcast; any ambiguous transport failure holds the slot (the
    /// authority parks a delivery-unknown hold carrying the signed bytes' fee
    /// caps) and parks the ledger record in `DeliveryUnknown`. A failed delivery
    /// never reserves the pools, and no monitor is spawned unless the classifier
    /// promoted a live hash.
    ///
    /// # Errors
    ///
    /// [`crate::SubmissionError::Nonce`] when an accepted broadcast cannot be
    /// promoted on both nonce books.
    async fn deliver_public(
        &self,
        candidate: &SubmitCandidate,
        raw_signed: &Bytes,
        lease: &NonceLease,
        held_fees: HeldFees,
    ) -> Result<StepVerdict<DeliveredTx>, crate::SubmissionError> {
        let mut broadcast_targets: Vec<&AlloyProvider> = self
            .extra_broadcast
            .iter()
            .map(std::sync::Arc::as_ref)
            .collect();
        if !broadcast_targets
            .iter()
            .any(|relay| std::ptr::eq(*relay, self.provider))
        {
            broadcast_targets.push(self.provider);
        }
        let mut accepted_hash: Option<B256> = None;
        let mut failures: Vec<DeliveryFailureClass> = Vec::new();
        for relay_provider in &broadcast_targets {
            match relay_provider.eth_send_raw_transaction(raw_signed).await {
                Ok(hash) => {
                    accepted_hash.get_or_insert(hash);
                }
                Err(e) => {
                    degenbot_bot::telemetry::record_exception(
                        degenbot_bot::telemetry::error_kind::SUBMIT_FAILURE,
                        format_args!(
                            "candidate {} relay broadcast failed: {e}",
                            candidate.candidate_id
                        ),
                    );
                    // Every attempt's class is evidence: one relay answering
                    // "already known" or one transport failure decides the
                    // verdict even beside a relay that refused outright.
                    failures.push(DeliveryFailureClass::from_provider_error(&e));
                }
            }
        }
        let Some(tx_hash) = accepted_hash else {
            return self.conclude_failed_delivery(
                candidate,
                &failures,
                lease,
                raw_signed,
                held_fees,
                "all relays rejected the raw transaction".to_string(),
            );
        };
        degenbot_bot::instruments::record(degenbot_bot::instruments::CensusEvent::SubmitOutcome {
            outcome: "relay_accepted",
        });
        self.promote_broadcast(lease)?;
        Ok(StepVerdict::Continue(DeliveredTx { tx_hash }))
    }

    /// Promote the lease on both books once a channel accepted the signed bytes.
    ///
    /// Two books, two calls — neither subsumes the other: the authority promotes
    /// the account lease to a broadcast (the nonce stays outstanding until the
    /// chain confirms it), while the lane's ledger promotes its own signed stamp
    /// for this strategy. Head reconciliation and the monitor read both, so
    /// collapsing this pair into one call leaves one book stale.
    ///
    /// # Errors
    ///
    /// [`crate::SubmissionError::Nonce`] when either book declines the
    /// promotion.
    fn promote_broadcast(&self, lease: &NonceLease) -> Result<(), crate::SubmissionError> {
        self.nonce_lane
            .authority()
            .record_broadcast(lease)
            .map_err(|e| crate::SubmissionError::Nonce(e.to_string()))?;
        self.nonce_lane
            .record_broadcast(lease)
            .map_err(|e| crate::SubmissionError::Nonce(e.to_string()))?;
        Ok(())
    }

    /// Apply the classifier's verdict to a failed delivery attempt: the one
    /// place a failure becomes a lease and ledger decision.
    ///
    /// - `Promote` — a channel already holds these exact bytes. The submission
    ///   is live, so it is promoted on both books and handed on as a tracked
    ///   submission under the signed bytes' hash (the same hash the provider
    ///   computes locally before broadcasting), which is what makes the caller
    ///   reserve the pools, record it, and spawn its monitor.
    /// - `Hold` — the attempt's fate is unknown. The ledger record parks in
    ///   `DeliveryUnknown` and the lease stays held: releasing it would let a
    ///   different transaction be signed over a possibly-live one.
    /// - `Release` — definitive non-liveness. The lease goes back so the next
    ///   candidate may stamp the nonce.
    ///
    /// # Errors
    ///
    /// [`crate::SubmissionError::Nonce`] when a promoted delivery cannot be
    /// recorded on both nonce books or the ledger refuses the hold.
    fn conclude_failed_delivery(
        &self,
        candidate: &SubmitCandidate,
        failures: &[DeliveryFailureClass],
        lease: &NonceLease,
        raw_signed: &Bytes,
        held_fees: HeldFees,
        detail: String,
    ) -> Result<StepVerdict<DeliveredTx>, crate::SubmissionError> {
        let verdict = classify_delivery_failure(failures);
        degenbot_bot::instruments::record(
            degenbot_bot::instruments::CensusEvent::DeliveryVerdict {
                class: crate::delivery::deciding_failure(failures)
                    .map_or("none", DeliveryFailureClass::as_str),
                verdict: verdict.as_str(),
            },
        );
        match verdict {
            DeliveryVerdict::Promote => {
                self.promote_broadcast(lease)?;
                Ok(StepVerdict::Continue(DeliveredTx {
                    tx_hash: alloy::primitives::keccak256(raw_signed),
                }))
            }
            DeliveryVerdict::Hold => {
                self.hold_delivery(lease, held_fees)?;
                Self::record_broadcast_failure(candidate);
                Ok(StepVerdict::Skip(SkipReason::BroadcastFailed(detail)))
            }
            DeliveryVerdict::Release => {
                if self.nonce_lane.release(lease).is_ok() {
                    self.nonce_lane
                        .ledger()
                        .record_reservation_released(self.nonce_lane.strategy(), lease.nonce())
                        .map_err(|e| crate::SubmissionError::Nonce(e.to_string()))?;
                }
                Self::record_broadcast_failure(candidate);
                Ok(StepVerdict::Skip(SkipReason::BroadcastFailed(detail)))
            }
        }
    }

    /// Park the delivery-unknown hold on both books: the authority's lease
    /// becomes a hold on the nonce (the slot stays occupied, carrying the caps a
    /// replacement must dominate) and the lane's ledger record moves to
    /// `DeliveryUnknown`, because the bytes may be live at that nonce.
    ///
    /// Two books, two calls — the same pairing discipline as
    /// [`Self::promote_broadcast`]. The authority owns wire truth: the nonce is
    /// not reissued until chain evidence or the bounded hold settles it. The
    /// ledger owns submission truth: this submission is neither acknowledged nor
    /// dead, so it stays outstanding for reconciliation. Collapsing the pair
    /// would leave one book claiming an occupancy the other never recorded.
    ///
    /// # Errors
    ///
    /// [`crate::SubmissionError::Nonce`] when either book refuses the write. The
    /// signing path always records a `Signed` record and holds the lease before
    /// delivery, so a refusal means the two books disagree about the submission.
    fn hold_delivery(
        &self,
        lease: &NonceLease,
        held_fees: HeldFees,
    ) -> Result<(), crate::SubmissionError> {
        self.nonce_lane
            .record_hold(lease, held_fees, self.current_block)
            .map_err(|e| crate::SubmissionError::Nonce(e.to_string()))?;
        self.nonce_lane
            .ledger()
            .record_delivery_unknown(self.nonce_lane.strategy(), lease.nonce())
            .map(|_state| ())
            .map_err(|e| crate::SubmissionError::Nonce(e.to_string()))?;
        degenbot_bot::instruments::record(
            degenbot_bot::instruments::CensusEvent::DeliveryHoldEntered {
                strategy: self.nonce_lane.label(),
            },
        );
        Ok(())
    }

    /// The census pair every failed delivery shares: the skipped-broadcast
    /// outcome plus the profit the batch left on the table.
    ///
    /// The lease and ledger decision is deliberately NOT here — it belongs to
    /// the classifier's verdict ([`Self::conclude_failed_delivery`]).
    fn record_broadcast_failure(candidate: &SubmitCandidate) {
        degenbot_bot::instruments::record(degenbot_bot::instruments::CensusEvent::SubmitOutcome {
            outcome: "skipped_broadcast_failed",
        });
        degenbot_bot::instruments::record(degenbot_bot::instruments::CensusEvent::ProfitMissed {
            wei: candidate_net_wei(candidate),
        });
    }

    /// Stage 10a — reserve the path pools on the dispatcher and claim them for
    /// the rest of the batch.
    fn reserve_and_record(
        &self,
        path_pools: &HashSet<PoolKey>,
        state: &mut BatchState,
    ) -> StepVerdict<()> {
        #[expect(clippy::expect_used)] // poisoned sync-guard = process bug; panic loudly
        self.dispatcher
            .lock()
            .expect("dispatcher mutex poisoned")
            .reserve_pools(path_pools.clone());
        state.commit(path_pools);
        StepVerdict::Continue(())
    }

    /// Stage 10b — spawn the receipt monitor for the broadcast transaction.
    ///
    /// The dispatcher handle, the probe, and the lane are cloned into the
    /// spawned task (the `Arc<Mutex<Dispatcher>>` sharing pattern). The monitor
    /// releases the pools on confirm/expire; the authority owns the nonce
    /// lifecycle. An EXPIRED broadcast is declared dead and its authority slot
    /// released, so a dropped transaction cannot wedge the account's nonce
    /// prefix — a CONFIRMED broadcast is landed by the per-head reconcile
    /// instead, because its transaction is on the chain.
    fn spawn_monitor(
        &self,
        tx_hash: B256,
        nonce: u64,
        path_pools: HashSet<PoolKey>,
        candidate_net: f64,
    ) -> StepVerdict<()> {
        let dispatcher_clone = Arc::clone(self.dispatcher);
        let probe_clone = Arc::clone(&self.probe);
        let lane_clone = Arc::clone(self.nonce_lane);
        let submitted_tx = SubmittedTx::new(tx_hash, nonce, path_pools, self.current_block);
        #[expect(clippy::expect_used)] // poisoned sync-guard = process bug; panic loudly
        {
            self.dispatcher
                .lock()
                .expect("dispatcher mutex poisoned")
                .track_task(async move {
                    let outcome = monitor_pending_transaction_default(
                        submitted_tx,
                        &*probe_clone,
                        &dispatcher_clone,
                    )
                    .await;
                    if let Ok(MonitorOutcome::Expired { verdict, .. }) = &outcome {
                        SubmitBatch::release_expired_broadcast(&lane_clone, verdict);
                    }
                    match &outcome {
                        Ok(o) if o.is_confirmed() => {
                            degenbot_bot::instruments::record(
                                degenbot_bot::instruments::CensusEvent::MonitorOutcome {
                                    outcome: "confirmed",
                                },
                            );
                            degenbot_bot::instruments::record(
                                degenbot_bot::instruments::CensusEvent::ProfitRealized {
                                    wei: candidate_net,
                                },
                            );
                        }
                        Ok(_) => {
                            degenbot_bot::instruments::record(
                                degenbot_bot::instruments::CensusEvent::MonitorOutcome {
                                    outcome: "expired",
                                },
                            );
                        }
                        Err(ref e) => {
                            degenbot_bot::instruments::record(
                                degenbot_bot::instruments::CensusEvent::MonitorOutcome {
                                    outcome: "error",
                                },
                            );
                            degenbot_bot::telemetry::record_exception(
                                degenbot_bot::telemetry::error_kind::MONITOR_FAILURE,
                                format_args!("tx monitor error: {e}"),
                            );
                        }
                    }
                });
        }
        StepVerdict::Continue(())
    }

    /// Declare an expired broadcast dead and hand its authority slot back.
    ///
    /// An expired transaction will never land, so its slot must come back or the
    /// account's nonce prefix wedges on it. The authority's refusal — its own
    /// [`DeclineKind`] — is recorded as a `monitor_failure` exception instead of
    /// being discarded: a refusal means the two books already disagree about
    /// which strategy owns the slot, which is what an operator needs named.
    fn release_expired_broadcast(
        lane: &NonceLane<SubmissionLedger>,
        verdict: &impl BroadcastExpiryVerdict,
    ) {
        let nonce = verdict.nonce();
        if let Err(decline) = lane.release_broadcast(verdict) {
            degenbot_bot::telemetry::record_exception(
                degenbot_bot::telemetry::error_kind::MONITOR_FAILURE,
                format_args!("expired broadcast {nonce} release declined: {decline}"),
            );
            return;
        }
        if let Err(decline) = lane
            .ledger()
            .record_reservation_released(lane.strategy(), nonce)
        {
            degenbot_bot::telemetry::record_exception(
                degenbot_bot::telemetry::error_kind::MONITOR_FAILURE,
                format_args!("expired broadcast {nonce} ledger close declined: {decline}"),
            );
        }
    }
}

/// Sort + submit the gas-profitable candidates with mutual exclusivity.
///
/// The batch is one ordered pass over the candidates: every step is a named
/// stage on [`SubmitBatch`], and the loop acts on all their [`StepVerdict`]s the
/// same way (a skip becomes a [`SubmitRecord::Skipped`], an abort ends the
/// batch). The stages share no signature beyond that verdict on purpose — they
/// carry different payloads, one of them mutates the batch claim set, and the
/// three delivery arms have different failure policies (see
/// [`SubmitBatch::deliver`]).
///
/// `dispatcher` is shared via `Arc<Mutex<Dispatcher>>` (the standard sharing
/// pattern — the monitor reads `current_block` + releases the tx across the
/// consumer/monitor boundary). The lock is held ONLY for the synchronous
/// `is_path_blocked`/`reserve_pools`/`track_task` calls — NEVER across the
/// `.await` RPCs (sign/broadcast/access-list) so the monitor is never blocked.
/// Nonce issuance is a separate, lock-light authority call, and the sole
/// nonce source in every runtime shape.
///
/// `probe` is the [`ReceiptProbe`] the spawned monitor tasks poll for tx
/// confirmation. Passed as `Arc<dyn ReceiptProbe + Send + Sync>` so the
/// `'static` spawned tasks can clone the handle into the monitor (the umbrella
/// `Bot` builds a probe wrapping `AlloyProvider::get_transaction_receipt`).
///
/// A stopped batch still answers for every candidate it stopped: a refused
/// nonce stamp records the candidate in hand and the unprocessed tail as
/// [`SkipReason::NonceContended`], so no candidate leaves the pipeline without
/// an outcome.
///
/// # Pipeline invariants (`docs/architecture/parity-gate.md`)
///
/// The submit order (net-desc), the mutual-exclusivity skip, the
/// `dry_run`/`inject_code` skip (with pools still committed), the
/// nonce→fee→access-list→sign→broadcast sequence, and the monitor spawn are the
/// batch's contract: each is a designated skip point or an ordering constraint,
/// and reordering any of them changes which candidates reach the chain.
///
/// # Errors
///
/// Returns `Err` only on an unrecoverable signer failure (the ECDSA
/// `sign_eip1559` error — a corrupt key; never for a validly-constructed
/// signer) or a refused nonce-bookkeeping promotion. Per-candidate RPC failures
/// are tolerated as [`SkipReason::BroadcastFailed`] records (the `continue` on
/// `Web3Exception`), and a refused nonce stamp ends the batch with the records
/// gathered so far instead of erroring.
///
/// # Panics
///
/// Panics if the `dispatcher` mutex is poisoned (a coordinated task
/// panicked while holding it — unrecoverable; matches the Python assumption
/// that the dispatcher state is always readable).
#[expect(clippy::too_many_arguments)] // the pipeline's inputs are the batch's inputs
pub async fn dispatch_and_submit(
    mut candidates: Vec<SubmitCandidate>,
    dispatcher: &Arc<Mutex<Dispatcher>>,
    provider: &AlloyProvider,
    signer: &TxSigner,
    probe: Arc<dyn ReceiptProbe + Send + Sync>,
    nonce_lane: &Arc<NonceLane<SubmissionLedger>>,
    // The solve block plus its exporter span context, carried from the batch
    // that produced these candidates. A bare block number converts to an
    // unattached lineage (see `From<u64> for BlockLineage`).
    lineage: impl Into<degenbot_bot::telemetry::BlockLineage>,
    dry_run: bool,
    inject_code: bool,
    extra_broadcast: &[std::sync::Arc<AlloyProvider>],
    // The submission channel: a bundle target routes the bid EXCLUSIVELY
    // through `eth_sendBundle` on the searcher WS (no public broadcast, no
    // relays); `Public` fans the SAME signed bytes across the relays.
    target: SubmissionTarget,
) -> Result<SubmitOutcome, crate::SubmissionError> {
    let lineage = lineage.into();
    let current_block = lineage.block();
    // One Jaeger node per dispatch batch (degenbot.bundle.dispatch). An empty
    // batch exports no span. The span attaches the batch's OWN lineage as a
    // REMOTE parent: the submit task has no ambient block span, and a lineage
    // that was never captured leaves the span an intentional root. The block
    // field is block.number, matching the pump/solve span vocabulary.
    let span = (!candidates.is_empty()).then(|| {
        let span = tracing::info_span!(
            "degenbot.bundle.dispatch",
            candidates = candidates.len(),
            dry_run,
            block.number = current_block,
            dispatch.submitted = tracing::field::Empty,
            dispatch.skipped = tracing::field::Empty,
        );
        degenbot_bot::telemetry::attach_lineage(&span, &lineage);
        span
    });
    let _guard = span.as_ref().map(tracing::Span::enter);

    SubmitBatch::sort(&mut candidates);
    let batch = SubmitBatch {
        dispatcher,
        provider,
        signer,
        probe,
        nonce_lane,
        current_block,
        dry_run,
        inject_code,
        extra_broadcast,
        target: &target,
    };

    let mut outcome = SubmitOutcome::default();
    let mut state = BatchState::default();

    // Per-batch latency anchor — candidate loop start → each broadcast.
    let batch_start = std::time::Instant::now();
    for (index, candidate) in candidates.iter().enumerate() {
        SubmitBatch::record_candidate_economics(candidate);
        let path_pools = candidate.path_pools.clone();

        // The bookkeeping around the stages is uniform even though the stages
        // are not: a `Skip` records the typed reason and moves to the next
        // candidate, an `AbortBatch` records the reason against every candidate
        // it stops and ends the batch. What each stage decides stays inside its
        // own method.
        macro_rules! stage {
            ($verdict:expr) => {
                match $verdict {
                    StepVerdict::Continue(payload) => payload,
                    StepVerdict::Skip(reason) => {
                        outcome.records.push(SubmitRecord::Skipped {
                            candidate_id: candidate.candidate_id,
                            reason,
                        });
                        continue;
                    }
                    StepVerdict::AbortBatch(reason) => {
                        // The candidate in hand plus the whole unprocessed tail:
                        // a stopped batch reports each one, in submit order.
                        for blocked in &candidates[index..] {
                            outcome.records.push(SubmitRecord::Skipped {
                                candidate_id: blocked.candidate_id,
                                reason: reason.clone(),
                            });
                        }
                        break;
                    }
                }
            };
        }

        let () = stage!(batch.guard_mutual_exclusion(candidate, &path_pools, &state));
        let () = stage!(batch.guard_dry_run(&path_pools, &mut state));
        let () = stage!(batch.guard_inject_code(candidate, &path_pools, &mut state));
        let lease = stage!(batch.stamp_nonce());
        let nonce = lease.nonce();
        let tx_params = stage!(SubmitBatch::build_tx_params(candidate, nonce)?);
        let tx_params = stage!(batch.recompute_access_list(tx_params).await);
        // The caps the signed bytes carry: a delivery that ends unresolved
        // records them on the hold, because they are what a replacement must
        // dominate and the bytes are gone by then.
        let held_fees = HeldFees::new(
            tx_params.max_fee_per_gas,
            tx_params.max_priority_fee_per_gas,
        );
        let raw_signed = stage!(batch.sign_and_record(&tx_params, &lease)?);
        // Two identities, two fields: the monitor reads `tx_hash` alone, and the
        // bundle id (when the arm has one) never stands in for it.
        let delivered = stage!(
            batch
                .deliver(candidate, &raw_signed, &lease, held_fees)
                .await?
        );
        let tx_hash = delivered.tx_hash;
        let () = stage!(batch.reserve_and_record(&path_pools, &mut state));

        degenbot_bot::instruments::record(degenbot_bot::instruments::CensusEvent::SubmitOutcome {
            outcome: "submitted",
        });
        degenbot_bot::instruments::record(degenbot_bot::instruments::CensusEvent::SubmitLatency {
            secs: batch_start.elapsed().as_secs_f64(),
        });
        outcome.records.push(SubmitRecord::Submitted {
            candidate_id: candidate.candidate_id,
            tx_hash,
            nonce,
        });

        // Realized profit — this candidate's net profit lands on the
        // realized counter iff its tx confirms.
        let () =
            stage!(batch.spawn_monitor(tx_hash, nonce, path_pools, candidate_net_wei(candidate)));
    }

    if let Some(span) = span.as_ref() {
        span.record("dispatch.submitted", outcome.submitted_count());
        span.record("dispatch.skipped", outcome.skipped_count());
    }
    Ok(outcome)
}

// ─────────────────────────────────────────────────────────────────────────
// The fee-history fetch
// ─────────────────────────────────────────────────────────────────────────

/// Convert an `eth_feeHistory` reward percentile (`f64`, per the JSON-RPC
/// spec) to the `u64` key the `block_priority_fees` ring stores, returning
/// `None` for anything that is not a finite whole-number value in the valid
/// percentile range `[0, 100]`.
///
/// A bare `p as u64` masks two real hazards: fractional percentiles (e.g.
/// `10.5`) silently truncate to a key that never matches the `.get(&10)` /
/// `.get(&50)` lookups the consumer performs, and negative / `NaN` /
/// out-of-range values sign-mangle into garbage `u64` keys. Rejecting them
/// here keeps malformed input from polluting the ring; the caller drops the
/// pairing via `filter_map` (matching the function's tolerate-failure
/// semantics — a bad percentile is advisory, not fatal).
fn percentile_key(p: f64) -> Option<u64> {
    if !p.is_finite() || !(0.0..=100.0).contains(&p) || p.fract() != 0.0 {
        return None;
    }
    // Guarded cast: `p` is finite, whole, and in `[0, 100]`, so it fits `u64`
    // exactly — no truncation, no sign loss.
    #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let key = p as u64;
    Some(key)
}

/// Fetch the per-block priority-fee percentiles via `eth_feeHistory` (typed
/// surface) + record them into the dispatcher's `block_priority_fees`
/// ring.
///
/// Requests `block_count` blocks ending at `last_block` with the given
/// `reward_percentiles` (e.g. `[10.0, 50.0]` for the p10/p50 the
/// `_compute_priority_fee` bounds use). Extracts the LAST block's reward
/// vector (alloy returns `reward: Option<Vec<Vec<u128>>>` where `reward[i]`
/// is block `i`'s percentile rewards) zipped with the percentile keys into a
/// `BTreeMap<percentile, fee>` + feeds `Dispatcher::record_priority_fees`.
///
/// On any RPC failure the call is a no-op — the dispatcher keeps its previous
/// fee samples rather than blanking them.
///
/// # Errors
///
/// Never returns `Err` — failures are tolerated (the fee history is
/// advisory; the previous samples remain valid). Returns `true` if recorded,
/// `false` if skipped (RPC failure or empty rewards).
///
/// # Panics
///
/// Panics if the `dispatcher` mutex is poisoned (a coordinated task
/// panicked while holding it — unrecoverable).
pub async fn fetch_fee_history(
    provider: &AlloyProvider,
    dispatcher: &Arc<Mutex<Dispatcher>>,
    block_count: u64,
    last_block: u64,
    reward_percentiles: &[f64],
) -> bool {
    let Ok(history) = provider
        .eth_fee_history(
            block_count,
            alloy::rpc::types::BlockNumberOrTag::Number(last_block),
            reward_percentiles,
        )
        .await
    else {
        return false;
    };

    // alloy returns `reward: Option<Vec<Vec<u128>>>` where `reward[i]` is the
    // i-th block's per-percentile rewards; the last entry is the newest block.
    let Some(rewards) = history.reward else {
        return false;
    };
    let Some(last_block_rewards) = rewards.last() else {
        return false;
    };

    // Zip the percentile keys with the reward values, validating each
    // percentile through [`percentile_key`] so a fractional, negative,
    // non-finite, or out-of-range value cannot become a garbage key.
    let fees: BTreeMap<u64, u128> = reward_percentiles
        .iter()
        .zip(last_block_rewards.iter().copied())
        .filter_map(|(p, reward)| percentile_key(*p).map(|k| (k, reward)))
        .collect();

    let recorded_block = history.oldest_block + block_count.saturating_sub(1);
    #[expect(clippy::expect_used)] // poisoned sync-guard = process bug; panic loudly
    {
        dispatcher
            .lock()
            .expect("dispatcher mutex poisoned")
            .record_priority_fees(recorded_block, fees);
    }
    true
}

// ─────────────────────────────────────────────────────────────────────────
// Helpers
// ─────────────────────────────────────────────────────────────────────────

/// Build an alloy `TransactionRequest` from the finalized [`TxParams`], for the
/// `eth_createAccessList` re-computation, on the chain the signer signs
/// against: the request describes the transaction the signer will produce, so
/// its chain id can only come from the signer.
fn build_transaction_request(params: &TxParams, signer: &TxSigner) -> TransactionRequest {
    use alloy::rpc::types::TransactionInput;
    TransactionRequest {
        from: None, // filled by the provider from the signer's address
        to: Some(alloy::primitives::TxKind::Call(params.to)),
        gas_price: None,
        max_fee_per_gas: Some(params.max_fee_per_gas),
        max_priority_fee_per_gas: Some(params.max_priority_fee_per_gas),
        gas: Some(params.gas_limit),
        value: Some(params.value),
        input: TransactionInput::both(params.data.clone()),
        nonce: Some(params.nonce),
        chain_id: Some(signer.chain_id()),
        access_list: Some(params.access_list.clone()),
        transaction_type: Some(2u8), // EIP-1559
        blob_versioned_hashes: None,
        max_fee_per_blob_gas: None,
        sidecar: None,
        authorization_list: None,
    }
}

#[expect(clippy::unwrap_used, clippy::panic)]
#[cfg(test)]
#[expect(
    clippy::expect_used,
    reason = "tests: fixtures use expect for loud, precise failures"
)]
mod tests {
    use super::*;
    use crate::dispatcher::Dispatcher;
    use crate::signer::TxSigner;
    use crate::submission_ledger::SubmissionState;
    use alloy::primitives::{address, Address, Bytes, B256, U256};
    use alloy::providers::{Provider, ProviderBuilder};
    use alloy::rpc::client::ClientBuilder;
    use alloy::transports::mock::{Asserter, MockTransport};
    use std::sync::Arc;

    const EXECUTOR: Address = address!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
    const POOL_A: &str = "0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const POOL_B: &str = "0xcccccccccccccccccccccccccccccccccccccccc";

    fn signer() -> TxSigner {
        // A deterministic test key (the alloy test default — never use on
        // mainnet).
        TxSigner::from_key_hex(
            "ac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
            1,
        )
        .unwrap()
    }

    /// A sign-time lane over a fresh authority seeded at `operator_nonce` and
    /// an empty ledger — the sole nonce source every dispatch path now takes.
    fn lane(operator_nonce: u64) -> Arc<NonceLane<SubmissionLedger>> {
        books(operator_nonce).2
    }

    /// A lane plus the two nonce books it writes — the authority and the
    /// ledger — so a test can assert both sides of a delivery decision.
    fn books(
        operator_nonce: u64,
    ) -> (
        Arc<degenbot_substrate::nonce::NonceAuthority>,
        Arc<SubmissionLedger>,
        Arc<NonceLane<SubmissionLedger>>,
        degenbot_substrate::nonce::StrategyId,
    ) {
        use degenbot_substrate::nonce::{LanePolicy, NonceAuthority, StrategyId};
        let authority = Arc::new(NonceAuthority::new(operator_nonce));
        let ledger = Arc::new(SubmissionLedger::new());
        let strategy = StrategyId::new("test-strategy");
        let lane = Arc::new(authority.mint_lane(
            strategy.clone(),
            Arc::clone(&ledger),
            LanePolicy::default(),
        ));
        (authority, ledger, lane, strategy)
    }

    /// A test-only monitor verdict capability for the expiry-release seam.
    struct TestVerdict(u64);

    impl BroadcastExpiryVerdict for TestVerdict {
        fn nonce(&self) -> u64 {
            self.0
        }
    }

    fn mock_provider(asserter: &Asserter) -> AlloyProvider {
        let client = ClientBuilder::default().transport(MockTransport::new(asserter.clone()), true);
        let dyn_provider = ProviderBuilder::new().connect_client(client).erased();
        AlloyProvider::from_provider(
            Arc::new(dyn_provider) as Arc<dyn alloy::providers::Provider<alloy::network::Ethereum>>
        )
    }

    /// The submit tests' deployment identity.
    fn deployment_id() -> degenbot_execution::DeploymentId {
        degenbot_execution::DeploymentId::new(1)
    }

    fn candidate(path_id: u64, net_profit: u128, pools: &[&str]) -> SubmitCandidate {
        SubmitCandidate {
            candidate_id: CandidateId::new(path_id, deployment_id()),
            gross_profit: U256::from(net_profit + 1_000_000_000u128),
            net_profit: U256::from(net_profit),
            gas_used: 200_000,
            priority_fee: 1_000_000_000u128,
            base_fee_next: 1_000_000_000u128,
            execute_calldata: Bytes::from_static(&[0xde, 0xad, 0xbe, 0xef]),
            value: U256::ZERO,
            execution_target: EXECUTOR,
            access_list: None,
            path_pools: pools.iter().map(|s| PoolKey::new(*s)).collect(),
        }
    }

    fn empty_access_list_response() -> serde_json::Value {
        serde_json::json!({"accessList": [], "gasUsed": "0x0"})
    }

    fn tx_hash_response(hash: &str) -> serde_json::Value {
        serde_json::json!(hash)
    }

    // ── the submit order (profit-desc) ────────────────────────────────────

    #[tokio::test]
    async fn submit_sorts_candidates_by_net_profit_descending() {
        // Two candidates, un-sorted (B has higher net). After dispatch they
        // should be submitted net-desc (B first). dry_run so no broadcast
        // (just checks the order via the Skipped records).
        let asserter = Asserter::new();
        let provider = mock_provider(&asserter);
        let (dispatcher, _abort) = test_dispatcher();
        let s = signer();
        let probe: Arc<dyn ReceiptProbe + Send + Sync> = Arc::new(NoopProbe);

        let cands = vec![
            candidate(1, 1_000_000_000u128, &[POOL_A]),
            candidate(2, 5_000_000_000u128, &[POOL_B]),
        ];
        let outcome = dispatch_and_submit(
            cands,
            &dispatcher,
            &provider,
            &s,
            probe,
            &lane(0),
            100,
            true, // dry_run
            false,
            &[],
            SubmissionTarget::Public,
        )
        .await
        .unwrap();

        // Both skipped (dry_run), but in net-desc order: candidate 2 first.
        assert_eq!(outcome.records.len(), 2);
        assert_eq!(
            outcome.records[0],
            SubmitRecord::Skipped {
                candidate_id: CandidateId::new(2, deployment_id()),
                reason: SkipReason::DryRun
            }
        );
        assert_eq!(
            outcome.records[1],
            SubmitRecord::Skipped {
                candidate_id: CandidateId::new(1, deployment_id()),
                reason: SkipReason::DryRun
            }
        );
    }

    /// The per-candidate records are the single result channel: the summary
    /// counts are derived from them, so a caller reads one store.
    #[test]
    fn submit_outcome_records_are_the_single_result_channel() {
        let outcome = SubmitOutcome {
            records: vec![
                SubmitRecord::Submitted {
                    candidate_id: CandidateId::new(1, deployment_id()),
                    tx_hash: B256::ZERO,
                    nonce: 7,
                },
                SubmitRecord::Skipped {
                    candidate_id: CandidateId::new(2, deployment_id()),
                    reason: SkipReason::DryRun,
                },
            ],
        };

        assert_eq!(outcome.submitted_count(), 1);
        assert_eq!(outcome.skipped_count(), 1);
        assert_eq!(
            outcome.submitted_count() + outcome.skipped_count(),
            outcome.records.len(),
            "the counts partition the records; there is no second store to diverge"
        );
    }

    // ── mutual-exclusivity skip ───────────────────────────────────────────

    #[tokio::test]
    async fn submit_skips_when_path_pools_already_claimed() {
        // Candidate A submitted (dry_run commits POOL_A). Candidate B shares
        // POOL_A → skipped with PoolsClaimed.
        let asserter = Asserter::new();
        let provider = mock_provider(&asserter);
        let (dispatcher, _abort) = test_dispatcher();
        let s = signer();
        let probe: Arc<dyn ReceiptProbe + Send + Sync> = Arc::new(NoopProbe);

        let cands = vec![
            candidate(1, 5_000_000_000u128, &[POOL_A]),
            candidate(2, 4_000_000_000u128, &[POOL_A]), // shares POOL_A
        ];
        let outcome = dispatch_and_submit(
            cands,
            &dispatcher,
            &provider,
            &s,
            probe,
            &lane(0),
            100,
            true, // dry_run — A commits POOL_A, B is blocked
            false,
            &[],
            SubmissionTarget::Public,
        )
        .await
        .unwrap();

        // A skipped (dry_run), B skipped (pools claimed).
        assert_eq!(outcome.records.len(), 2);
        assert_eq!(
            outcome.records[1],
            SubmitRecord::Skipped {
                candidate_id: CandidateId::new(2, deployment_id()),
                reason: SkipReason::PoolsClaimed
            }
        );
    }

    #[tokio::test]
    async fn submit_skips_when_pools_pending_in_dispatcher() {
        // Pre-reserve POOL_A in the dispatcher → candidate A is blocked.
        let asserter = Asserter::new();
        let provider = mock_provider(&asserter);
        let (dispatcher, _abort) = test_dispatcher();
        dispatcher
            .lock()
            .unwrap()
            .reserve_pools(vec![PoolKey::new(POOL_A)]);
        let s = signer();
        let probe: Arc<dyn ReceiptProbe + Send + Sync> = Arc::new(NoopProbe);

        let outcome = dispatch_and_submit(
            vec![candidate(1, 5_000_000_000u128, &[POOL_A])],
            &dispatcher,
            &provider,
            &s,
            probe,
            &lane(0),
            100,
            false,
            false,
            &[],
            SubmissionTarget::Public,
        )
        .await
        .unwrap();

        assert_eq!(outcome.records.len(), 1);
        assert_eq!(
            outcome.records[0],
            SubmitRecord::Skipped {
                candidate_id: CandidateId::new(1, deployment_id()),
                reason: SkipReason::PoolsClaimed
            }
        );
    }

    // ── the dry_run / inject_code skip ──────────────────────────────────────

    #[tokio::test]
    async fn submit_skips_on_dry_run_and_commits_pools() {
        let asserter = Asserter::new();
        let provider = mock_provider(&asserter);
        let (dispatcher, _abort) = test_dispatcher();
        let s = signer();
        let probe: Arc<dyn ReceiptProbe + Send + Sync> = Arc::new(NoopProbe);

        let outcome = dispatch_and_submit(
            vec![candidate(1, 1_000_000_000u128, &[POOL_A])],
            &dispatcher,
            &provider,
            &s,
            probe,
            &lane(0),
            100,
            true, // dry_run
            false,
            &[],
            SubmissionTarget::Public,
        )
        .await
        .unwrap();

        assert_eq!(outcome.skipped_count(), 1);
        assert_eq!(outcome.submitted_count(), 0);
    }

    /// The dry-run skip is a NONCE fact, not only a record count: the guard runs
    /// BEFORE the lane stamps, so the shared authority is exactly where it
    /// started — no lease, no occupant, no ledger record — and the operator's
    /// first nonce is still issuable.
    ///
    /// The live control below is this test's red path: the SAME books and the
    /// SAME candidate with the guard off stamp and hold that nonce, so a dry-run
    /// path that leased one (or stamped and released one) cannot pass here.
    #[tokio::test]
    async fn a_dry_run_submission_leaves_the_nonce_authority_untouched() {
        let (authority, ledger, lane, strategy) = books(7);
        let asserter = Asserter::new();
        let provider = mock_provider(&asserter);
        let (dispatcher, _abort) = test_dispatcher();
        let s = signer();
        let probe: Arc<dyn ReceiptProbe + Send + Sync> = Arc::new(NoopProbe);

        let outcome = dispatch_and_submit(
            // A gate-clearing candidate: the skip below is the dry-run guard,
            // never an economic or fee refusal ahead of it.
            vec![candidate(1, 5_000_000_000u128, &[POOL_A])],
            &dispatcher,
            &provider,
            &s,
            probe,
            &lane,
            100,
            true, // dry_run
            false,
            &[],
            SubmissionTarget::Public,
        )
        .await
        .unwrap();

        assert_eq!(outcome.submitted_count(), 0);
        assert_eq!(
            outcome.records,
            vec![SubmitRecord::Skipped {
                candidate_id: CandidateId::new(1, deployment_id()),
                reason: SkipReason::DryRun
            }],
            "the candidate reaches the dry-run guard and stops there"
        );

        // The authority book: unmoved, unleased, unoccupied.
        assert_eq!(authority.confirmed(), 7, "the chain nonce never moves");
        assert_eq!(
            authority.lease_of(&strategy),
            None,
            "the dry-run guard runs before the nonce lease"
        );
        assert_eq!(
            authority.outstanding_nonces(),
            Vec::<u64>::new(),
            "no lease, broadcast, or hold occupies a slot"
        );
        assert!(!authority.has_outstanding());
        assert_eq!(
            authority.occupant(7),
            None,
            "the operator's next nonce is not even reserved"
        );

        // The ledger book: nothing was signed, so nothing is recorded.
        assert!(
            ledger.is_empty(),
            "no signed record exists for a candidate the lane never signed"
        );
        assert!(!ledger.has_outstanding());

        // ... and the nonce is still ISSUABLE: the untouched lane's next stamp
        // is that same nonce, so the dry run consumed none of it.
        let lease = lane.stamp().expect("the untouched lane still stamps");
        assert_eq!(lease.nonce(), 7, "the dry run spent no nonce");
        lane.release(&lease).expect("release the probe's own stamp");
    }

    /// The red control for the test above: identical authority, identical
    /// candidate, the guard OFF — the nonce IS stamped, held, and recorded.
    /// Without it, "the authority is untouched" would also hold on a lane that
    /// never stamps anything, which is exactly the vacuous shape.
    #[tokio::test]
    async fn a_live_submission_stamps_the_nonce_the_dry_run_left_free() {
        let (authority, ledger, lane, strategy) = books(7);
        let asserter = Asserter::new();
        asserter.push_success(&empty_access_list_response());
        let fake_hash = B256::repeat_byte(0xdd);
        asserter.push_success(&tx_hash_response(&format!("{fake_hash:?}")));
        let provider = mock_provider(&asserter);
        let (dispatcher, _abort) = test_dispatcher();
        let s = signer();
        let probe: Arc<dyn ReceiptProbe + Send + Sync> = Arc::new(NoopProbe);

        let outcome = dispatch_and_submit(
            vec![candidate(1, 5_000_000_000u128, &[POOL_A])],
            &dispatcher,
            &provider,
            &s,
            probe,
            &lane,
            100,
            false, // live: the guard is off
            false,
            &[],
            SubmissionTarget::Public,
        )
        .await
        .unwrap();

        assert_eq!(outcome.submitted_count(), 1);
        assert_eq!(
            authority.confirmed(),
            7,
            "the confirmed chain nonce is the chain's; the lease is the lane's"
        );
        assert_eq!(
            authority.outstanding_nonces(),
            vec![7],
            "the live path stamps and holds the very nonce the dry run left free"
        );
        assert_eq!(
            ledger.state_of(&strategy, 7),
            Some(SubmissionState::Broadcast),
            "the signed submission is recorded against the stamped nonce"
        );
    }

    #[tokio::test]
    async fn submit_skips_on_inject_code() {
        let asserter = Asserter::new();
        let provider = mock_provider(&asserter);
        let (dispatcher, _abort) = test_dispatcher();
        let s = signer();
        let probe: Arc<dyn ReceiptProbe + Send + Sync> = Arc::new(NoopProbe);

        let outcome = dispatch_and_submit(
            vec![candidate(1, 1_000_000_000u128, &[POOL_A])],
            &dispatcher,
            &provider,
            &s,
            probe,
            &lane(0),
            100,
            false,
            true, // inject_code
            &[],
            SubmissionTarget::Public,
        )
        .await
        .unwrap();

        assert_eq!(outcome.records.len(), 1);
        assert_eq!(
            outcome.records[0],
            SubmitRecord::Skipped {
                candidate_id: CandidateId::new(1, deployment_id()),
                reason: SkipReason::InjectCode
            }
        );
    }

    // ── the encoded native value reaches the signed transaction ───────────

    /// The deployment's encoded native value rides the submission unit
    /// verbatim: [`SubmitBatch::build_tx_params`] stamps the candidate's own
    /// `value` onto the carrier, and the request the access-list pass sends
    /// carries it as `Some(value)`. A zero-value candidate (the built-in
    /// settlement call) stays zero.
    #[test]
    fn build_tx_params_carries_the_candidate_native_value() {
        let prepay = U256::from(5_000_000_000_000_000u64);
        let mut prepaying = candidate(1, 5_000_000_000u128, &[POOL_A]);
        prepaying.value = prepay;

        let StepVerdict::Continue(params) =
            SubmitBatch::build_tx_params(&prepaying, 7).expect("fees fit the field widths")
        else {
            panic!("a live candidate builds its params");
        };
        assert_eq!(params.value, prepay, "the exact native value, unrounded");
        assert_eq!(params.to, EXECUTOR, "the target is the deployment's own");
        assert_eq!(
            build_transaction_request(&params, &signer()).value,
            Some(prepay),
            "the access-list request carries the same value"
        );

        let builtin = candidate(2, 5_000_000_000u128, &[POOL_B]);
        let StepVerdict::Continue(params) =
            SubmitBatch::build_tx_params(&builtin, 8).expect("fees fit the field widths")
        else {
            panic!("a live candidate builds its params");
        };
        assert_eq!(params.value, U256::ZERO, "the built-in call sends none");
        assert_eq!(
            build_transaction_request(&params, &signer()).value,
            Some(U256::ZERO)
        );
    }

    /// A failed access-list recompute keeps the pre-sim list (and records the
    /// fallback counter + WARN) instead of replacing it with anything.
    #[tokio::test]
    async fn a_failed_access_list_recompute_keeps_the_pre_sim_list() {
        let asserter = Asserter::new();
        asserter.push_failure_msg("injected access-list failure");
        let provider = mock_provider(&asserter);
        let (dispatcher, _abort) = test_dispatcher();
        let s = signer();
        let nonce_lane = lane(0);
        let probe: Arc<dyn ReceiptProbe + Send + Sync> = Arc::new(NoopProbe);
        let target = SubmissionTarget::Public;
        let batch = SubmitBatch {
            dispatcher: &dispatcher,
            provider: &provider,
            signer: &s,
            probe,
            nonce_lane: &nonce_lane,
            current_block: 100,
            dry_run: false,
            inject_code: false,
            extra_broadcast: &[],
            target: &target,
        };
        let pre_sim: alloy::rpc::types::AccessList = serde_json::from_value(serde_json::json!([
            {
                "address": format!("{EXECUTOR:#x}"),
                "storageKeys": [format!("{:?}", B256::repeat_byte(0x11))]
            }
        ]))
        .expect("the fixture access list parses");
        let mut cand = candidate(1, 5_000_000_000u128, &[POOL_A]);
        cand.access_list = Some(pre_sim.clone());
        let StepVerdict::Continue(params) =
            SubmitBatch::build_tx_params(&cand, 7).expect("fees fit the field widths")
        else {
            panic!("a live candidate builds its params");
        };
        let StepVerdict::Continue(after) = batch.recompute_access_list(params).await else {
            panic!("the recompute stage always continues");
        };
        assert_eq!(
            after.access_list, pre_sim,
            "the failed recompute kept the pre-sim access list"
        );
    }

    /// The access-list request names the chain the bid runs on. The request
    /// describes the transaction the signer produces, and mainnet is not every
    /// chain: a Sepolia facet otherwise asks its node for a mainnet access
    /// list.
    #[test]
    fn the_access_list_request_carries_the_signers_chain_id() {
        const SEPOLIA: u64 = 11_155_111;
        let sepolia = TxSigner::from_key_hex(
            "ac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
            SEPOLIA,
        )
        .expect("a deterministic test key");
        let StepVerdict::Continue(params) =
            SubmitBatch::build_tx_params(&candidate(1, 5_000_000_000u128, &[POOL_A]), 7)
                .expect("fees fit the field widths")
        else {
            panic!("a live candidate builds its params");
        };
        assert_eq!(
            build_transaction_request(&params, &sepolia).chain_id,
            Some(SEPOLIA),
            "the request carries the signer's chain, never a mainnet assumption"
        );
    }

    // ── the nonce→fee→access-list→sign→broadcast sequence ──────────────────

    #[tokio::test]
    async fn submit_claims_nonce_finalizes_fees_broadcasts_and_spawns_monitor() {
        // One candidate, not dry_run, not inject. Push the access-list + the
        // tx-hash responses. Assert: Submitted{tx_hash, nonce=42}, the
        // dispatcher holds the nonce (pending) + the pool (reserved) + a
        // tracked task.
        let asserter = Asserter::new();
        // eth_createAccessList response.
        asserter.push_success(&empty_access_list_response());
        // eth_sendRawTransaction response — a fake tx hash.
        let fake_hash = B256::repeat_byte(0xdd);
        asserter.push_success(&tx_hash_response(&format!("{fake_hash:?}")));
        let provider = mock_provider(&asserter);
        let (dispatcher, _abort) = test_dispatcher();
        let s = signer();
        let probe: Arc<dyn ReceiptProbe + Send + Sync> = Arc::new(NoopProbe);

        let outcome = dispatch_and_submit(
            vec![candidate(1, 5_000_000_000u128, &[POOL_A])],
            &dispatcher,
            &provider,
            &s,
            probe,
            &lane(42), // operator_nonce
            100,
            false,
            false,
            &[],
            SubmissionTarget::Public,
        )
        .await
        .unwrap();

        assert_eq!(outcome.submitted_count(), 1);
        assert_eq!(outcome.skipped_count(), 0);
        let SubmitRecord::Submitted {
            candidate_id,
            tx_hash,
            nonce,
        } = &outcome.records[0]
        else {
            panic!("expected Submitted, got {:?}", outcome.records[0]);
        };
        assert_eq!(candidate_id.path_id(), 1);
        assert_eq!(candidate_id.deployment_id(), deployment_id());
        assert_eq!(*nonce, 42);
        assert_eq!(*tx_hash, fake_hash);

        // The dispatcher holds the nonce (pending) + the pool (reserved) + a
        // tracked monitor task.
        let d = dispatcher.lock().unwrap();
        assert!(d.is_pool_pending(&PoolKey::new(POOL_A)));
        assert_eq!(d.active_task_count(), 1);
        // Stop the spawned monitor so the test runtime can shut down cleanly.
        drop(d);
    }

    #[tokio::test]
    async fn submit_skips_on_broadcast_failure() {
        // The node refused the signed bytes for good, so the classifier reads a
        // unanimously definitive set: the lease goes back, the ledger closes the
        // released record stale, and the next candidate may stamp the same
        // nonce. Nothing is on the wire, so no monitor is spawned and the pool is
        // never reserved.
        let asserter = Asserter::new();
        asserter.push_success(&empty_access_list_response()); // access-list ok
        asserter.push_failure_msg("nonce too low: next nonce 8, tx nonce 7"); // definitive refusal
        let provider = mock_provider(&asserter);
        let (dispatcher, _abort) = test_dispatcher();
        let s = signer();
        let probe: Arc<dyn ReceiptProbe + Send + Sync> = Arc::new(NoopProbe);
        let (authority, ledger, lane, strategy) = books(7);

        let outcome = dispatch_and_submit(
            vec![candidate(1, 5_000_000_000u128, &[POOL_A])],
            &dispatcher,
            &provider,
            &s,
            probe,
            &lane,
            100,
            false,
            false,
            &[],
            SubmissionTarget::Public,
        )
        .await
        .unwrap();

        assert_eq!(outcome.skipped_count(), 1);
        assert_eq!(outcome.submitted_count(), 0);
        assert!(matches!(
            &outcome.records[0],
            SubmitRecord::Skipped {
                reason: SkipReason::BroadcastFailed(_),
                ..
            }
        ));
        // The pool was NOT reserved (broadcast failed before reserve_pools).
        assert!(!dispatcher
            .lock()
            .unwrap()
            .is_pool_pending(&PoolKey::new(POOL_A)));
        // No monitor task spawned.
        assert_eq!(dispatcher.lock().unwrap().active_task_count(), 0);
        // Definitive non-liveness: the lease is back on both books' terms.
        assert_eq!(
            authority.lease_of(&strategy),
            None,
            "a definitive refusal frees the reservation"
        );
        assert_eq!(authority.outstanding_nonces(), Vec::<u64>::new());
        assert_eq!(
            ledger.state_of(&strategy, 7),
            Some(SubmissionState::Stale),
            "the release closes the record stale before the nonce is reused"
        );
        // The freed nonce is re-issuable.
        assert_eq!(lane.stamp().expect("re-stamp the freed nonce").nonce(), 7);
    }

    #[tokio::test]
    async fn an_already_known_broadcast_promotes_to_a_tracked_submission() {
        // A node answering "already known" holds these exact signed bytes: the
        // submission is live, not failed. It is recorded as submitted under the
        // signed bytes' hash, promoted on both nonce books, and monitored — the
        // same shape an acknowledged broadcast takes.
        let asserter = Asserter::new();
        asserter.push_success(&empty_access_list_response());
        asserter.push_failure_msg("already known");
        let provider = mock_provider(&asserter);
        let (dispatcher, _abort) = test_dispatcher();
        let s = signer();
        let probe: Arc<dyn ReceiptProbe + Send + Sync> = Arc::new(NoopProbe);
        let (authority, ledger, lane, strategy) = books(7);

        let outcome = dispatch_and_submit(
            vec![candidate(1, 5_000_000_000u128, &[POOL_A])],
            &dispatcher,
            &provider,
            &s,
            probe,
            &lane,
            100,
            false,
            false,
            &[],
            SubmissionTarget::Public,
        )
        .await
        .unwrap();

        assert_eq!(outcome.submitted_count(), 1);
        assert_eq!(outcome.skipped_count(), 0);
        let SubmitRecord::Submitted {
            tx_hash,
            nonce,
            candidate_id,
        } = &outcome.records[0]
        else {
            panic!("expected Submitted, got {:?}", outcome.records[0]);
        };
        assert_eq!((candidate_id.path_id(), *nonce), (1, 7));
        let record = ledger.record_of(&strategy, 7).expect("ledger record");
        assert_eq!(
            *tx_hash,
            record.bundle_hash(),
            "the tracked hash is keccak256 of the signed bytes"
        );
        assert_eq!(
            ledger.state_of(&strategy, 7),
            Some(SubmissionState::Broadcast)
        );
        assert_eq!(
            authority.outstanding_nonces(),
            vec![7],
            "the promotion keeps the nonce outstanding on the authority book"
        );
        assert!(dispatcher
            .lock()
            .unwrap()
            .is_pool_pending(&PoolKey::new(POOL_A)));
        assert_eq!(
            dispatcher.lock().unwrap().active_task_count(),
            1,
            "a promoted submission is monitored"
        );
    }

    #[tokio::test]
    async fn a_listed_rejection_phrase_releases_and_an_unlisted_one_holds() {
        // A RELEASE now requires a LISTED rejection phrasing: the JSON-RPC code
        // alone is not evidence, because "unnamed" is exactly the case where the
        // node's answer was never understood. `nonce too low` is listed and
        // definitive, so the lease goes back. `intrinsic gas too low` is a real
        // geth refusal this table does not know yet, so it HOLDS — one held slot
        // (time) bought instead of a double-issued nonce, until a marker-table
        // row names it.
        for (message, released) in [
            ("nonce too low: next nonce 8, tx nonce 7", true),
            (
                "eth_sendRawTransaction failed: error code -32000: intrinsic gas too low",
                false,
            ),
        ] {
            let asserter = Asserter::new();
            asserter.push_success(&empty_access_list_response());
            asserter.push_failure(alloy::rpc::json_rpc::ErrorPayload {
                code: -32_000,
                message: message.into(),
                data: None,
            });
            let provider = mock_provider(&asserter);
            let (dispatcher, _abort) = test_dispatcher();
            let s = signer();
            let probe: Arc<dyn ReceiptProbe + Send + Sync> = Arc::new(NoopProbe);
            let (authority, ledger, lane, strategy) = books(7);

            let outcome = dispatch_and_submit(
                vec![candidate(1, 5_000_000_000u128, &[POOL_A])],
                &dispatcher,
                &provider,
                &s,
                probe,
                &lane,
                100,
                false,
                false,
                &[],
                SubmissionTarget::Public,
            )
            .await
            .unwrap();

            assert_eq!(outcome.skipped_count(), 1, "{message}");
            assert_eq!(
                dispatcher.lock().unwrap().active_task_count(),
                0,
                "{message}"
            );
            if released {
                assert_eq!(
                    authority.lease_of(&strategy),
                    None,
                    "{message}: a listed refusal hands the slot back"
                );
                assert_eq!(authority.hold_of(&strategy), None, "{message}");
                assert!(authority.outstanding_nonces().is_empty(), "{message}");
                assert_eq!(
                    ledger.state_of(&strategy, 7),
                    Some(SubmissionState::Stale),
                    "{message}: a released refusal closes stale, never broadcast"
                );
            } else {
                assert_eq!(
                    authority.hold_of(&strategy).map(|hold| hold.nonce()),
                    Some(7),
                    "{message}: an unlisted phrase keeps the slot"
                );
                assert_eq!(
                    authority.outstanding_nonces(),
                    vec![7],
                    "{message}: the nonce is NOT released on an unnamed refusal"
                );
                assert_eq!(
                    ledger.state_of(&strategy, 7),
                    Some(SubmissionState::DeliveryUnknown),
                    "{message}"
                );
            }
        }
    }

    #[tokio::test]
    async fn a_transport_rpc_error_holds_the_slot_instead_of_releasing_it() {
        // `code: -1` is the rpc layer's transport leftover and the message names
        // no refusal marker, so the attempt's class is `Unclassified`: nothing
        // proves the bytes are not live. The verdict is Hold, so the nonce stays
        // occupied by the delivery hold instead of being handed back to the
        // authority's free pool, the ledger record parks in `DeliveryUnknown`,
        // and no monitor is spawned (there is no tracked hash).
        let asserter = Asserter::new();
        asserter.push_success(&empty_access_list_response());
        asserter.push_failure(alloy::rpc::json_rpc::ErrorPayload {
            code: -1,
            message: "eth_sendRawTransaction failed: transport error".into(),
            data: None,
        });
        let provider = mock_provider(&asserter);
        let (dispatcher, _abort) = test_dispatcher();
        let s = signer();
        let probe: Arc<dyn ReceiptProbe + Send + Sync> = Arc::new(NoopProbe);
        let (authority, ledger, lane, strategy) = books(7);

        let outcome = dispatch_and_submit(
            vec![candidate(1, 5_000_000_000u128, &[POOL_A])],
            &dispatcher,
            &provider,
            &s,
            probe,
            &lane,
            100,
            false,
            false,
            &[],
            SubmissionTarget::Public,
        )
        .await
        .unwrap();

        assert_eq!(outcome.skipped_count(), 1);
        assert_eq!(outcome.submitted_count(), 0);
        assert_eq!(
            authority.hold_of(&strategy).map(|hold| hold.nonce()),
            Some(7),
            "an unclassifiable failure keeps the slot: the bytes may be live"
        );
        assert_eq!(
            authority.outstanding_nonces(),
            vec![7],
            "the nonce is NOT released on an unnamed failure"
        );
        assert_eq!(
            authority.lease_of(&strategy),
            None,
            "the lease became the delivery hold it must not outlive by being released"
        );
        assert_eq!(
            ledger.state_of(&strategy, 7),
            Some(SubmissionState::DeliveryUnknown)
        );
        assert_eq!(dispatcher.lock().unwrap().active_task_count(), 0);
        assert!(!dispatcher
            .lock()
            .unwrap()
            .is_pool_pending(&PoolKey::new(POOL_A)));
    }

    /// A `MakeWriter` that keeps every recorded event's formatted line.
    #[derive(Clone, Default)]
    struct Recording(Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for Recording {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Recording {
        type Writer = Self;

        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    impl Recording {
        fn text(&self) -> String {
            String::from_utf8(self.0.lock().unwrap().clone()).unwrap_or_default()
        }
    }

    #[test]
    fn an_expired_release_refusal_records_the_authoritys_decline_kind() {
        // The lane never broadcast nonce 7, so the authority refuses the release
        // with the typed `UnknownBroadcast` kind. The record carries that
        // refusal instead of the result being dropped.
        let (_authority, _ledger, lane, _strategy) = books(7);
        assert_eq!(
            lane.release_broadcast(&TestVerdict(7)),
            Err(DeclineKind::UnknownBroadcast),
            "the authority's typed refusal kind"
        );
        let recording = Recording::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(recording.clone())
            .with_max_level(tracing::Level::ERROR)
            .finish();

        tracing::subscriber::with_default(subscriber, || {
            SubmitBatch::release_expired_broadcast(&lane, &TestVerdict(7));
        });

        let text = recording.text();
        assert!(
            text.contains("expired broadcast 7 release declined"),
            "the refused release is recorded: {text}"
        );
    }

    #[test]
    fn an_expired_broadcast_release_frees_the_authoritys_slot() {
        let (authority, ledger, lane, strategy) = books(7);
        let lease = lane.stamp().expect("the batch's stamp");
        lane.record_signed(
            &lease,
            B256::repeat_byte(0x11),
            B256::repeat_byte(0x22),
            100,
            None,
        )
        .expect("record the signed stamp");
        // Both books, the same pairing `promote_broadcast` writes.
        authority
            .record_broadcast(&lease)
            .expect("promote on the authority book");
        lane.record_broadcast(&lease)
            .expect("promote the broadcast");
        assert_eq!(authority.outstanding_nonces(), vec![7]);

        SubmitBatch::release_expired_broadcast(&lane, &TestVerdict(7));

        assert!(
            authority.outstanding_nonces().is_empty(),
            "the expired slot came back so a dropped tx cannot wedge the prefix"
        );
        assert_eq!(
            ledger.state_of(&strategy, 7),
            Some(SubmissionState::Stale),
            "the expired record is closed stale with the slot release"
        );
    }

    #[test]
    fn an_expired_broadcast_release_lets_a_successor_sign_the_reused_nonce() {
        let (authority, ledger, lane, strategy) = books(7);
        let lease = lane.stamp().expect("the expired batch's stamp");
        lane.record_signed(
            &lease,
            B256::repeat_byte(0x11),
            B256::repeat_byte(0x22),
            100,
            None,
        )
        .expect("record the signed stamp");
        authority
            .record_broadcast(&lease)
            .expect("promote on the authority book");
        lane.record_broadcast(&lease)
            .expect("promote the broadcast");

        SubmitBatch::release_expired_broadcast(&lane, &TestVerdict(7));

        let successor = lane.stamp().expect("the released slot is reissued");
        assert_eq!(successor.nonce(), 7);
        lane.record_signed(
            &successor,
            B256::repeat_byte(0x33),
            B256::repeat_byte(0x44),
            101,
            Some(B256::repeat_byte(0x22)),
        )
        .expect("the successor signs the reused nonce after release");
        assert_eq!(
            ledger.state_of(&strategy, 7),
            Some(SubmissionState::Signed),
            "the reused nonce carries the successor's record"
        );
        assert_eq!(
            ledger
                .record_of(&strategy, 7)
                .expect("record")
                .bundle_hash(),
            B256::repeat_byte(0x44)
        );
    }

    #[tokio::test]
    async fn an_unreadable_relay_answer_holds_the_lease_and_the_ledger_record() {
        // The relay's answer cannot be read back as a transaction hash. The
        // bytes were sent, so whether they are live is unknown: the classifier
        // holds — the lease stays reserved and the ledger record parks in
        // DeliveryUnknown — and no monitor is spawned, because there is no hash
        // to track.
        let asserter = Asserter::new();
        asserter.push_success(&empty_access_list_response());
        asserter.push_success(&serde_json::json!("0xnot-a-transaction-hash"));
        let provider = mock_provider(&asserter);
        let (dispatcher, _abort) = test_dispatcher();
        let s = signer();
        let probe: Arc<dyn ReceiptProbe + Send + Sync> = Arc::new(NoopProbe);
        let (authority, ledger, lane, strategy) = books(7);

        let outcome = dispatch_and_submit(
            vec![candidate(1, 5_000_000_000u128, &[POOL_A])],
            &dispatcher,
            &provider,
            &s,
            probe,
            &lane,
            100,
            false,
            false,
            &[],
            SubmissionTarget::Public,
        )
        .await
        .unwrap();

        assert_eq!(outcome.skipped_count(), 1);
        assert_eq!(outcome.submitted_count(), 0);
        let hold = authority.hold_of(&strategy).expect("held slot");
        assert_eq!(
            hold.nonce(),
            7,
            "ambiguity keeps the slot: the bytes may be live"
        );
        assert_eq!(
            hold.fees(),
            HeldFees::new(2_500_000_000, 1_000_000_000),
            "the hold records the signed bytes' own caps, which a replacement must dominate"
        );
        assert_eq!(hold.entered_at_head(), 100);
        assert_eq!(
            authority.lease_of(&strategy),
            None,
            "the lease became the hold: the lane may not stamp a fresh nonce over it"
        );
        assert_eq!(authority.outstanding_nonces(), vec![7]);
        assert_eq!(
            ledger.state_of(&strategy, 7),
            Some(SubmissionState::DeliveryUnknown)
        );
        assert_eq!(dispatcher.lock().unwrap().active_task_count(), 0);
        assert!(!dispatcher
            .lock()
            .unwrap()
            .is_pool_pending(&PoolKey::new(POOL_A)));
    }

    #[tokio::test]
    async fn a_lane_parked_on_its_own_hold_aborts_the_batch_instead_of_reissuing() {
        // The lane's previous delivery left its fate open at nonce 7. The next
        // batch must not sign a second transaction over a possibly-live one, so
        // the stamp declines and every candidate it stops leaves a blocked
        // record — the silent re-issue is closed at the submit path, not only in
        // the authority.
        let asserter = Asserter::new();
        let provider = mock_provider(&asserter);
        let (dispatcher, _abort) = test_dispatcher();
        let s = signer();
        let probe: Arc<dyn ReceiptProbe + Send + Sync> = Arc::new(NoopProbe);
        let (authority, ledger, lane, strategy) = books(7);

        let lease = lane.stamp().expect("the previous batch's stamp");
        lane.record_signed(
            &lease,
            B256::repeat_byte(0x11),
            B256::repeat_byte(0x22),
            100,
            None,
        )
        .expect("record signed");
        lane.record_hold(&lease, HeldFees::new(3_000_000_000, 1_000_000_000), 100)
            .expect("park the hold");
        ledger
            .record_delivery_unknown(&strategy, 7)
            .expect("ledger hold");

        let outcome = dispatch_and_submit(
            vec![
                candidate(1, 5_000_000_000u128, &[POOL_A]),
                candidate(2, 4_000_000_000u128, &[POOL_B]),
            ],
            &dispatcher,
            &provider,
            &s,
            probe,
            &lane,
            101,
            false,
            false,
            &[],
            SubmissionTarget::Public,
        )
        .await
        .unwrap();

        assert_eq!(
            outcome.records,
            vec![
                SubmitRecord::Skipped {
                    candidate_id: CandidateId::new(1, deployment_id()),
                    reason: SkipReason::NonceContended,
                },
                SubmitRecord::Skipped {
                    candidate_id: CandidateId::new(2, deployment_id()),
                    reason: SkipReason::NonceContended,
                },
            ]
        );
        assert!(
            asserter.read_q().is_empty(),
            "nothing is signed over the possibly-live nonce"
        );
        assert_eq!(
            authority.hold_of(&strategy).map(|hold| hold.nonce()),
            Some(7),
            "the hold survives the declined batch"
        );
        assert_eq!(
            ledger.state_of(&strategy, 7),
            Some(SubmissionState::DeliveryUnknown)
        );
    }

    #[tokio::test]
    async fn a_declined_stamp_records_every_candidate_the_abort_stops() {
        // Another strategy's reservation sits below the confirmed head, so this
        // lane's stamp is declined before anything is signed. The batch stops —
        // and every candidate it stops leaves a blocked record instead of
        // vanishing into an unprocessed tail.
        let asserter = Asserter::new();
        let provider = mock_provider(&asserter);
        let (dispatcher, _abort) = test_dispatcher();
        let s = signer();
        let probe: Arc<dyn ReceiptProbe + Send + Sync> = Arc::new(NoopProbe);
        let (authority, ledger, lane, strategy) = books(5);
        let other = authority.mint_lane(
            degenbot_substrate::nonce::StrategyId::new("other"),
            Arc::new(SubmissionLedger::new()),
            degenbot_substrate::nonce::LanePolicy::default(),
        );
        assert_eq!(
            other.stamp().expect("the other lane holds nonce 5").nonce(),
            5
        );
        authority.set_confirmed(6);

        let outcome = dispatch_and_submit(
            vec![
                candidate(1, 5_000_000_000u128, &[POOL_A]),
                candidate(2, 4_000_000_000u128, &[POOL_B]),
            ],
            &dispatcher,
            &provider,
            &s,
            probe,
            &lane,
            100,
            false,
            false,
            &[],
            SubmissionTarget::Public,
        )
        .await
        .unwrap();

        assert_eq!(outcome.submitted_count(), 0);
        assert_eq!(
            outcome.records,
            vec![
                SubmitRecord::Skipped {
                    candidate_id: CandidateId::new(1, deployment_id()),
                    reason: SkipReason::NonceContended,
                },
                SubmitRecord::Skipped {
                    candidate_id: CandidateId::new(2, deployment_id()),
                    reason: SkipReason::NonceContended,
                },
            ],
            "the candidate in hand and the unprocessed tail are both recorded"
        );
        assert_eq!(outcome.skipped_count(), 2);
        assert!(
            asserter.read_q().is_empty(),
            "the batch stopped at the stamp: nothing was signed or broadcast"
        );
        assert_eq!(
            ledger.records(),
            Vec::new(),
            "no submission record exists for a candidate that never signed"
        );
        assert_eq!(authority.lease_of(&strategy), None);
    }

    #[tokio::test]
    async fn submit_claims_unique_nonces_for_sequential_candidates() {
        // Two candidates, distinct pools. Both submit. Nonces 42 + 43.
        let asserter = Asserter::new();
        asserter.push_success(&empty_access_list_response());
        let hash_a = B256::repeat_byte(0x11);
        asserter.push_success(&tx_hash_response(&format!("{hash_a:?}")));
        asserter.push_success(&empty_access_list_response());
        let hash_b = B256::repeat_byte(0x22);
        asserter.push_success(&tx_hash_response(&format!("{hash_b:?}")));
        let provider = mock_provider(&asserter);
        let (dispatcher, _abort) = test_dispatcher();
        let s = signer();
        let probe: Arc<dyn ReceiptProbe + Send + Sync> = Arc::new(NoopProbe);

        let outcome = dispatch_and_submit(
            vec![
                candidate(1, 5_000_000_000u128, &[POOL_A]),
                candidate(2, 4_000_000_000u128, &[POOL_B]),
            ],
            &dispatcher,
            &provider,
            &s,
            probe,
            &lane(42),
            100,
            false,
            false,
            &[],
            SubmissionTarget::Public,
        )
        .await
        .unwrap();

        assert_eq!(outcome.submitted_count(), 2);
        let nonces: Vec<u64> = outcome
            .records
            .iter()
            .filter_map(|r| match r {
                SubmitRecord::Submitted { nonce, .. } => Some(*nonce),
                SubmitRecord::Skipped { .. } => None,
            })
            .collect();
        assert_eq!(nonces, vec![42, 43]);
    }

    #[tokio::test]
    async fn a_hosted_submission_stamps_through_the_authority_and_records_the_ledger() {
        // Nonces come from the process-wide authority and each signed
        // submission is recorded in the per-head ledger.
        use crate::submission_ledger::{SubmissionLedger, SubmissionState};
        use degenbot_substrate::nonce::{LanePolicy, StrategyId};

        let asserter = Asserter::new();
        asserter.push_success(&empty_access_list_response());
        let hash_a = B256::repeat_byte(0xa1);
        asserter.push_success(&tx_hash_response(&format!("{hash_a:?}")));
        asserter.push_success(&empty_access_list_response());
        let hash_b = B256::repeat_byte(0xb2);
        asserter.push_success(&tx_hash_response(&format!("{hash_b:?}")));
        let provider = mock_provider(&asserter);
        let (dispatcher, _abort) = test_dispatcher();
        let s = signer();
        let probe: Arc<dyn ReceiptProbe + Send + Sync> = Arc::new(NoopProbe);

        let strategy = StrategyId::new("settlement");
        let authority = Arc::new(degenbot_substrate::nonce::NonceAuthority::new(42));
        let ledger = Arc::new(SubmissionLedger::new());
        let lane = Arc::new(authority.mint_lane(
            strategy.clone(),
            Arc::clone(&ledger),
            LanePolicy::default(),
        ));

        let outcome = dispatch_and_submit(
            vec![
                candidate(1, 5_000_000_000u128, &[POOL_A]),
                candidate(2, 4_000_000_000u128, &[POOL_B]),
            ],
            &dispatcher,
            &provider,
            &s,
            probe,
            &lane,
            100,
            false,
            false,
            &[],
            SubmissionTarget::Public,
        )
        .await
        .unwrap();

        assert_eq!(outcome.submitted_count(), 2);
        assert_eq!(
            authority.outstanding_nonces(),
            vec![42, 43],
            "the authority owns both outstanding broadcast nonces"
        );
        assert_eq!(
            ledger.state_of(&strategy, 42),
            Some(SubmissionState::Broadcast)
        );
        assert_eq!(
            ledger.state_of(&strategy, 43),
            Some(SubmissionState::Broadcast)
        );
    }

    // ── fetch_fee_history ──────────────────────────────────────────────────

    #[tokio::test]
    async fn fetch_fee_history_records_percentiles_into_dispatcher() {
        // eth_feeHistory returns reward=[[1e9, 2e9]] (p10=1gwei, p50=2gwei)
        // for block 100. record_priority_fees should store {10: 1e9, 50: 2e9}
        // keyed by block 100.
        let asserter = Asserter::new();
        asserter.push_success(&serde_json::json!({
            "oldestBlock": "0x64",
            "baseFeePerGas": ["0x3b9aca00"],
            "gasUsedRatio": [0.5],
            "reward": [["0x3b9aca00", "0x77359400"]],
        }));
        let provider = mock_provider(&asserter);
        let (dispatcher, _abort) = test_dispatcher();

        let recorded = fetch_fee_history(&provider, &dispatcher, 1, 100, &[10.0, 50.0]).await;

        assert!(recorded);
        let d = dispatcher.lock().unwrap();
        let fees = d.latest_priority_fees();
        assert_eq!(fees.get(&10), Some(&1_000_000_000u128));
        assert_eq!(fees.get(&50), Some(&2_000_000_000u128));
    }

    #[tokio::test]
    async fn fetch_fee_history_tolerates_rpc_failure() {
        // eth_feeHistory fails → no-op, returns false, dispatcher keeps prior
        // state (empty here).
        let asserter = Asserter::new();
        asserter.push_failure_msg("eth_feeHistory failed");
        let provider = mock_provider(&asserter);
        let (dispatcher, _abort) = test_dispatcher();

        let recorded = fetch_fee_history(&provider, &dispatcher, 1, 100, &[10.0, 50.0]).await;

        assert!(!recorded);
    }

    #[tokio::test]
    async fn fetch_fee_history_drops_malformed_percentiles() {
        // The `eth_feeHistory` percentile keys are `f64`; a bare `as u64` cast
        // would silently truncate fractional parts and sign-mangle negatives
        // / NaN into garbage keys. `percentile_key` rejects them, so the ring
        // only ever holds validated whole-number percentile keys.
        let asserter = Asserter::new();
        asserter.push_success(&serde_json::json!({
            "oldestBlock": "0x64",
            "baseFeePerGas": ["0x3b9aca00"],
            "gasUsedRatio": [0.5],
            // Four reward slots for the four requested percentiles.
            "reward": [["0x3b9aca00", "0x77359400", "0x0", "0x0"]],
        }));
        let provider = mock_provider(&asserter);
        let (dispatcher, _abort) = test_dispatcher();

        // p10 valid; 50.5 fractional (rejected); -1.0 negative (rejected);
        // NaN (rejected). Only p10 lands in the ring.
        let recorded = fetch_fee_history(
            &provider,
            &dispatcher,
            1,
            100,
            &[10.0, 50.5, -1.0, f64::NAN],
        )
        .await;

        assert!(recorded);
        let d = dispatcher.lock().unwrap();
        let fees = d.latest_priority_fees();
        assert_eq!(fees.get(&10), Some(&1_000_000_000u128));
        assert!(fees.get(&50).is_none());
        assert!(fees.get(&505).is_none());
        // No garbage key from the negative / NaN casts (would have been
        // `u64::MAX`-ish under a bare `as u64` cast).
        assert_eq!(fees.len(), 1);
    }

    #[tokio::test]
    #[expect(clippy::redundant_closure_for_method_calls)]
    async fn public_fan_out_reaches_explicit_relay_and_read_provider() {
        // The private-broadcast arm's call site passes an extra list that
        // EXPLICITLY contains the read provider (private-first, public
        // fallback). Both transports must receive the raw signed bytes; the
        // first acceptance defines the tracked hash.
        let provider_asserter = Asserter::new();
        let relay_asserter = Asserter::new();
        // The read provider serves the access-list RPC and its own raw send.
        provider_asserter.push_success(&empty_access_list_response());
        let provider_hash = B256::repeat_byte(0xaa);
        provider_asserter.push_success(&tx_hash_response(&format!("{provider_hash:?}")));
        // The relay only sees the raw send.
        let relay_hash = B256::repeat_byte(0xbb);
        relay_asserter.push_success(&tx_hash_response(&format!("{relay_hash:?}")));

        let provider = Arc::new(mock_provider(&provider_asserter));
        let relay = Arc::new(mock_provider(&relay_asserter));
        let (dispatcher, _abort) = test_dispatcher();
        let s = signer();
        let probe: Arc<dyn ReceiptProbe + Send + Sync> = Arc::new(NoopProbe);
        // Additive contract: an extra list naming ONLY the private relay must
        // still fan out to the read provider as the public fallback.
        let extra: Vec<Arc<AlloyProvider>> = vec![Arc::clone(&relay)];

        let outcome = dispatch_and_submit(
            vec![candidate(1, 5_000_000_000u128, &[POOL_A])],
            &dispatcher,
            &provider,
            &s,
            probe,
            &lane(42),
            100,
            false,
            false,
            &extra,
            SubmissionTarget::Public,
        )
        .await
        .unwrap();

        assert_eq!(outcome.submitted_count(), 1);
        let relay_requests = relay_asserter.requests();
        assert_eq!(
            relay_requests.len(),
            1,
            "the explicit relay receives exactly the raw broadcast"
        );
        assert_eq!(relay_requests[0].method(), "eth_sendRawTransaction");
        let relay_raw =
            serde_json::from_str::<serde_json::Value>(relay_requests[0].serialized().get())
                .expect("request json")["params"][0]
                .as_str()
                .expect("raw hex")
                .to_string();
        let provider_requests = provider_asserter.requests();
        assert_eq!(
            provider_requests
                .iter()
                .map(|request| request.method())
                .collect::<Vec<_>>(),
            vec!["eth_createAccessList", "eth_sendRawTransaction"],
            "the read provider receives the access-list call and its own raw broadcast"
        );
        let provider_raw =
            serde_json::from_str::<serde_json::Value>(provider_requests[1].serialized().get())
                .expect("request json")["params"][0]
                .as_str()
                .expect("raw hex")
                .to_string();
        assert_eq!(
            provider_raw, relay_raw,
            "both transports receive the same signed bytes"
        );
        let SubmitRecord::Submitted { tx_hash, .. } = &outcome.records[0] else {
            panic!("expected Submitted, got {:?}", outcome.records[0]);
        };
        assert_eq!(
            *tx_hash, relay_hash,
            "private-first: the relay's acceptance wins the tracked hash"
        );
    }

    // ── test helpers ──────────────────────────────────────────────────────

    /// Aborts every monitor task the test spawned when the dispatcher handle
    /// goes out of scope, including on panic.
    struct AbortOnDrop(Arc<Mutex<Dispatcher>>);

    impl Drop for AbortOnDrop {
        fn drop(&mut self) {
            if let Ok(mut dispatcher) = self.0.lock() {
                dispatcher.abort_all_tasks();
            }
        }
    }

    /// A dispatcher plus the teardown guard that aborts its spawned monitor
    /// tasks at test end.
    fn test_dispatcher() -> (Arc<Mutex<Dispatcher>>, AbortOnDrop) {
        let dispatcher = Arc::new(Mutex::new(Dispatcher::default()));
        (Arc::clone(&dispatcher), AbortOnDrop(dispatcher))
    }

    /// A test-local span capture installed as this thread's subscriber, so the
    /// async tests on the current-thread runtime never share the process-global
    /// capture with sibling tests.
    fn local_span_capture() -> (
        Arc<crate::span_capture::SpanCapture>,
        tracing::subscriber::DefaultGuard,
    ) {
        use tracing_subscriber::layer::SubscriberExt;
        let cap = Arc::new(crate::span_capture::SpanCapture::default());
        let subscriber = tracing_subscriber::registry()
            .with(crate::span_capture::CaptureLayer(Arc::clone(&cap)));
        let guard = tracing::subscriber::set_default(subscriber);
        (cap, guard)
    }

    /// A `ReceiptProbe` that never confirms; the test's dispatcher guard aborts
    /// the monitor task at teardown.
    struct NoopProbe;

    impl ReceiptProbe for NoopProbe {
        fn receipt_inclusion(
            &self,
            _tx_hash: B256,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = crate::SubmissionResult<Option<crate::monitor::ReceiptInclusion>>,
                    > + Send
                    + '_,
            >,
        > {
            Box::pin(async { Ok(None) })
        }

        fn canonical_block_hash(
            &self,
            _block_number: u64,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = crate::SubmissionResult<Option<B256>>> + Send + '_,
            >,
        > {
            Box::pin(async { Ok(None) })
        }
    }
    /// The `dispatch_and_submit` span records the candidate count and outcome
    /// counts (`dry_run` marker path: 1 candidate -> 0 submitted, 1 skipped).
    #[tokio::test]
    async fn dispatch_span_records_candidate_and_outcome_counts() {
        let (cap, _guard) = local_span_capture();
        let asserter = Asserter::new();
        let provider = mock_provider(&asserter);
        let (dispatcher, _abort) = test_dispatcher();
        let s = signer();
        let probe: Arc<dyn ReceiptProbe + Send + Sync> = Arc::new(NoopProbe);

        let outcome = dispatch_and_submit(
            vec![candidate(7, 1_000_000_000u128, &[POOL_A])],
            &dispatcher,
            &provider,
            &s,
            probe,
            &lane(0),
            100,
            true, // dry_run
            false,
            &[],
            SubmissionTarget::Public,
        )
        .await
        .unwrap();
        assert_eq!(outcome.submitted_count(), 0);
        assert_eq!(outcome.skipped_count(), 1);

        let spans: Vec<_> = cap
            .snapshot()
            .into_iter()
            .filter(|(name, _)| name == "degenbot.bundle.dispatch")
            .collect();
        assert_eq!(spans.len(), 1, "one dispatch span captured: {spans:?}");
        let fields = &spans[0].1;
        assert_eq!(fields.get("block.number").map(String::as_str), Some("100"));
        assert_eq!(fields.get("dry_run").map(String::as_str), Some("true"));
        assert_eq!(fields.get("candidates").map(String::as_str), Some("1"));
        assert_eq!(
            fields.get("dispatch.submitted").map(String::as_str),
            Some("0")
        );
        assert_eq!(
            fields.get("dispatch.skipped").map(String::as_str),
            Some("1"),
            "all fields: {fields:?}"
        );
    }

    /// An empty-candidate batch must export NO `degenbot.bundle.dispatch`
    /// span; the call itself is unchanged — outcome/loop bookkeeping is a no-op
    /// with zero candidates.
    #[tokio::test]
    async fn empty_batch_exports_no_dispatch_span() {
        let (cap, _guard) = local_span_capture();
        let asserter = Asserter::new();
        let provider = mock_provider(&asserter);
        let (dispatcher, _abort) = test_dispatcher();
        let s = signer();
        let probe: Arc<dyn ReceiptProbe + Send + Sync> = Arc::new(NoopProbe);

        let outcome = dispatch_and_submit(
            Vec::new(),
            &dispatcher,
            &provider,
            &s,
            probe,
            &lane(0),
            100,
            true,
            false,
            &[],
            SubmissionTarget::Public,
        )
        .await
        .unwrap();
        assert_eq!(outcome.submitted_count(), 0, "empty batch submits nothing");

        let dispatch_spans = cap
            .snapshot()
            .into_iter()
            .filter(|(name, _)| name == "degenbot.bundle.dispatch")
            .count();
        assert_eq!(
            dispatch_spans, 0,
            "an empty-candidate batch must not export a dispatch span"
        );
    }

    // ── MEVBlocker bundle channel (wiring, doc how-to/searchers/bid) ──

    /// A receipt probe that confirms exactly one hash and records every hash it
    /// was asked about — the one-hash witness a bundle delivery needs.
    struct OneHashProbe {
        confirms: B256,
        seen: Mutex<Vec<B256>>,
    }

    impl ReceiptProbe for OneHashProbe {
        fn receipt_inclusion(
            &self,
            tx_hash: B256,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = crate::SubmissionResult<Option<crate::monitor::ReceiptInclusion>>,
                    > + Send
                    + '_,
            >,
        > {
            self.seen.lock().unwrap().push(tx_hash);
            let hit = tx_hash == self.confirms;
            Box::pin(async move {
                Ok(hit.then(|| crate::monitor::ReceiptInclusion::new(1, B256::repeat_byte(0x77))))
            })
        }

        fn canonical_block_hash(
            &self,
            _block_number: u64,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = crate::SubmissionResult<Option<B256>>> + Send + '_,
            >,
        > {
            Box::pin(async { Ok(Some(B256::repeat_byte(0x77))) })
        }
    }

    /// A one-shot in-process WS relay: accepts one connection, captures the
    /// first frame, answers with a bundle id, closes.
    async fn relay_once() -> (String, tokio::task::JoinHandle<serde_json::Value>) {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let addr = listener.local_addr().expect("addr");
        let handle = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("relay connection");
            let mut ws = tokio_tungstenite::accept_async(stream)
                .await
                .expect("ws handshake");
            let frame = ws.next().await.expect("relay frame").expect("frame ok");
            let v: serde_json::Value =
                serde_json::from_str(frame.to_text().expect("text frame")).expect("json frame");
            ws.send(Message::text(
                "{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":\"0x164d7d41f24b7d41f24b7d41f24b7d41f24b7d41f24b7d41f24b7d41f24b7d41\"}",
            ))
            .await
            .expect("relay reply");
            let _ = ws.close(None).await;
            v
        });
        (format!("ws://{addr}"), handle)
    }

    #[tokio::test]
    async fn bundle_channel_sends_only_to_mevblocker_ws_with_target_hash_pinned() {
        // The bid leaves EXCLUSIVELY as eth_sendBundle on the searcher WS:
        // txs[0] = the feed frame's target hash, txs[1] = the signed
        // backrun, blockNumber pinned to the target's block. The provider
        // (public mempool) is never asked to broadcast, and the Submitted
        // record's hash is the signed bytes' — the bundle id stays the
        // auction's own identity.
        let (url, relay) = relay_once().await;
        let asserter = Asserter::new();
        let provider = mock_provider(&asserter);
        let (dispatcher, _abort) = test_dispatcher();
        let s = signer();
        let probe: Arc<dyn ReceiptProbe + Send + Sync> = Arc::new(NoopProbe);

        let target = alloy::primitives::B256::repeat_byte(0x42);
        let bundle = BundleTarget {
            stream_url: url,
            target_tx_hash: target,
            block_number: 4242,
        };
        let outcome = dispatch_and_submit(
            vec![candidate(7, 1_000_000_000u128, &[POOL_A])],
            &dispatcher,
            &provider,
            &s,
            probe,
            &lane(0),
            4241,
            false,
            false,
            &[],
            SubmissionTarget::Bundle(bundle),
        )
        .await
        .expect("bundle dispatch");

        let req = relay.await.expect("relay task");
        assert_eq!(req["method"], "eth_sendBundle");
        let p = &req["params"][0];
        assert_eq!(
            p["txs"][0],
            "0x4242424242424242424242424242424242424242424242424242424242424242"
        );
        let raw = p["txs"][1].as_str().expect("raw tx string");
        assert!(raw.starts_with("0x02"), "signed EIP-1559 bytes: {raw}");
        assert_eq!(p["blockNumber"], "0x1092"); // 4242 pinned
        let uuid = p["replacementUuid"].as_str().expect("uuid");
        assert!(uuid.starts_with("degenbot-"), "deterministic uuid: {uuid}");

        // The recorded hash is the SIGNED BYTES' hash — the only hash a receipt
        // probe can resolve — not the relay's bundle id.
        let raw_hex = p["txs"][1].as_str().expect("raw tx string");
        let raw_bytes = alloy::hex::decode(raw_hex).expect("signed bytes");
        let tx_hash = alloy::primitives::keccak256(&raw_bytes);
        match &outcome.records[..] {
            [SubmitRecord::Submitted {
                candidate_id,
                tx_hash: recorded,
                nonce,
            }] => {
                assert_eq!(*candidate_id, CandidateId::new(7, deployment_id()));
                assert_eq!(
                    *recorded, tx_hash,
                    "the bundle arm's tx hash is keccak(raw_signed), not the auction's bundle id"
                );
                assert_eq!(*nonce, 0);
            }
            other => panic!("expected exactly one Submitted record, got {other:?}"),
        }

        // The probe is asked for that hash and a confirmation resolves the
        // monitor — the bundle id never reaches it.
        let one = OneHashProbe {
            confirms: tx_hash,
            seen: Mutex::new(Vec::new()),
        };
        let submitted = SubmittedTx::new(tx_hash, 0, std::collections::HashSet::new(), 4241);
        let monitor = monitor_pending_transaction_default(submitted, &one, &dispatcher)
            .await
            .expect("monitor runs");
        assert!(
            monitor.is_confirmed(),
            "a probe confirming the signed-bytes hash resolves the monitor: {monitor:?}"
        );
        assert!(
            one.seen.lock().unwrap().contains(&tx_hash),
            "the probe was asked about the signed-bytes hash"
        );
    }

    #[tokio::test]
    async fn bundle_channel_skips_typed_when_relay_unreachable() {
        // No relay on the port → a typed BroadcastFailed skip with the
        // mevblocker attribution, NOT a panic, NOT a public-mempool fallback.
        //
        // The arm's classified policy is Release: the bid is valid for exactly
        // the block it was pinned to and the auction books a bid only by
        // acknowledging it, so the pin bounds the failure's liveness window and
        // a round trip that ends without an acknowledgement leaves no bid for
        // that block. The lease therefore goes back and the ledger closes the
        // released record stale so the slot can be reused.
        let asserter = Asserter::new();
        let provider = mock_provider(&asserter);
        let (dispatcher, _abort) = test_dispatcher();
        let s = signer();
        let probe: Arc<dyn ReceiptProbe + Send + Sync> = Arc::new(NoopProbe);
        let (authority, ledger, lane, strategy) = books(0);

        // A bound-then-dropped listener guarantees connection-refused.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        drop(listener);

        let bundle = BundleTarget {
            stream_url: format!("ws://{addr}"),
            target_tx_hash: alloy::primitives::B256::repeat_byte(0x43),
            block_number: 7,
        };
        let outcome = dispatch_and_submit(
            vec![candidate(9, 999_000_000u128, &[POOL_B])],
            &dispatcher,
            &provider,
            &s,
            probe,
            &lane,
            6,
            false,
            false,
            &[],
            SubmissionTarget::Bundle(bundle),
        )
        .await
        .expect("dispatch completes");

        match outcome.records.as_slice() {
            [SubmitRecord::Skipped {
                candidate_id,
                reason: SkipReason::BroadcastFailed(msg),
            }] => {
                assert_eq!(candidate_id.path_id(), 9);
                assert!(msg.contains("mevblocker bundle"), "attribution: {msg}");
            }
            other => panic!("expected typed broadcast-failure skip, got {other:?}"),
        }
        assert_eq!(
            authority.lease_of(&strategy),
            None,
            "the pinned bid's failure is definitive non-liveness for its slot"
        );
        assert_eq!(ledger.state_of(&strategy, 0), Some(SubmissionState::Stale));
        assert_eq!(dispatcher.lock().unwrap().active_task_count(), 0);
    }

    #[tokio::test]
    async fn builder_relay_arm_releases_the_lease_when_every_relay_rejects() {
        // No relay is listening, so every POST is a rejection and no relay
        // holds the bundle. As with the auction arm, the bid is pinned to one
        // block: the pin bounds the failure's liveness window, so the arm's
        // classified policy is Release, the lease goes back, and the ledger
        // closes the record stale.
        let asserter = Asserter::new();
        asserter.push_success(&empty_access_list_response());
        let provider = mock_provider(&asserter);
        let (dispatcher, _abort) = test_dispatcher();
        let s = signer();
        let probe: Arc<dyn ReceiptProbe + Send + Sync> = Arc::new(NoopProbe);
        let (authority, ledger, lane, strategy) = books(3);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        drop(listener);

        let target = SubmissionTarget::BuilderRelay {
            relays: vec![format!("http://{addr}")],
            target_raw: Bytes::from_static(&[0x02, 0xf8, 0x01]),
            block_number: 42,
        };
        let outcome = dispatch_and_submit(
            vec![candidate(4, 1_000_000_000u128, &[POOL_A])],
            &dispatcher,
            &provider,
            &s,
            probe,
            &lane,
            41,
            false,
            false,
            &[],
            target,
        )
        .await
        .expect("dispatch completes");

        assert_eq!(
            outcome.records,
            vec![SubmitRecord::Skipped {
                candidate_id: CandidateId::new(4, deployment_id()),
                reason: SkipReason::BroadcastFailed(
                    "every builder relay rejected the bundle".to_string()
                ),
            }]
        );
        assert_eq!(authority.lease_of(&strategy), None);
        assert_eq!(ledger.state_of(&strategy, 3), Some(SubmissionState::Stale));
        assert_eq!(dispatcher.lock().unwrap().active_task_count(), 0);
    }
}
