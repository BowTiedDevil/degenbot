//! `BlockPump` — `Bot`'s WS transport + drain loop (ADR-006 D4), now the
//! thin driver of the unified stage machine.
//!
//! Holds `Arc<Bot>` + the two ADR-046 engine seams (`Arc<dyn StageHandlers>`
//! stage hooks, `Arc<dyn PumpControl>` driver pokes). Per WS
//! log, the pump calls `bot.dispatch_log(log)` (decode → apply to `BotState`
//! → `EpochDelta` byproduct; the retired `EngineSubscriber` classification is
//! GONE — touched-pool tracking is the ledger's job). At the
//! machine's decision points the pump drives the engine's stage hooks
//! directly (`on_resolve` → `on_solve`, `on_publish` at the Published edge,
//! `on_finalize` at the tombstone) — the drain FIFO/dispatch-owner
//! indirection (`DispatchOwner`/`DrainWork`) is deleted: work executes
//! INLINE in this driver, so the drainer liveness machinery
//! (`DrainerHealth`/`StallWatch`) has no separate task left to police; a
//! wedged driver IS a header-staleness stall the machine's watchdogs abort
//! on (`StageMachine::watchdog_phase`).
//!
//! The stale-epoch drop the FIFO needed (I3: pre-rewind items must
//! not consume `epoch.block()`) survives as the driver-side
//! `reorg_flying_stale` check at each work site — same WARN + metric,
//! no queue to check.
//!
//! `apply_log` routes ALL log application through `Bot::dispatch_log`.
//!
//! The WS transport moved OUT of this module into the
//! pyo3-free `degenbot-ingestion` crate: the dual `newHeads` + `logs`
//! subscriptions, the one-stream handshake, Rust-side topic filtering
//! ([`degenbot_ingestion::RELEVANT_TOPICS`]), gap-backfill `eth_getLogs`
//! fetching, and the header/logs watchdog windows all live there now. This
//! driver consumes the crate's `IngestEvent` stream (header + `PoolEvent`
//! emission) and owns ONLY the runtime half: the `StageMachine` + stage
//! driving + log application + debounce. The `PyO3` layer is just another sink
//! at the Published edge.
//!
//! # Lifecycle
//!
//! [`BlockPump::subscribe`] answers a [`SubscribeState`]: the first *complete*
//! block W (header and log) plus the live stream. Holding that token is what
//! admits the hand-over, so the sequence is a type fact rather than a
//! convention.
//!
//! Nothing is buffered during subscribe. The gap backfill is the sole authority
//! for blocks S+1..W inclusive — the pump drops any WS log at or below W,
//! because the boundary backfill already applied W's logs — and the live loop is
//! sole authority from W+1 onward.
//!
//! [`BlockPump::start_from_snapshot`] owns that hand-over: it closes the
//! snapshot→WS gap from the engine's snapshot seed S (the backfill-start
//! boundary the shared state owns) and then drives the live loop, which applies
//! logs eagerly and solves + sends on block boundaries / debounce.
//! `EngineDriver::run` owns the same hand-over on the session path.

use degenbot_core::{op_error, op_info, op_warn};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

// The pump feeds the cgroup throttle sample straight through the Executor
// seam (block_pump never reaches into the engine's internal solve-executor
// module).
use crate::bot_core::stage_machine::QuiesceParams;
use crate::bot_core::{CompletenessDecision, StageDecision, StageMachine};
use degenbot_substrate::stance;

use alloy::primitives::B256;
use alloy::rpc::types::Log;
// The event/fetch surface of the ingestion crate. `PoolEvent` +
// `build_backfill_filter` are imported by the test module below.
use degenbot_eventhub::{Head, HeadMetadata, HeadSender};
use degenbot_ingestion::{
    IngestEvent as WsEvent, Watchdog, WsIngestor, BACKFILL_TIMEOUT_SECS,
    DEFAULT_BACKFILL_CHUNK_SIZE, RELEVANT_TOPICS,
};
use degenbot_workers::posture::ThrottleSample;
use futures_util::{stream, StreamExt};
use tracing::Instrument;

use crate::arb_engine::{SessionEndFacts, SessionEndPublisher};

use crate::bot_core::LogDecision;
use crate::bot_core::{
    stage_handlers::{Finalize, GateOutcome, Publish, Resolve, Solve},
    Bot, PumpControl, StageHandlers,
};
use degenbot_substrate::{BlockMetadata, Epoch};
// (the topic-import list, the backfill/idle + handshake constants, and the
// header/log watchdog windows all live in degenbot-ingestion now.)

// the debounce / early-slice defaults moved into the typed schema
// (pump.pump_debounce_ms = 50, pump.early_slice_ms = 25; the loader validates
// debounce > 0). The fail-open parse helpers disappeared with them.

/// Microseconds -> seconds with a 32-bit guard (the cast lint is the point —
/// overflow callers get a saturated bucket, never a precision-lost value).
fn us_to_secs(us: u64) -> f64 {
    f64::from(u32::try_from(us).unwrap_or(u32::MAX)) / 1_000_000.0
}

/// Wall-clock anchor for the header throttle-sample
/// cadence — the pump owns the sample interval. The FSM needs each
/// sample's poll interval (elapsed), and the pump poller samples on
/// header cadence, so the delta accounting lives here with the sampler.
static LAST_HEADER_SAMPLE_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Feed ONE per-header cgroup throttle sample to the ONE process-level
/// fleet posture owner (the Executor seam's
/// `observe_throttle` channel is dissolved; the pump feeds
/// `degenbot_workers::posture::process_owner()` directly and every fleet host
/// consults that same owner). The pump owns the header sample cadence:
/// `elapsed_usec` is the time since the previous sample (0 for the first
/// sample, the `last_ms == 0` sentinel). Always fed.
fn feed_executor_throttle_sample(now_ms: u64, events: u64, throttled_usec: u64) {
    let last_ms = LAST_HEADER_SAMPLE_MS.swap(now_ms, Ordering::Relaxed);
    let elapsed_usec = if last_ms == 0 {
        0
    } else {
        now_ms.saturating_sub(last_ms).saturating_mul(1_000)
    };
    // Feeder-site contract: the wrapper feeds the owner AND wakes
    // the fleet hosts on a real (non-`Held`) transition — never a raw
    // `observe_throttle` call.
    crate::arb_engine::feed_throttle(
        now_ms,
        ThrottleSample {
            events,
            throttled_usec,
            elapsed_usec,
        },
    );
}

/// Wall-clock milliseconds since the Unix epoch. The epoch-race anchor
/// clock: header accept (`header_ms`) and Published dispatch
/// (`drive_publish`) are both stamped here so the race can be diffed in a
/// method that does not own the run loop's `tick_epoch` local.
fn wall_ms() -> u64 {
    degenbot_core::time::unix_ms()
}

/// Milliseconds -> seconds with a 32-bit guard (the `event_dispatch`
/// `ms_to_secs` helper, kept for the header→publish epoch-race histogram
/// the dissolved `DispatchOwner` header→solved stamp became).
fn ms_to_secs(ms: u64) -> f64 {
    f64::from(u32::try_from(ms).unwrap_or(u32::MAX)) / 1_000.0
}

/// Per-header pre-solve gap marks, tracked by the pump loop (the
/// `pregap` local): marks the header accept, the first relevant log,
/// and the last relevant log; the settle point compares the settle
/// decision time against `last_log` to decompose the block-to-solve gap.
struct PreSolveGapTrack {
    header_at: std::time::Instant,
    first_log: Option<std::time::Instant>,
    last_log: Option<std::time::Instant>,
    logs: u64,
}

/// Header-receipt anchors by block, for the header→solved leg.
///
/// The drained-settle solve resolves to the LOG-DRIVEN open block, which can
/// trail the newest accepted header when a window straddles the next header
/// (`SolveAnchor`'s rule). Keying the anchor by block keeps the leg measuring
/// that block's own header receipt; the newest-header instant would attribute
/// a straddling window's solve to a header it never waited on.
struct HeaderReceipts {
    entries: Vec<(u64, std::time::Instant)>,
}

impl HeaderReceipts {
    /// How many headers a window can straddle. A resolution prunes everything
    /// below its block, so only a stalled drain (never resolving) can reach it.
    const CAPACITY: usize = 8;

    fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    /// Record a header's receipt instant; the newest entry for a block wins.
    fn record(&mut self, block: u64, at: std::time::Instant) {
        self.entries.retain(|(n, _)| *n != block);
        self.entries.push((block, at));
        if self.entries.len() > Self::CAPACITY {
            self.entries.remove(0);
        }
    }

    /// The receipt instant for `block`'s header, pruning the entries below it.
    /// `None` when no live header for `block` was seen on this pump (a
    /// state-head-floored anchor, a rewind, or a backfill): the leg has no
    /// anchor then, and the sample is skipped rather than misattributed. The
    /// equal-block entry survives so a window's early slice and its tail solve
    /// both measure against the same header.
    fn resolve(&mut self, block: u64) -> Option<std::time::Instant> {
        let resolved = self
            .entries
            .iter()
            .find(|(n, _)| *n == block)
            .map(|(_, at)| *at);
        self.entries.retain(|(n, _)| *n >= block);
        resolved
    }
}

/// The unified pump that drives `Bot`'s drain sink.
///
/// [`Self::subscribe`] opens the WS connections and observes until the first
/// complete block (header + log for the same block); [`Self::start_from_snapshot`]
/// consumes the [`SubscribeState`] it answers and begins normal processing on
/// block boundaries.
pub struct BlockPump {
    /// The per-chain orchestrator — owns `BotState` + the `LogDispatcher`. Per
    /// WS log, the pump calls `bot.dispatch_log(log)` (forward) or
    /// `reorg_coordinator.dispatch_reorg_log(log)` (`removed: true`); ADR-006 D4.
    bot: Arc<Bot>,
    /// The engine's stage surface (the ONE seam — the dissolved
    /// `SolveCoordinator`/`DrainSink` fan-out collapsed onto the arb
    /// engine's `StageHandlers` implementation; no `drain_lock`, no FIFO).
    engine: Arc<dyn StageHandlers>,
    /// ADR-046: the driver-facing control seam — the seven pokes split off
    /// `StageHandlers` so that trait carries only the eight pure stage
    /// hooks. Injected beside `engine` at construction.
    control: Arc<dyn PumpControl>,
    /// The per-event reorg coordinator. Owned by the pump (not
    /// routed through the engine seam — reorg is a `Bot` concern, parallel
    /// to `dispatch_log`).
    reorg_coordinator: Arc<crate::bot_core::reorg_coordinator::ReorgCoordinator>,
    /// The WS transport handle — subscriptions + handshake +
    /// gap-backfill fetching live in `degenbot-ingestion`; this driver only
    /// consumes the emitted `IngestEvent` stream and calls the fetch API.
    ingestor: WsIngestor,

    /// The session hub's ONE head source, which this pump OWNS: every accepted
    /// header is published here, so the hosted head edge, every strategy's head
    /// subscription, and the per-head reconciliation all read the one
    /// subscription this pump already holds — never a second `newHeads` watch
    /// or polled head read. `None` when the session hub's head source belongs to
    /// another transport (or the pump has no session hub at all): the pump
    /// publishes nothing then, and the owner of that source publishes.
    head_source: Option<HeadSender>,
    /// Shutdown flag — set by `stop()` or by a too-deep reorg (graceful exit)
    shutdown: Arc<AtomicBool>,
    /// Max age of a held stage-span interval before the pump
    /// force-closes it (with a stall warning) — the G3 stall lesson, see
    /// `STAGE_MAX_AGE_SECS` / `stage_telemetry`. Default 5s; the tick
    /// granularity is the 500ms timed-exit interval. Tests may set the field
    /// directly (`pump_for_test` construction + assignment) - no env race.
    stage_max_age: Duration,
    /// The watchdog windows + silence-alarm accounting (owned by
    /// `degenbot-ingestion::Watchdog`). The tokio intervals stay in the
    /// driver's select (the FSM decides, the driver executes — ADR-008).
    watchdog: Watchdog,
    /// Test-only count of header-staleness watchdog ticks — the interval
    /// FIRING, before the FSM's `on_tick` decision. A "watchdog must NOT fire
    /// while headers are fresh" test reads it (via
    /// `watchdog_tick_count_for_test`) to prove a tick actually landed inside
    /// its scenario; without that, the negative assertion could hold simply
    /// because no tick ever ran. Absent from production builds.
    #[cfg(any(test, feature = "test-fixtures"))]
    watchdog_ticks: std::sync::atomic::AtomicU64,
    /// Wall-clock ms of the last accepted header — the anchor the driver
    /// measures `header_to_publish` (the ADR-041 epoch race) against
    /// (the header→solved anchor; single-writer: the pump task).
    header_ms: std::sync::atomic::AtomicU64,
    /// Whether the per-block WS-delivery completeness cross-check runs
    /// (`assert_ws_block_complete` — consults [`WsDropReaction`], the loud stop
    /// by default, on any relevant-topic log that `eth_getLogs` has but the
    /// live websocket dropped). Conservative default
    /// ON (`DEGENBOT_WS_COMPLETENESS`, via `bot_env_flag_default_on`): set
    /// `=0` to disable. Held as a field (not a global env read) so tests
    /// deterministically opt out per-pump. When OFF the
    /// `ws_delivered` index-tracking map is not populated
    /// (no work on the hot loop).
    ws_completeness_enabled: bool,
    /// The reaction taken to an authoritative WS log drop: [`LoudStopPolicy`]
    /// in production, a recording double under test. A per-pump field (not an
    /// ambient read) so the reaction is chosen at construction.
    ws_drop_reaction: Arc<dyn WsDropReaction>,
    /// Early-slice window (ms) for the drained-settle gate: when
    /// nonzero and unsolved dirt has been observed this long in the current
    /// block window, the gate dispatches ONE bounded early Drain mid-burst
    /// instead of waiting for burst quiesce — the designed replacement for
    /// the retired finalize steal. `0` disables the slice (exact
    /// gate behavior). One slice per block window (reset at each
    /// accepted header and at each settle dispatch) keeps the unbounded
    /// per-gap serial solves from returning.
    early_slice_ms: u64,
    /// the quiesce-estimator parameters the FSM's adaptive
    /// trailing window arms from (a snapshot of the `pump.quiesce_*`
    /// schema keys; `fixed` + `pump_debounce_ms` is today's behavior).
    /// Held on the pump (not read from the ambient stance inside the loop)
    /// so tests stay immune to the global environment — the same per-pump
    /// pattern `early_slice_ms` established. The FSM's fixed-mode window
    /// now carries the live debounce value (`fixed_ms`; the retired
    /// `debounce_ms` field was its last read side).
    quiesce_params: QuiesceParams,
    /// How long a live loop may go without an ARRIVAL before the independent
    /// liveness clock reports it stalled (see [`liveness`]). Held as a field
    /// (not read from the ambient stance inside the loop) so tests drive the
    /// window directly.
    stall_window: Duration,
    /// The pump's independent stall channel: the one-shot
    /// `StallWatchdogTripped` the out-of-loop liveness observer publishes when
    /// the loop stops arriving, retained for every waiter
    /// ([`BlockPump::stall_facts`]). A clean loop end publishes nothing.
    stall: SessionEndPublisher,
    /// Test-only park seam, awaited at the head of every loop iteration AFTER
    /// the arrival beat and BEFORE the select: holding this gate from another
    /// task makes the loop execute nothing at all, the shape of the two
    /// production parks that cannot reach the select (a `PySubscriberAdapter`
    /// GIL re-entry inside `drive_publish`, engine-lock contention inside the
    /// stage hooks). Absent from production builds.
    #[cfg(any(test, feature = "test-fixtures"))]
    park_gate: Option<Arc<tokio::sync::Mutex<()>>>,
}

/// State held between `subscribe()` and `resume()` calls.
///
/// Contains the live WS subscriptions and the first observed block number.
/// Created by `subscribe()`, consumed by `resume()`.
pub struct SubscribeState {
    /// The first block number observed during subscribe.
    /// Python uses this as the backfill target.
    pub first_block: u64,
    /// Block timestamp from first observed block.
    #[expect(dead_code)]
    pub first_timestamp: u64,
    /// The merged stream of WS events (block headers + logs).
    /// `None` after `resume()` consumes it.
    pub combined_stream: Option<stream::BoxStream<'static, WsEvent>>,
}

mod backfill;
mod lifecycle;
mod liveness;
mod run_loop;
mod stages;

pub(crate) use liveness::LivenessPhase;
pub(crate) use stages::TombstoneScope;

/// The WS-delivery cross-check's verdict for one tombstoned block: the
/// relevant on-chain log indices the live subscription never delivered
/// (`missing` — the loud-stop case) and the delivered indices no relevant
/// on-chain log backs (`extra`).
pub(crate) struct WsDeliveryVerdict {
    pub(crate) missing: Vec<u64>,
    pub(crate) extra: Vec<u64>,
    /// How many relevant-topic log indices the live subscription delivered.
    pub(crate) delivered: usize,
    pub(crate) onchain: usize,
}

impl WsDeliveryVerdict {
    /// `true` when the subscription dropped a relevant event.
    pub(crate) fn dropped(&self) -> bool {
        !self.missing.is_empty()
    }
}

/// Cross-reference the delivered relevant-topic log indices against the
/// authoritative `eth_getLogs` set for `block`.
///
/// The on-chain side is filtered CLIENT-SIDE by exact topic0 membership:
/// `build_backfill_filter`'s server-side `topic[0]` OR-list over-matches on
/// some nodes (a block with 35 exact-topic relevant logs came back as 43), and
/// a superset would invent missing logs — false drop positives. The
/// WS-delivered side is exact, so both sides are compared exactly.
pub(crate) fn ws_delivery_verdict(
    logs: &[alloy::rpc::types::Log],
    delivered: &std::collections::HashSet<u64>,
) -> WsDeliveryVerdict {
    let onchain: std::collections::HashSet<u64> = logs
        .iter()
        .filter(|log| matches!(log.topic0(), Some(topic) if RELEVANT_TOPICS.contains(topic)))
        .filter_map(|log| log.log_index)
        .collect();
    let mut missing: Vec<u64> = onchain
        .iter()
        .filter(|index| !delivered.contains(index))
        .copied()
        .collect();
    missing.sort_unstable();
    let mut extra: Vec<u64> = delivered
        .iter()
        .filter(|index| !onchain.contains(index))
        .copied()
        .collect();
    extra.sort_unstable();
    WsDeliveryVerdict {
        missing,
        extra,
        delivered: delivered.len(),
        onchain: onchain.len(),
    }
}

/// What a [`WsDropReaction`] prescribes for an authoritative WS log drop
/// (ADR-028: the FSM decides, the executor reacts).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WsDropAction {
    /// The executor takes the loud stop: `std::process::abort()`.
    Abort,
    /// The drop is recorded; the executor returns and the tombstone completes.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "prescribed only by test doubles")
    )]
    RecordAndContinue,
}

/// The reaction to an authoritative WS log drop the live subscription never
/// delivered, consulted at the drop's single call site
/// ([`BlockPump::assert_ws_block_complete`]).
///
/// The reaction owns the diagnostics; the abort itself is the executor's
/// consequence of the [`WsDropAction::Abort`] it prescribes, so the tree keeps
/// exactly one `std::process::abort()` site.
pub(crate) trait WsDropReaction: Send + Sync + 'static {
    /// Prescribe the reaction to `block`'s drop, named by `verdict`.
    #[must_use]
    fn on_ws_drop(&self, block: u64, verdict: &WsDeliveryVerdict) -> WsDropAction;
}

/// The production reaction: emit every diagnostic, flush the span exporter
/// LAST ([`crate::telemetry::flush_before_exit`]'s contract — before any abort
/// decision), then prescribe the abort.
pub(crate) struct LoudStopPolicy;

impl WsDropReaction for LoudStopPolicy {
    fn on_ws_drop(&self, block: u64, verdict: &WsDeliveryVerdict) -> WsDropAction {
        // LOUD immediate failure: a websocket legitimately failed to deliver
        // events — the very failure mode surfaced loudly rather than masked or
        // silently corrected. A contained worker-thread panic would leave the
        // bot half-alive (silent-ish), which is itself a failure mode;
        // `std::process::abort` guarantees termination.
        op_error!(
            domain = pump,
            "LIVE WEBSOCKET LOG DROP at block {block}: {} relevant on-chain log(s) missing from WS delivery: log_index {:?}. eth_getLogs={} logs, WS delivered={} logs. The websocket/pump delivery path dropped a relevant event — ABORT. Investigate the subscription/reconnect path; do NOT silence this.",
            verdict.missing.len(),
            verdict.missing,
            verdict.onchain,
            verdict.delivered,
        );
        crate::telemetry::record_exception(
            crate::telemetry::error_kind::WS_COMPLETENESS,
            format_args!(
                "live WS log drop at block {block}: {} of {} relevant logs missing (log_index {:?})",
                verdict.missing.len(),
                verdict.onchain,
                verdict.missing
            ),
        );
        crate::telemetry::flush_before_exit();
        #[expect(clippy::print_stderr)] // invariant-failure diagnostic before the abort
        {
            eprintln!("{}", ws_drop_abort_message(block, verdict));
        }
        WsDropAction::Abort
    }
}

/// The loud stop's own stderr line.
///
/// Pure so a test can pin the wording without printing it: [`LoudStopPolicy`]
/// prints exactly this text, and the subprocess proof asserts the child's
/// stderr carries it.
pub(crate) fn ws_drop_abort_message(block: u64, verdict: &WsDeliveryVerdict) -> String {
    format!(
        "ABORT: live websocket log drop at block {block} ({} of {} relevant logs missing); eth_getLogs vs WS divergence — see the untraced log for the log_index list.",
        verdict.missing.len(),
        verdict.onchain,
    )
}

#[cfg(any(test, feature = "test-fixtures"))]
impl BlockPump {
    /// Test-only constructor with an injected `AlloyProvider` (typically a
    /// mock transport) + a `Bot`/`sink`/`reorg_coordinator`. Lets tests drive
    /// [`BlockPump::run_with_stream`] from a deterministic synthetic
    /// `WsEvent` stream without a live RPC connection. The provider is only
    /// touched on the 60s-timeout backfill path — tests that avoid timeouts
    /// and block gaps never invoke it.
    #[must_use]
    pub fn for_test(
        bot: Arc<Bot>,
        engine: Arc<dyn StageHandlers>,
        control: Arc<dyn PumpControl>,
        reorg_coordinator: Arc<crate::bot_core::reorg_coordinator::ReorgCoordinator>,
        provider: Arc<degenbot_rpc::provider::AlloyProvider>,
        shutdown: Arc<AtomicBool>,
    ) -> Self {
        // Per-pump completeness opt-out (see the field doc): the dispatcher's
        // strict decode-miss fault follows this OFF stance so the synthetic
        // tombstone logs never trip it.
        bot.dispatcher().set_strict_decode_fault(false);
        Self {
            bot,
            engine,
            control,
            reorg_coordinator,
            // The injected mock provider rides inside the ingestion
            // transport handle; tests that avoid timeouts never touch it.
            ingestor: WsIngestor::with_provider(provider),
            shutdown,
            watchdog: Watchdog::new(),
            watchdog_ticks: std::sync::atomic::AtomicU64::new(0),
            stage_max_age: Duration::from_secs(
                crate::bot_core::stage_telemetry::STAGE_MAX_AGE_SECS,
            ),
            header_ms: std::sync::atomic::AtomicU64::new(0),
            // Same per-pump opt-out for the WS-delivery completeness cross-check:
            // default-ON in production, deterministically OFF in tests so the
            // synthetic log streams (which use relevant-topic logs as pure block
            // tombstones) never trip a spurious eth_getLogs comparison/abort.
            ws_completeness_enabled: false,
            // The loud stop stays the test constructor's default: the child
            // proof that observes the literal abort depends on it. A test that
            // drives the firing path in-process installs a recording reaction
            // through `set_ws_drop_reaction_for_test`.
            ws_drop_reaction: Arc::new(LoudStopPolicy),
            // Fixed-debounce posture exactly as the historical tests pin it
            // (no ambient-env reads); adaptive-mode tests override via
            // `set_quiesce_for_test`. The fixed 50 matches the constructor's
            // debounce default.
            quiesce_params: QuiesceParams::fixed(50),
            // Production default — finite test streams end before
            // the slice deadline, so existing quiesce tests are unaffected;
            // the gap-stream tests below set the field explicitly.
            early_slice_ms: 25,
            stall_window: Duration::from_secs(liveness::PUMP_STALL_SECS),
            stall: SessionEndFacts::channel().0,
            head_source: None,
            park_gate: None,
        }
    }

    /// Opt this pump INTO the production WS-delivery completeness posture.
    ///
    /// The test constructor's OFF default exists only so synthetic tombstone
    /// log streams never trip a spurious `eth_getLogs` comparison; a test that
    /// drives the tripwire's firing path has to take the production stance, and
    /// this is the one seam for that.
    #[cfg(test)]
    pub fn set_ws_completeness_for_test(&mut self, enabled: bool) {
        self.ws_completeness_enabled = enabled;
    }

    /// Install the reaction this pump consults on an authoritative WS log drop.
    ///
    /// The test constructor keeps the production loud stop, so a test that
    /// drives the firing path in-process MUST install a recording reaction —
    /// otherwise it takes the real abort.
    #[cfg(test)]
    pub fn set_ws_drop_reaction_for_test<R: WsDropReaction>(&mut self, reaction: Arc<R>) {
        self.ws_drop_reaction = reaction;
    }

    /// Install the hub head-source publisher a session pump receives from its
    /// driver's hub: the accepted-header edge then publishes into the session's
    /// ONE head source, exactly as production does.
    #[cfg(test)]
    pub fn install_head_source_for_test(&mut self, sender: HeadSender) {
        self.head_source = Some(sender);
    }
}

impl BlockPump {
    /// The pump loop's independent stall facts: the one-shot
    /// `StallWatchdogTripped` fact its liveness clock publishes when the loop
    /// stops arriving (a park before the select), retained for every waiter.
    ///
    /// A session watcher attaches this handle to rank a stall close as the
    /// unexpected session end it is, rather than reading it as an ordinary one.
    #[must_use]
    pub fn stall_facts(&self) -> SessionEndFacts {
        self.stall.facts()
    }

    /// Publish ONE accepted header into the session hub's head source.
    ///
    /// Fired on the same accepted-header edge as the canonical-head poke, so a
    /// header the stage machine drops as duplicate or stale publishes nothing.
    /// The header's own fields ride the event: a hub reader sees the block the
    /// pump accepted, with no re-derivation and no second RPC.
    fn publish_accepted_head(
        &self,
        number: u64,
        metadata: &BlockMetadata,
        anchor: &degenbot_core::canonical_head::ChainAnchor,
    ) {
        let Some(head) = self.head_source.as_ref() else {
            return;
        };
        debug_assert_eq!(
            anchor.number(),
            number,
            "the published head's anchor is the accepted header's own identity"
        );
        head.publish(Head::new(
            *anchor,
            Some(HeadMetadata {
                timestamp: metadata.timestamp,
                base_fee_per_gas: metadata.base_fee_per_gas,
                gas_used: metadata.gas_used,
                gas_limit: metadata.gas_limit,
            }),
        ));
    }
}

#[expect(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::print_stderr
)]
#[cfg(test)]
mod tests;
