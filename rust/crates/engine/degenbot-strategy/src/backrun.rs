//! The backrun arm's decision layer and typed knobs.
//!
//! The arm owns the full edge — `MEVBlocker` feed -> hub classification ->
//! exact-sim oracle gate -> budgeted bid via the submission leaf — and runs
//! as the hosted `BackrunDriver` on the one-process `StrategyHost`. The
//! DECISION layer lives here as a pure function ([`decide`]) so the safety
//! invariants are testable without a network.
//!
//! Safety model:
//! - observe-only default: `BackrunConfig::bid_mode_legal` requires `bid_mode`
//!   AND a non-zero budget;
//! - no bid without a passing sim (the oracle gate is upstream of `decide`);
//! - hard per-bundle + cumulative budget caps;
//! - a STOP kill-switch file (`stop_file`) halts all bidding;
//! - a target whose tx already mined never dispatches (`gate_mined_target`
//!   reports `already_settled`; pinned by
//!   `mined_target_gate_observes_already_settled`).

use std::path::PathBuf;

use alloy::primitives::U256;
use degenbot_config::BotConfig;
use degenbot_substrate::pool_ingress::VerifyLevel;

use crate::pending_tx::FrameProduct;
use crate::strategy_plane::{Strategy, StrategyName};

/// One ecosystem's submission slot: the half of the strategy composition the
/// two backrun arms differ in. The reaction machinery (frame feed, anchored
/// discovery, decide gate, sim, dispatch) is shared; only the values named
/// here vary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubmissionSlot {
    /// The `MEVBlocker` bundle auction. The signed backrun is bid through
    /// `eth_sendBundle` on the searcher WebSocket, and the raw-broadcast
    /// fan-out leads with the private endpoint (when set) before the read
    /// provider fallback.
    Mevblocker {
        /// The searcher WebSocket the bundle is anchored on.
        bundle_url: String,
        /// Private-broadcast RPC. `None` leaves the raw fan-out to the read
        /// provider alone; the bundle arm is unaffected either way.
        private_url: Option<String>,
    },
    /// The public-mempool composition: no auction, the signed backrun goes raw
    /// across the public relay fan-out with the read provider as fallback.
    PublicFanOut {
        /// The public relay URLs, in fan-out order.
        relays: Vec<String>,
    },
    /// The Flashbots-compatible builder-relay composition: the TARGET's
    /// verbatim signed bytes + the signed backrun leave as ONE
    /// `eth_sendBundle` POST to every relay over HTTPS — no auction host
    /// in the path and deliberately NO public raw fan-out (the bundle POST
    /// is the entire submission).
    BuilderRelay {
        /// The builder relay URLs, in fan-out order.
        relays: Vec<String>,
    },
}

impl SubmissionSlot {
    /// The ordered raw-broadcast relay URLs this slot names, private-first for
    /// the `MEVBlocker` slot. Empty means the submit leaf falls back to the read
    /// provider alone. The `BuilderRelay` slot names none: its bundle POSTs
    /// are the submission, so a stray raw broadcast would leak the backrun
    /// outside the bundle.
    #[must_use]
    pub fn raw_relay_urls(&self) -> Vec<String> {
        match self {
            Self::Mevblocker {
                private_url: Some(url),
                ..
            } => vec![url.clone()],
            Self::PublicFanOut { relays } => relays.clone(),
            // Both auction-free-raw arms: the `MEVBlocker` slot without a
            // private endpoint falls back to the read provider (empty list),
            // and the builder-relay slot's bundle POST delivers itself.
            Self::Mevblocker {
                private_url: None, ..
            }
            | Self::BuilderRelay { .. } => Vec::new(),
        }
    }

    /// Whether this slot names a private (non-public) broadcast endpoint.
    #[must_use]
    pub const fn names_private_endpoint(&self) -> bool {
        matches!(
            self,
            Self::Mevblocker {
                private_url: Some(_),
                ..
            }
        )
    }
}

/// The backrun driver's typed config, built from one per-ecosystem facet plus
/// the chain-node join its boot resolves.
///
/// The key never leaves the signer — only `key_file` is named here.
#[derive(Debug, Clone)]
pub struct BackrunConfig {
    /// The pending-transaction source: the `MEVBlocker` searcher feed (the
    /// mevblocker arm, resolved from the same endpoints as its submission slot;
    /// the txpool arm leaves it unused — its driver scans the chain node's
    /// txpool).
    pub feed_url: String,
    pub rpc_url: String,
    pub key_file: Option<PathBuf>,
    /// Explicit bid-mode flag. Off = observe-only.
    pub bid_mode: bool,
    /// Cumulative bid budget cap in wei; bid mode REQUIRES non-zero.
    pub budget_wei: U256,
    /// Hard per-submission cap in wei.
    pub max_bundle_wei: U256,
    /// Kill-switch path: if the file exists, bidding halts (then the loop).
    pub stop_file: PathBuf,
    /// Sign-nothing dispatch (`strategy.*.dry_run`).
    pub dry_run: bool,
    /// The builder's bribe share in bips, clamped to the `10_000` ceiling.
    pub bribe_bips: u16,
    /// Composed-bundle gas estimate priced into the net-of-gas bid gate.
    pub bundle_gas_est: u64,
    /// The envelope gate's profit floor (wei): a declared chain whose solver
    /// bound tops out below this skips without a simulation.
    pub gas_floor_wei: u64,
    /// Chain-sample verification policy for ingress V3 tick-map admission.
    pub verify_ticks: VerifyLevel,
    /// The operator's priority fee in gwei.
    pub priority_fee_gwei: u64,
    /// Bundle-sim endpoint; unset reuses the chain node.
    pub sim_url: Option<String>,
    /// Live deep-pair ranking sanity-probe gate.
    pub rank_evidence: bool,
    /// Discovery fan-out cap (cycles per frame).
    pub connectors: usize,
    /// Hop-depth cap per discovered cycle (the WETH pin plus up to
    /// `cycle_max_hops - 1` connectors).
    pub cycle_max_hops: usize,
    /// Offline dry-run's pinned head block.
    pub fixture_head: Option<u64>,
    /// Executor contract address (validated at the driver boot).
    pub executor: String,
    /// Executor owner / sim caller (the facet's declared default is the
    /// deployed backrun executor's owner).
    pub operator: String,
    /// Dry-run fixture frames path (`logging.dry_run_jsonl`).
    pub dry_run_jsonl: Option<PathBuf>,
    /// The submission slot this composition binds.
    pub submission: SubmissionSlot,
    /// The Aave market ids whose database state this strategy declares it
    /// consumes (`strategy.*_backrun.aave_markets`), raw as declared: the boot
    /// parses and admits them. Empty declares nothing — the pool-only path.
    pub aave_markets: Vec<String>,
}

/// The knob set shared by both per-ecosystem facets. The two facet types are
/// distinct, so this is the one place their common fields collapse.
struct BackrunKnobs {
    active_endpoints: Option<String>,
    key_file: Option<PathBuf>,
    bid_mode: bool,
    budget_wei: u128,
    max_bundle_wei: u128,
    stop_file: PathBuf,
    dry_run: bool,
    bribe_bips: u64,
    bundle_gas_est: u64,
    gas_floor_wei: u64,
    verify_ticks: VerifyLevel,
    priority_fee_gwei: u64,
    sim_url: Option<String>,
    rank_evidence: bool,
    connectors: usize,
    cycle_max_hops: usize,
    fixture_head: Option<u64>,
    executor: String,
    operator: String,
    aave_markets: Option<String>,
}

impl BackrunKnobs {
    fn into_config(
        self,
        cfg: &BotConfig,
        rpc_url: String,
        submission: SubmissionSlot,
    ) -> BackrunConfig {
        let feed_url = match &submission {
            SubmissionSlot::Mevblocker { bundle_url, .. } => bundle_url.clone(),
            SubmissionSlot::PublicFanOut { .. } | SubmissionSlot::BuilderRelay { .. } => {
                degenbot_config::DEFAULT_BACKRUN_STREAM_URL.to_string()
            }
        };
        BackrunConfig {
            // The MEVBlocker source is the submission slot's own endpoint, so a
            // configured searcher feed cannot diverge from the relay it binds.
            feed_url,
            rpc_url,
            key_file: self.key_file,
            bid_mode: self.bid_mode,
            budget_wei: U256::from(self.budget_wei),
            max_bundle_wei: U256::from(self.max_bundle_wei),
            stop_file: self.stop_file,
            dry_run: self.dry_run,
            bribe_bips: u16::try_from(self.bribe_bips.min(10_000)).unwrap_or(10_000),
            bundle_gas_est: self.bundle_gas_est,
            gas_floor_wei: self.gas_floor_wei,
            verify_ticks: self.verify_ticks,
            priority_fee_gwei: self.priority_fee_gwei,
            sim_url: self.sim_url,
            rank_evidence: self.rank_evidence,
            connectors: self.connectors,
            cycle_max_hops: self.cycle_max_hops,
            fixture_head: self.fixture_head,
            executor: self.executor,
            operator: self.operator,
            dry_run_jsonl: cfg.logging.dry_run_jsonl.clone(),
            submission,
            aave_markets: self
                .aave_markets
                .as_deref()
                .into_iter()
                .flat_map(|raw| raw.split(','))
                .map(str::trim)
                .filter(|entry| !entry.is_empty())
                .map(str::to_string)
                .collect(),
        }
    }
}

/// The shared facet projection seam. The public config structs remain
/// separate operator surfaces, while this trait owns the one field mapping
/// into the runtime knobs consumed by both backrun compositions.
trait BackrunFacet {
    fn backrun_knobs(&self) -> BackrunKnobs;
}

/// Generate the common projection once for both generated config types.
///
/// The schema intentionally keeps two public facet namespaces, but adding a
/// shared runtime knob must not require maintaining two hand-written field
/// lists in this module.
macro_rules! impl_backrun_facet {
    ($facet:ty) => {
        impl BackrunFacet for $facet {
            fn backrun_knobs(&self) -> BackrunKnobs {
                BackrunKnobs {
                    active_endpoints: self.endpoints.clone(),
                    key_file: self.key_file.clone(),
                    bid_mode: self.bid_mode,
                    budget_wei: self.budget_wei,
                    max_bundle_wei: self.max_bundle_wei,
                    stop_file: self.stop_file.clone(),
                    dry_run: self.dry_run,
                    bribe_bips: self.bribe_bips,
                    bundle_gas_est: self.bundle_gas_est,
                    gas_floor_wei: self.gas_floor_wei,
                    verify_ticks: to_verify_level(self.verify_ticks),
                    priority_fee_gwei: self.priority_fee_gwei,
                    sim_url: self.sim_url.clone(),
                    rank_evidence: self.rank_evidence,
                    connectors: self.connectors,
                    cycle_max_hops: self.cycle_max_hops,
                    fixture_head: self.fixture_head,
                    executor: self.executor.clone(),
                    operator: self.operator.clone(),
                    aave_markets: self.aave_markets.clone(),
                }
            }
        }
    };
}

impl_backrun_facet!(degenbot_config::StrategyMevblockerBackrunConfig);
impl_backrun_facet!(degenbot_config::StrategyTxpoolBackrunConfig);

/// Project the config facet's `verify_ticks` enum onto the ingress policy.
fn to_verify_level(v: degenbot_config::VerifyTicks) -> VerifyLevel {
    match v {
        degenbot_config::VerifyTicks::Strict => VerifyLevel::Strict,
        degenbot_config::VerifyTicks::Bootstrap => VerifyLevel::Bootstrap,
        degenbot_config::VerifyTicks::Off => VerifyLevel::Off,
    }
}

impl BackrunKnobs {
    /// The `MEVBlocker` submission slot: the bundle bound to the facet's
    /// searcher WebSocket (or the pinned default) plus the private endpoint.
    fn mevblocker_slot(
        &self,
        f: &degenbot_config::StrategyMevblockerBackrunConfig,
    ) -> SubmissionSlot {
        SubmissionSlot::Mevblocker {
            bundle_url: resolve_arm_endpoint(
                "mevblocker_backrun",
                self.active_endpoints.as_deref(),
                degenbot_config::DEFAULT_BACKRUN_STREAM_URL,
            ),
            private_url: f.mevblocker_url.clone(),
        }
    }

    /// The builder-relay submission slot: the facet's `eth_sendBundle` relay
    /// list (or the pinned default set).
    fn txpool_slot(&self) -> SubmissionSlot {
        SubmissionSlot::BuilderRelay {
            relays: resolve_arm_endpoints(
                "txpool_backrun",
                self.active_endpoints.as_deref(),
                degenbot_config::DEFAULT_TXPOOL_BACKRUN_RELAYS,
            ),
        }
    }
}

/// Resolve one activated facet's first endpoint, falling back to a pinned
/// default. The boots refuse an unsettled active facet before this runs, so
/// the fallback only serves an inactive or fixture construction.
fn resolve_arm_endpoint(facet: &'static str, endpoints: Option<&str>, default: &str) -> String {
    split_arm_endpoints(facet, endpoints, std::slice::from_ref(&default))
        .into_iter()
        .next()
        .unwrap_or_else(|| default.to_string())
}

/// Resolve an activated facet's endpoint list, falling back to a pinned
/// default set.
fn resolve_arm_endpoints(
    facet: &'static str,
    endpoints: Option<&str>,
    default: &[&str],
) -> Vec<String> {
    split_arm_endpoints(facet, endpoints, default)
}

fn split_arm_endpoints(
    _facet: &'static str,
    endpoints: Option<&str>,
    default: &[&str],
) -> Vec<String> {
    let urls: Vec<String> = endpoints
        .into_iter()
        .flat_map(|raw| raw.split(','))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    if urls.is_empty() {
        default.iter().map(|url| (*url).to_string()).collect()
    } else {
        urls
    }
}

/// Shared storage/access surface for the two public backrun compositions.
///
/// The ecosystem-specific wrappers below retain their identities and
/// submission-slot construction; only the common `BackrunConfig` ownership is
/// factored out here.
#[derive(Debug, Clone)]
struct BackrunComposition {
    config: BackrunConfig,
}

impl BackrunComposition {
    fn new(config: BackrunConfig) -> Self {
        Self { config }
    }

    fn config(&self) -> &BackrunConfig {
        &self.config
    }

    fn into_config(self) -> BackrunConfig {
        self.config
    }
}

/// The MEVBlocker-ecosystem backrun strategy: the shared pending-transaction
/// reaction composed over per-ecosystem facets.
///
/// | Slot | Binding |
/// |---|---|
/// | **source** | the MEVBlocker searcher pending-tx feed |
/// | **infrastructure** | the connector-index route registry |
/// | **calculation** | the anchored-dfs WETH-closing solver |
/// | **encoder** | the composed executor calldata |
/// | **simulator** | the frame replay + `eth_callMany` oracle gate |
/// | **submission** | the MEVBlocker searcher bundle, private broadcast first |
#[derive(Debug, Clone)]
pub struct MevblockerBackrun {
    composition: BackrunComposition,
}

impl MevblockerBackrun {
    /// Build the composition from the loaded config's
    /// `strategy.mevblocker_backrun` facet plus the chain-node join.
    #[must_use]
    pub fn from_config(cfg: &BotConfig, rpc_url: String) -> Self {
        let facet = &cfg.strategy.mevblocker_backrun;
        let knobs = facet.backrun_knobs();
        let submission = knobs.mevblocker_slot(facet);
        Self {
            composition: BackrunComposition::new(knobs.into_config(cfg, rpc_url, submission)),
        }
    }
}

impl Strategy for MevblockerBackrun {
    const NAME: StrategyName = StrategyName::MevblockerBackrun;
}

/// The builder-relay backrun strategy: the same pending-transaction reaction,
/// discovering targets in the chain node's txpool and submitting
/// Flashbots-compatible `eth_sendBundle` bundles (target's verbatim signed
/// bytes + the signed backrun) to every configured builder relay.
///
/// | Slot | Binding |
/// |---|---|
/// | **source** | the node txpool feed (`newPendingTransactions` + by-hash fetch) |
/// | **infrastructure** | the connector-index route registry |
/// | **calculation** | the anchored-dfs WETH-closing solver |
/// | **encoder** | the composed executor calldata |
/// | **simulator** | the frame replay + `eth_callMany` oracle gate |
/// | **submission** | the Flashbots-compatible builder relay fan-out |
#[derive(Debug, Clone)]
pub struct TxpoolBackrun {
    composition: BackrunComposition,
}

impl TxpoolBackrun {
    /// Build the composition from the loaded config's `strategy.txpool_backrun`
    /// facet plus the chain-node join.
    #[must_use]
    pub fn from_config(cfg: &BotConfig, rpc_url: String) -> Self {
        let facet = &cfg.strategy.txpool_backrun;
        let knobs = facet.backrun_knobs();
        let submission = knobs.txpool_slot();
        Self {
            composition: BackrunComposition::new(knobs.into_config(cfg, rpc_url, submission)),
        }
    }
}

impl Strategy for TxpoolBackrun {
    const NAME: StrategyName = StrategyName::TxpoolBackrun;
}

macro_rules! impl_backrun_composition_accessors {
    ($composition:ty) => {
        impl $composition {
            /// The composed driver config.
            #[must_use]
            pub fn config(&self) -> &BackrunConfig {
                self.composition.config()
            }

            /// Consume the composition into the driver config.
            #[must_use]
            pub fn into_config(self) -> BackrunConfig {
                self.composition.into_config()
            }
        }
    };
}

impl_backrun_composition_accessors!(MevblockerBackrun);
impl_backrun_composition_accessors!(TxpoolBackrun);

impl BackrunConfig {
    /// The bid-mode legality gate: explicit flag AND non-zero budget.
    #[must_use]
    pub fn bid_mode_legal(&self) -> bool {
        self.bid_mode && !self.budget_wei.is_zero()
    }
}

/// Why a frame did not bid: the closed label vocabulary the payload-free
/// [`FrameProduct::Observed`], [`FrameProduct::Parked`] and
/// [`FrameProduct::Dropped`] arms carry.
///
/// The variant set IS the value set of the
/// `degenbot_backrun_frame_observed{reason}` metric, and [`Self::as_str`] is
/// the only conversion to the wire label (JSONL, tracing, counter). Evidence
/// that varies per frame (nonces, raw payloads) rides the JSONL trace in
/// [`crate::frame_pipeline`], never a variant payload, so a label can never be
/// built out of chain data.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ObserveReason {
    /// The operator's stop file is present: drop before any bid is sized.
    KillSwitch,
    /// The wallet's spent budget cannot cover the next bid.
    BudgetExhausted,
    /// Default mode: journal/publish only, never bid.
    ObserveOnly,
    /// Gross profit cannot cover the wallet's gas plus the keep margin.
    NetAfterGasUnprofitable,
    /// Fixture mode skips the live bundle sim by design.
    SimSkippedFixtureMode,
    /// The bundle sim rejected a composed candidate.
    SimGateFailed,
    /// The frame surfaced no candidate at all.
    NoCandidate,
    /// A non-base-quote fan dropped a real quote-land candidate.
    NonBaseQuote,
    /// The frame's nonce is already consumed on chain.
    AlreadySettled,
    /// The frame's nonce sits ahead of the parent: parked until the gap fills.
    GapPending,
    /// The frame cannot run as fetched (zero gas, call gas over the limit).
    MalformedTransaction,
    /// The frame's fee fields cannot clear the base fee.
    MispricedTransaction,
    /// The frame's replay failed for a retryable class.
    ReplayFailed,
    /// A hydrated predecessor cannot run as fetched.
    PredecessorMalformed,
    /// A hydrated predecessor failed for a retryable class.
    PredecessorReplayFailed,
    /// No replay handle served this head.
    ReplayUnavailable,
    /// The frame reverted on replay.
    Reverted,
    /// The frame touched a pool family the workspace does not support.
    FamilyUnsupported,
    /// The frame touched the V4 manager with no tracked roster.
    V4Unsupported,
    /// The frame's Aave-dependent work was refused at the work-admission seam:
    /// no healthy continuous updater admitted a current read (ADR-112 D7).
    AaveWorkRefused,
}

impl ObserveReason {
    /// Every variant, in declaration order: the closed metric value set.
    pub const ALL: &'static [Self] = &[
        Self::KillSwitch,
        Self::BudgetExhausted,
        Self::ObserveOnly,
        Self::NetAfterGasUnprofitable,
        Self::SimSkippedFixtureMode,
        Self::SimGateFailed,
        Self::NoCandidate,
        Self::NonBaseQuote,
        Self::AlreadySettled,
        Self::GapPending,
        Self::MalformedTransaction,
        Self::MispricedTransaction,
        Self::ReplayFailed,
        Self::PredecessorMalformed,
        Self::PredecessorReplayFailed,
        Self::ReplayUnavailable,
        Self::Reverted,
        Self::FamilyUnsupported,
        Self::V4Unsupported,
        Self::AaveWorkRefused,
    ];

    /// The label the JSONL trace, the spans, and the metric carry.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::KillSwitch => "kill_switch",
            Self::BudgetExhausted => "budget_exhausted",
            Self::ObserveOnly => "observe_only",
            Self::NetAfterGasUnprofitable => "net_after_gas_unprofitable",
            Self::SimSkippedFixtureMode => "sim_skipped_fixture_mode",
            Self::SimGateFailed => "sim_gate_failed",
            Self::NoCandidate => "no_candidate",
            Self::NonBaseQuote => "non_base_quote",
            Self::AlreadySettled => "already_settled",
            Self::GapPending => "gap_pending",
            Self::MalformedTransaction => "malformed_transaction",
            Self::MispricedTransaction => "mispriced_transaction",
            Self::ReplayFailed => "replay_failed",
            Self::PredecessorMalformed => "predecessor_malformed",
            Self::PredecessorReplayFailed => "predecessor_replay_failed",
            Self::ReplayUnavailable => "replay_unavailable",
            Self::Reverted => "reverted",
            // The one hyphenated label: this bucket names a pool family, not a
            // snake_case death class.
            Self::FamilyUnsupported => "family-unsupported",
            Self::V4Unsupported => "v4_unsupported",
            Self::AaveWorkRefused => "aave_work_refused",
        }
    }

    /// The truthful observe label for an un-composed frame: a non-base-quote
    /// fan whose normalization hop could not be priced dropped a real
    /// quote-land candidate — distinct from "no work on this frame" — unless a
    /// WETH-closing candidate actually solved (then `self`, which already
    /// explains the composed/sim verdict, stays).
    #[must_use]
    pub const fn honest(self, non_base_quote_dropped: bool, solved_any: bool) -> Self {
        match (self, non_base_quote_dropped, solved_any) {
            (Self::NoCandidate, true, false) => Self::NonBaseQuote,
            _ => self,
        }
    }
}

impl std::fmt::Display for ObserveReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The bid-path liveness gate: a target whose tx already mined cannot be
/// backrun, so its dispatch is refused with the truthful observe reason. The
/// receipt probe runs on the bid path (after `decide`, before dispatch); this
/// pure gate turns its evidence into the final product. A probe failure
/// carries no positive evidence, so it must not kill the bid -- the `MEVBlocker`
/// bundle's block anchoring is the final backstop.
#[must_use]
pub fn gate_mined_target(product: FrameProduct, target_receipt_found: bool) -> FrameProduct {
    match product {
        FrameProduct::Bidding { .. } if target_receipt_found => FrameProduct::Observed {
            reason: ObserveReason::AlreadySettled,
        },
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The facet knob reaches the driver config: the envelope-gate floor is
    /// operator-tunable (the compiled-in 5e13 wei stance is retired), and the
    /// declared default is 1 wei (solve-anything, gate at bid time).
    #[test]
    fn gas_floor_knob_flows_from_the_facet() {
        let c = MevblockerBackrun::from_config(&BotConfig::default(), String::new()).into_config();
        assert_eq!(c.gas_floor_wei, 1, "declared facet default");
        let mut cfg = BotConfig::default();
        cfg.strategy.mevblocker_backrun.gas_floor_wei = 123_456;
        let c = MevblockerBackrun::from_config(&cfg, String::new()).into_config();
        assert_eq!(c.gas_floor_wei, 123_456, "the knob is wired, not ignored");
    }

    /// The chain-sample policy reaches the driver config and maps every facet
    /// value onto the ingress policy; the default is `Bootstrap`.
    #[test]
    fn verify_ticks_knob_flows_from_the_facet() {
        let c = MevblockerBackrun::from_config(&BotConfig::default(), String::new()).into_config();
        assert_eq!(c.verify_ticks, VerifyLevel::Bootstrap, "declared default");

        for (facet, expected) in [
            (degenbot_config::VerifyTicks::Strict, VerifyLevel::Strict),
            (
                degenbot_config::VerifyTicks::Bootstrap,
                VerifyLevel::Bootstrap,
            ),
            (degenbot_config::VerifyTicks::Off, VerifyLevel::Off),
        ] {
            let mut cfg = BotConfig::default();
            cfg.strategy.mevblocker_backrun.verify_ticks = facet;
            let c = MevblockerBackrun::from_config(&cfg, String::new()).into_config();
            assert_eq!(c.verify_ticks, expected, "the knob is wired, not ignored");
        }

        let mut cfg = BotConfig::default();
        cfg.strategy.txpool_backrun.verify_ticks = degenbot_config::VerifyTicks::Strict;
        let c = TxpoolBackrun::from_config(&cfg, String::new()).into_config();
        assert_eq!(c.verify_ticks, VerifyLevel::Strict, "peer facet wired too");
    }

    /// A bid-able product over a fixed bid, for the gate tests: the payload is
    /// irrelevant to the gate, only the arm is.
    fn a_bidding_product(bid_wei: U256) -> FrameProduct {
        FrameProduct::Bidding {
            calldata: alloy::primitives::Bytes::from(vec![0x01]),
            economics: crate::frame_pipeline::BidEconomics {
                gross_profit_wei: 1,
                wallet_gas_cost_wei: 0,
                bribe_bips: 0,
            },
            requested_bid: bid_wei,
            bid_wei,
        }
    }

    #[test]
    fn mined_target_gate_observes_already_settled() {
        // A mined target can never be backrun: the receipt-gated product is
        // `already_settled`, not a bid, so no dispatch can ever see it.
        assert!(
            matches!(
                gate_mined_target(a_bidding_product(U256::from(9)), true),
                FrameProduct::Observed {
                    reason: ObserveReason::AlreadySettled
                }
            ),
            "a mined target refuses the bid arm"
        );
    }

    #[test]
    fn pending_target_gate_lets_a_net_positive_bid_dispatch() {
        assert!(
            matches!(
                gate_mined_target(a_bidding_product(U256::from(9)), false),
                FrameProduct::Bidding { bid_wei, .. } if bid_wei == U256::from(9)
            ),
            "an unmined target keeps the bid arm"
        );
        // An observed product is untouched either way.
        let observe = FrameProduct::Observed {
            reason: ObserveReason::ObserveOnly,
        };
        assert!(matches!(
            gate_mined_target(observe, true),
            FrameProduct::Observed {
                reason: ObserveReason::ObserveOnly
            }
        ));
    }

    /// The reason vocabulary is a closed, reviewed value set: every variant
    /// reaches the metric through exactly one unique label, so no two death
    /// classes can collapse into one `reason` bucket and no new class can ship
    /// without a review moment here.
    #[test]
    fn observe_reasons_are_the_closed_metric_value_set() {
        let labels: Vec<&str> = ObserveReason::ALL
            .iter()
            .copied()
            .map(ObserveReason::as_str)
            .collect();
        assert_eq!(
            labels,
            [
                "kill_switch",
                "budget_exhausted",
                "observe_only",
                "net_after_gas_unprofitable",
                "sim_skipped_fixture_mode",
                "sim_gate_failed",
                "no_candidate",
                "non_base_quote",
                "already_settled",
                "gap_pending",
                "malformed_transaction",
                "mispriced_transaction",
                "replay_failed",
                "predecessor_malformed",
                "predecessor_replay_failed",
                "replay_unavailable",
                "reverted",
                "family-unsupported",
                "v4_unsupported",
                "aave_work_refused",
            ]
        );
        let unique: std::collections::BTreeSet<&str> = labels.iter().copied().collect();
        assert_eq!(unique.len(), labels.len(), "duplicate label: {labels:?}");
    }

    #[test]
    fn equivalent_backrun_facets_map_common_knobs_identically() {
        let mut cfg = BotConfig::default();
        cfg.strategy.mevblocker_backrun.bid_mode = true;
        cfg.strategy.mevblocker_backrun.budget_wei = 42;
        cfg.strategy.mevblocker_backrun.max_bundle_wei = 99;
        cfg.strategy.mevblocker_backrun.bribe_bips = 9_500;
        cfg.strategy.mevblocker_backrun.priority_fee_gwei = 7;
        cfg.strategy.mevblocker_backrun.bundle_gas_est = 333_000;
        cfg.strategy.mevblocker_backrun.gas_floor_wei = 123;
        cfg.strategy.mevblocker_backrun.verify_ticks = degenbot_config::VerifyTicks::Strict;
        cfg.strategy.mevblocker_backrun.dry_run = true;
        cfg.strategy.mevblocker_backrun.key_file = Some(PathBuf::from("/tmp/shared.key"));
        cfg.strategy.mevblocker_backrun.executor =
            "0x00000000000000000000000000000000000000aa".to_string();
        cfg.strategy.mevblocker_backrun.operator =
            "0x00000000000000000000000000000000000000bb".to_string();
        cfg.strategy.mevblocker_backrun.sim_url = Some("http://sim.local".to_string());
        cfg.strategy.mevblocker_backrun.rank_evidence = true;
        cfg.strategy.mevblocker_backrun.connectors = 5;
        cfg.strategy.mevblocker_backrun.cycle_max_hops = 6;
        cfg.strategy.mevblocker_backrun.fixture_head = Some(123);
        cfg.strategy.mevblocker_backrun.stop_file = PathBuf::from("/tmp/stop");

        cfg.strategy.txpool_backrun.bid_mode = cfg.strategy.mevblocker_backrun.bid_mode;
        cfg.strategy.txpool_backrun.budget_wei = cfg.strategy.mevblocker_backrun.budget_wei;
        cfg.strategy.txpool_backrun.max_bundle_wei = cfg.strategy.mevblocker_backrun.max_bundle_wei;
        cfg.strategy.txpool_backrun.bribe_bips = cfg.strategy.mevblocker_backrun.bribe_bips;
        cfg.strategy.txpool_backrun.priority_fee_gwei =
            cfg.strategy.mevblocker_backrun.priority_fee_gwei;
        cfg.strategy.txpool_backrun.bundle_gas_est = cfg.strategy.mevblocker_backrun.bundle_gas_est;
        cfg.strategy.txpool_backrun.gas_floor_wei = cfg.strategy.mevblocker_backrun.gas_floor_wei;
        cfg.strategy.txpool_backrun.verify_ticks = cfg.strategy.mevblocker_backrun.verify_ticks;
        cfg.strategy.txpool_backrun.dry_run = cfg.strategy.mevblocker_backrun.dry_run;
        cfg.strategy.txpool_backrun.key_file = cfg.strategy.mevblocker_backrun.key_file.clone();
        cfg.strategy.txpool_backrun.executor = cfg.strategy.mevblocker_backrun.executor.clone();
        cfg.strategy.txpool_backrun.operator = cfg.strategy.mevblocker_backrun.operator.clone();
        cfg.strategy.txpool_backrun.sim_url = cfg.strategy.mevblocker_backrun.sim_url.clone();
        cfg.strategy.txpool_backrun.rank_evidence = cfg.strategy.mevblocker_backrun.rank_evidence;
        cfg.strategy.txpool_backrun.connectors = cfg.strategy.mevblocker_backrun.connectors;
        cfg.strategy.txpool_backrun.cycle_max_hops = cfg.strategy.mevblocker_backrun.cycle_max_hops;
        cfg.strategy.txpool_backrun.fixture_head = cfg.strategy.mevblocker_backrun.fixture_head;
        cfg.strategy.txpool_backrun.stop_file = cfg.strategy.mevblocker_backrun.stop_file.clone();

        let rpc_url = "http://node.local".to_string();
        let mevblocker = MevblockerBackrun::from_config(&cfg, rpc_url.clone()).into_config();
        let peer = TxpoolBackrun::from_config(&cfg, rpc_url).into_config();

        assert_eq!(mevblocker.bid_mode, peer.bid_mode);
        assert_eq!(mevblocker.budget_wei, peer.budget_wei);
        assert_eq!(mevblocker.max_bundle_wei, peer.max_bundle_wei);
        assert_eq!(mevblocker.bribe_bips, peer.bribe_bips);
        assert_eq!(mevblocker.priority_fee_gwei, peer.priority_fee_gwei);
        assert_eq!(mevblocker.bundle_gas_est, peer.bundle_gas_est);
        assert_eq!(mevblocker.gas_floor_wei, peer.gas_floor_wei);
        assert_eq!(mevblocker.verify_ticks, peer.verify_ticks);
        assert_eq!(mevblocker.dry_run, peer.dry_run);
        assert_eq!(mevblocker.key_file, peer.key_file);
        assert_eq!(mevblocker.executor, peer.executor);
        assert_eq!(mevblocker.operator, peer.operator);
        assert_eq!(mevblocker.sim_url, peer.sim_url);
        assert_eq!(mevblocker.rank_evidence, peer.rank_evidence);
        assert_eq!(mevblocker.connectors, peer.connectors);
        assert_eq!(mevblocker.cycle_max_hops, peer.cycle_max_hops);
        assert_eq!(mevblocker.fixture_head, peer.fixture_head);
        assert_eq!(mevblocker.stop_file, peer.stop_file);
    }

    #[test]
    #[expect(
        clippy::expect_used,
        reason = "test fixtures fail loudly on an unconstructible prerequisite"
    )]
    fn mevblocker_facet_maps_every_knob_and_binds_the_private_slot() {
        use std::collections::BTreeMap;

        use degenbot_config::{BotConfigLoader, MapEnv};

        let raw = BTreeMap::from([
            ("DEGENBOT_STRATEGY_MEVBLOCKER_BACKRUN_ACTIVE", "1"),
            ("DEGENBOT_STRATEGY_MEVBLOCKER_BACKRUN_BID_MODE", "1"),
            ("DEGENBOT_STRATEGY_MEVBLOCKER_BACKRUN_BUDGET_WEI", "42"),
            ("DEGENBOT_STRATEGY_MEVBLOCKER_BACKRUN_MAX_BUNDLE_WEI", "99"),
            ("DEGENBOT_STRATEGY_MEVBLOCKER_BACKRUN_BRIBE_BIPS", "9500"),
            (
                "DEGENBOT_STRATEGY_MEVBLOCKER_BACKRUN_PRIORITY_FEE_GWEI",
                "7",
            ),
            (
                "DEGENBOT_STRATEGY_MEVBLOCKER_BACKRUN_BUNDLE_GAS_EST",
                "333000",
            ),
            ("DEGENBOT_STRATEGY_MEVBLOCKER_BACKRUN_DRY_RUN", "1"),
            (
                "DEGENBOT_STRATEGY_MEVBLOCKER_BACKRUN_KEY_FILE",
                "/tmp/k.key",
            ),
            (
                "DEGENBOT_STRATEGY_MEVBLOCKER_BACKRUN_EXECUTOR",
                "0x00000000000000000000000000000000000000aa",
            ),
            (
                "DEGENBOT_STRATEGY_MEVBLOCKER_BACKRUN_OPERATOR",
                "0x00000000000000000000000000000000000000bb",
            ),
            (
                "DEGENBOT_STRATEGY_MEVBLOCKER_BACKRUN_SIM_URL",
                "http://sim.local:8545",
            ),
            (
                "DEGENBOT_STRATEGY_MEVBLOCKER_BACKRUN_ENDPOINTS",
                "wss://stream.local",
            ),
            (
                "DEGENBOT_STRATEGY_MEVBLOCKER_BACKRUN_MEVBLOCKER_URL",
                "http://private.local:8545",
            ),
            ("DEGENBOT_STRATEGY_MEVBLOCKER_BACKRUN_RANK_EVIDENCE", "1"),
            ("DEGENBOT_STRATEGY_MEVBLOCKER_BACKRUN_CONNECTORS", "5"),
            ("DEGENBOT_STRATEGY_MEVBLOCKER_BACKRUN_CYCLE_MAX_HOPS", "5"),
            (
                "DEGENBOT_STRATEGY_MEVBLOCKER_BACKRUN_FIXTURE_HEAD",
                "26001272",
            ),
            (
                "DEGENBOT_STRATEGY_MEVBLOCKER_BACKRUN_STOP_FILE",
                "/tmp/stop",
            ),
            ("DEGENBOT_DRY_RUN_JSONL", "/tmp/f.jsonl"),
        ])
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        let loaded = BotConfigLoader::new()
            .with_env(Box::new(MapEnv::new(raw)))
            .load()
            .expect("typed load");
        let c = MevblockerBackrun::from_config(&loaded.config, "http://node.local".to_string())
            .into_config();
        assert_eq!(c.rpc_url, "http://node.local");
        assert!(c.bid_mode);
        assert_eq!(c.budget_wei, U256::from(42));
        assert_eq!(c.max_bundle_wei, U256::from(99));
        assert_eq!(c.bribe_bips, 9_500);
        assert_eq!(c.priority_fee_gwei, 7);
        assert_eq!(c.bundle_gas_est, 333_000);
        assert!(c.dry_run);
        assert_eq!(c.key_file, Some(PathBuf::from("/tmp/k.key")));
        assert_eq!(c.executor, "0x00000000000000000000000000000000000000aa");
        assert_eq!(c.operator, "0x00000000000000000000000000000000000000bb");
        assert_eq!(c.sim_url.as_deref(), Some("http://sim.local:8545"));
        assert_eq!(
            c.feed_url, "wss://stream.local",
            "the pending-tx feed is the endpoint the submission slot binds"
        );
        assert_eq!(
            c.submission,
            SubmissionSlot::Mevblocker {
                bundle_url: String::from("wss://stream.local"),
                private_url: Some(String::from("http://private.local:8545")),
            }
        );
        assert!(c.submission.names_private_endpoint());
        assert!(c.rank_evidence);
        assert_eq!(c.connectors, 5);
        assert_eq!(c.cycle_max_hops, 5);
        assert_eq!(c.fixture_head, Some(26_001_272));
        assert_eq!(c.stop_file, PathBuf::from("/tmp/stop"));
        assert_eq!(c.dry_run_jsonl, Some(PathBuf::from("/tmp/f.jsonl")));
    }

    #[test]
    #[expect(clippy::expect_used, reason = "test fixtures fail loudly")]
    fn peer_facet_maps_every_knob_and_binds_the_public_slot() {
        use std::collections::BTreeMap;

        use degenbot_config::{BotConfigLoader, MapEnv};

        let raw = BTreeMap::from([
            ("DEGENBOT_STRATEGY_TXPOOL_BACKRUN_ACTIVE", "1"),
            ("DEGENBOT_STRATEGY_TXPOOL_BACKRUN_BID_MODE", "1"),
            ("DEGENBOT_STRATEGY_TXPOOL_BACKRUN_BUDGET_WEI", "42"),
            ("DEGENBOT_STRATEGY_TXPOOL_BACKRUN_MAX_BUNDLE_WEI", "99"),
            ("DEGENBOT_STRATEGY_TXPOOL_BACKRUN_BRIBE_BIPS", "9500"),
            ("DEGENBOT_STRATEGY_TXPOOL_BACKRUN_PRIORITY_FEE_GWEI", "7"),
            ("DEGENBOT_STRATEGY_TXPOOL_BACKRUN_BUNDLE_GAS_EST", "333000"),
            ("DEGENBOT_STRATEGY_TXPOOL_BACKRUN_DRY_RUN", "1"),
            ("DEGENBOT_STRATEGY_TXPOOL_BACKRUN_KEY_FILE", "/tmp/k.key"),
            (
                "DEGENBOT_STRATEGY_TXPOOL_BACKRUN_ENDPOINTS",
                "https://relay.one,https://relay.two",
            ),
            ("DEGENBOT_STRATEGY_TXPOOL_BACKRUN_CONNECTORS", "5"),
            ("DEGENBOT_STRATEGY_TXPOOL_BACKRUN_CYCLE_MAX_HOPS", "5"),
            ("DEGENBOT_STRATEGY_TXPOOL_BACKRUN_STOP_FILE", "/tmp/stop"),
        ])
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        let loaded = BotConfigLoader::new()
            .with_env(Box::new(MapEnv::new(raw)))
            .load()
            .expect("typed load");
        let c = TxpoolBackrun::from_config(&loaded.config, "http://node.local".to_string())
            .into_config();
        assert_eq!(
            c.submission,
            SubmissionSlot::BuilderRelay {
                relays: vec![
                    String::from("https://relay.one"),
                    String::from("https://relay.two"),
                ],
            }
        );
        assert_eq!(c.cycle_max_hops, 5);
        assert!(!c.submission.names_private_endpoint());
        assert!(
            c.submission.raw_relay_urls().is_empty(),
            "the builder-relay slot names no raw fan-out"
        );
    }
}
