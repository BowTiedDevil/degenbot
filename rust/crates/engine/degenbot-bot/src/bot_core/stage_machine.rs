//! **The unified block stage machine** (ADR-041).
//!
//! ONE pure, I/O-free machine owns every per-block edge condition for one
//! block epoch. The six cooperating machines fold in here as sub-state; their
//! pinned tests are the behavioral contract and live in this file verbatim:
//!
//! - `BlockClock` (ADR-008) — the per-block state map, the tombstone/cursor
//!   authority, and the reorg window. Folded: the `blocks`/`cursor`/
//!   `latest_header` fields and the [`TrackingMode`] field below ARE that
//!   machine (the standalone `BlockClock` type is gone — hard cutover, Q6).
//! - `PumpFSM` (ADR-028) — the per-event decision producer. Folded: the
//!   remaining decision state below (recovery anchor, rewind generation,
//!   watchdog anchors, WS-completeness tracker, metadata map); the publish
//!   arm is not machine-level state — it belongs to the block whose logs
//!   armed it ([`PublishPhase`]).
//! - The quiesce / debounce / early-slice gates, the header-staleness +
//!   logs-silence watchdogs, the backfill trigger, the tombstone /
//!   WS-completeness verify, and the `Rewind` handling (epoch `seq` bump +
//!   staleness of pre-rewind contexts) are all machine decisions below.
//! - `DrainerHealth`'s no-progress obligation is
//!   represented here: the machine exposes
//!   [`watchdog_phase`](Self::watchdog_phase) — `Healthy` / `HeaderStale` /
//!   `LogsSilent` — the phase space the dissolved accounting's watchdogs
//!   map onto, and every stage row stays reachable via the stage cycle
//!   below. The tick's decisions and that pure phase are ONE classification
//!   of the injected clocks against the injected windows; the silence
//!   alarm's latch is the only watchdog state, so the two readers cannot
//!   drift apart.
//!
//! ## The stage cycle (ADR-041 stage table)
//!
//! Streaming -> Quiesced -> Resolved -> Solved -> Simulated -> Gated ->
//! Published -> Finalized, plus `Rewind{to_epoch}` from any stage. The
//! machine tracks which stage an epoch has reached in
//! [`stage`](Self::stage), advancing it as decisions fire:
//!
//! | stage-table row | machine event that advances it |
//! |---|---|
//! | Streaming | every log `on_log`/`on_log_applied` accepts (the only writer window) |
//! | Quiesced (`StreamingComplete`) | `take_publish` at a quiesce point / the settle classification |
//! | Published | a `StageDecision::Publish` emitted by `on_settle`/`on_stream_end` |
//! | Finalized | the tombstone finalize window |
//! | `Rewind` | the `rewind_seq` bump in `on_log`'s reorg classification |
//!
//! Watchdog `Recover`/`LogSilence`, backfill, and the verify decisions are
//! machine outputs below; the runtime stays a thin driver (ADR-028): feed
//! events + clock ticks, execute the returned decisions.
//!
//! This module holds NO provider, NO timers, NO `Instant`, and NO locks —
//! all time enters as a `now_ms` argument and all I/O is returned for the
//! driver to run. Invariants I1-I7 (ADR-041,
//! `docs/adr/ADR-041-block-epoch-pipeline.md`) bind every transition: the epoch is the only coordinate (I1), `seq`
//! bumps exactly once per rewind (I2), stale contexts fail fast (I3),
//! writers are Streaming-confined (I4), one publish per quiesce cycle (I5),
//! one rewind in flight (I6), cutoff monotone (I7).

/// The state of a single tracked block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockState {
    /// Block header seen, no logs yet.
    Observed,
    /// At least one log received for this block; more may come.
    /// `in_flight` = logs received but not yet fully applied to pool state
    /// (decremented by the pump as logs dispatch); `publish` = the block's
    /// quiesce cycle ([`PublishPhase`]). The `LogsQuiesced` predicate is true
    /// while an untaken arm meets a drained `in_flight`.
    LogsArriving {
        in_flight: u32,
        publish: PublishPhase,
    },
    /// Tombstone — N proven closed by the first `removed: false` log for N+1.
    LogsApplied,
    /// Verify sealed. The only state that satisfies `cursor()`.
    Drained,
    /// A `removed: true` log arrived after the block was tombstoned → reorg.
    Tainted,
}

/// How the machine is tracking the chain head — the ONE authority for the two
/// chain-tracking phases (ADR-008 D3's reorg window and ordinary forward log
/// arrival).
///
/// The phases are exclusive by construction, so no read can observe "in a reorg
/// and still tracking forward": the entry moves the machine into
/// [`TrackingMode::Reorg`], the close moves it back to
/// [`TrackingMode::Forward`] at the new head, and a continued chunk stays put.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrackingMode {
    /// Forward tracking. `open` is the LOG-driven block whose forward logs are
    /// currently arriving — the next tombstone target — and stays `None` until
    /// the first log of the session. A forward log above the open block
    /// tombstones it (D1); headers never touch this.
    Forward { open: Option<u64> },
    /// An open removed-log window (a contiguous unwound chunk). `entry` is the
    /// first removed log's block: the episode's rewind boundary (its one
    /// generation bump and the per-block bookkeeping prune) and the driver's
    /// rollback-depth coordinate.
    ///
    /// `suspended_open` is the forward open block the window interrupted. It is
    /// retained, not discarded: the reads that NAME a block keep the pre-fork
    /// coordinate through the episode (the drain anchor, the header liveness
    /// probe's `sealed`), while PUBLICATION is voided by the mode itself —
    /// [`StageMachine::publish_phase`] answers `Idle` for every block while a
    /// window is open, because state on both sides of the fork is being unwound.
    Reorg {
        entry: u64,
        suspended_open: Option<u64>,
    },
}

impl TrackingMode {
    /// Whether the removed-log window is open.
    #[must_use]
    pub const fn is_reorg(self) -> bool {
        matches!(self, Self::Reorg { .. })
    }
}

/// What a quiesce point did with the open block's publish cycle. Reported to
/// the caller because the two quiesce points diverge on the inactivity
/// fallback and on the stage row, not on the publication decision itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum QuiescePoint {
    /// No untaken arm: the settle point was an inactivity window, not a
    /// publication.
    Unarmed,
    /// The arm was taken, but the block was still dispatching a log, so the
    /// cycle spent its arm without a `Publish`.
    Spent,
    /// The arm was taken and the cycle's single `Publish` was emitted for this
    /// block.
    Published(u64),
}

/// The publication phase of one block's quiesce cycle (I5: exactly one
/// `Publish` per cycle).
///
/// The cycle belongs to the block, not to the machine: a block's applied log
/// arms it, one quiesce point ([`StageMachine::on_settle`] or
/// [`StageMachine::on_stream_end`]) takes it and publishes that block once,
/// and a straggler log's own apply arms a fresh cycle. Tombstoning the block
/// (`LogsApplied`) or tainting it in a rewind (`Tainted`) leaves the only
/// state that can publish, so reorg and tombstone invalidation needs no
/// separate disarm to stay in sync.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PublishPhase {
    /// No applied log awaits publication: the block is fresh, or its cycle's
    /// one `Publish` was already taken.
    Idle,
    /// An applied log armed the cycle: the next quiesce point publishes this
    /// block exactly once.
    Armed,
}

/// Decision returned by [`StageMachine::observe_header`] telling the pump what
/// to do with a `newHeads` event. A header alone NEVER advances the cursor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HeaderDecision {
    /// First observation of block N — open `Observed(N)`. The pump records
    /// metadata for this block from the header.
    OpenNew(u64),
    /// Duplicate/stale header (≤ the latest observed block) — ignore.
    Stale,
    /// A header for N+1 arrived while N is still pre-tombstone. This is a
    /// **liveness-probe signal**, NOT a cursor advance (ADR-008 D1). The pump
    /// may start a dead-logs-sub timer; the cursor holds until a real log
    /// tombstones N.
    PendingSuccessor { sealed: u64, pending: u64 },
}

/// Decision returned by [`StageMachine::on_log`] telling the pump how to
/// route a WS log event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogDecision {
    /// A normal forward log for the current/arriving block — dispatch it.
    DispatchForward,
    /// The first `removed: false` log for block N+1 — tombstone block N.
    /// The pump should finalize N (it is now `LogsApplied`).
    TombstonePrevious(u64),
    /// A `removed: true` log on a tombstoned block — enter the reorg path.
    /// The pump restores the target pool via `ReorgCoordinator`.
    EnterReorg(u64),
    /// A `removed: true` log while already in the reorg path — keep
    /// restoring; window closes on the first `removed: false`.
    ContinueReorg,
    /// The first `removed: false` event after entering the reorg path —
    /// the window closed. Its block is the new head; the pump resumes
    /// forward tracking monotonically from there.
    CloseReorg { new_head: u64 },
    /// A `removed: false` forward log for a block that is ALREADY
    /// tombstoned (delivery jitter carried it past its quiesce/tombstone
    /// edge) while NOT in the reorg path — the benign LATE-ADMIT class
    /// (the no-landmine ruling). The pump drops it UN-applied, counts it
    /// (`degenbot.late_log.admitted` + the deduped `late_log` failure-policy
    /// bucket), and KEEPS RUNNING: post-tombstone lateness is counted
    /// delivery noise, never a structural fault. The FSM mutates nothing
    /// here (I4: writers stay Streaming-confined; I7: the cutoff never
    /// regresses) — the tombstone already proved the block fully delivered,
    /// and an out-of-order survivor cannot rewind or re-open it.
    LateForward(u64),
}

use std::collections::{HashMap, HashSet};

use crate::bot_core::RELEVANT_TOPICS;
use alloy::primitives::B256;
use degenbot_core::canonical_head::ChainAnchor;
use degenbot_substrate::{BlockContext, BlockMetadata, Epoch};

use super::stage_handlers::Stage;

/// One consequence the pump's decision machine can emit. The driver maps each
/// variant onto its executor (the dispatch owner, the sink, the provider, the
/// reorg coordinator, or the process itself).
#[derive(Debug)]
pub enum StageDecision {
    /// Eager solve of every dirty path (top-of-loop). The driver runs
    /// the engine's Resolved→Solved hooks and the `set_last_solved_block` bookkeeping.
    Drain { block: u64, metadata: BlockMetadata },
    /// Quiesce-gated publish (ADR-008 D2) at a settle point. The driver
    /// fetches the change-set and drives the engine's Published-edge `on_publish`.
    Publish { open: u64, metadata: BlockMetadata },
    /// Tombstone finalize of a fully-delivered block. The
    /// driver drives the engine's `on_finalize` stage hook.
    Finalize { block: u64, metadata: BlockMetadata },
    /// Block-clock notification for Python's head tracker (B2). The driver
    /// feeds the engine's block-clock pipe (`notify_block`).
    Notify { block: u64, metadata: BlockMetadata },
    /// Mark a block solved on the engine. The driver runs
    /// `sink.set_last_solved_block(block)`.
    SetLastSolved { block: u64 },
    /// Head-gap or inactivity backfill over `[from, to]` via `eth_getLogs`
    /// (from == to+1 sentinel when the driver must own the range entirely).
    /// `to` is the exclusive upper bound resolved by the driver.
    Backfill { from: u64, to: Option<u64> },
    /// A graceful stop (shutdown flag or unrecoverable state). The driver
    /// returns from the loop.
    Stop,
    /// A watchdog tick concluded headers have been stale for >= the staleness
    /// window. The driver runs `handle_timeout_eager` (an
    /// authoritative `eth_getLogs` catch-up).
    Recover,
    /// A watchdog tick concluded the logs subscription is silent (headers
    /// fresh but no log arrived in the window). The driver emits one diagnostic
    /// warning per silence episode; the next log — or a header stall's recover
    /// path — starts the next episode.
    LogSilence,
}

impl StageDecision {
    /// True for variants that end the loop (the driver returns).
    #[must_use]
    pub fn stops(&self) -> bool {
        matches!(self, StageDecision::Stop)
    }
}

/// The verdict of the WS-delivery completeness rule at a tombstone
///. The FSM owns the whole accountability policy: whether
/// the live websocket is even answerable for the tombstoned block. The
/// driver only executes the `Verify` arm (fetch `eth_getLogs`, abort on any
/// on-chain relevant log the websocket missed) and ignores `BackfillOwned`.
#[derive(Debug)]
pub enum CompletenessDecision {
    /// The single-writer rule owns this block: it lies at or below the
    /// recovery anchor (`record_backfill`), so an authoritative catch-up —
    /// not the live websocket — delivered its logs. WS delivery is not
    /// accountable; any tracked set is stale residue and is consumed to
    /// bound the tracking map. Verifying here would false-abort on every
    /// post-catch-up tombstone (an empty delivered set is EXPECTED, not a
    /// drop).
    BackfillOwned,
    /// A live-WS-owned complete block: the driver cross-checks the tracked
    /// delivered set against `eth_getLogs` and aborts on a real drop.
    Verify {
        block: u64,
        delivered_log_indices: HashSet<u64>,
    },
}

/// The pure, stateful decision machine for the block pump. Owns every rule
/// about which effect happens when; all time is injected (`now_ms`), all I/O
/// is returned as [`StageDecision`] / handled by the driver.
///
/// The three bools are the folded machines' irreducible flag sub-state
/// (first header, silence alarm, reorg window); encoding them into a bitmask
/// would only obscure the stage-table reading. The publish arm is deliberately
/// NOT one of them — it is per block ([`PublishPhase`]), so it cannot outlive
/// or contradict the block state that owns it.
pub struct StageMachine {
    /// The last block the pump's cursor has reached.
    current_block: u64,
    /// Metadata of `current_block` (held from its header).
    current_metadata: BlockMetadata,
    /// Whether we're before the first header after a resume/backfill.
    first_header: bool,
    /// the highest block an authoritative catch-up has owned, with
    /// the rewind generation the ownership was established in (the
    /// recovery anchor is an `Epoch`, not a bare block).
    recovery_anchor: Epoch,
    /// The rewind generation — bumped once per reorg episode (the stage
    /// machine's future `Rewind` event). Epochs minted before the
    /// bump are stale and fail fast via `Epoch::ensure_current`.
    rewind_seq: u64,
    /// Per-block metadata snapshots (deferred tombstone finalize).
    block_metadata: HashMap<u64, BlockMetadata>,
    /// Per-block exact anchors, held from the accepted header. A context minted
    /// for a block names that block's own identity; a block with no recorded
    /// anchor mints no context (fail-loud: a downstream work item is never
    /// handed a height-only coordinate, ADR-105 D1).
    block_anchors: HashMap<u64, ChainAnchor>,
    /// WS-delivery completeness tracker (relevant log indices per block).
    ws_delivered: HashMap<u64, HashSet<u64>>,
    /// [DIAG] + watchdog time anchors, injected as wall-clock ms by the driver.
    last_header_at_ms: u64,
    last_log_at_ms: u64,
    /// The logs-silence alarm's latch: set when the episode's single warning
    /// fired, cleared when a log resumes the subscription or a header stall
    /// hands the tick to the recover path (either one starts a fresh episode).
    /// The watchdog's ONLY state — the phase is derived, never stored.
    log_silence_alarm_latched: bool,
    // --- folded BlockClock sub-state (ADR-008; the six-machine fold) ---
    /// Per-block state. Append-only: a block's entry is never removed (so
    /// reorgs can rewind to `Tainted`/`Observed` without losing history).
    blocks: std::collections::HashMap<u64, BlockState>,
    /// The deepest `Drained` block — the ONLY value `cursor()` may return.
    cursor: Option<u64>,
    /// The latest HEADER observed — for stale-header detection only. A header
    /// does NOT drive the tombstone (ADR-008 D1), so this is NOT the open
    /// block; it only suppresses duplicate/stale headers.
    latest_header: Option<u64>,
    /// How the head is being tracked: forward log arrival or an open reorg
    /// window ([`TrackingMode`]). The machine's only chain-phase state.
    mode: TrackingMode,
    /// The open epoch's stage-table row (module header's stage table):
    /// `None` = Streaming; advances as the row's decisions fire; resets on a
    /// rewind (the fresh epoch restarts the cycle).
    stage_in_cycle: Option<Stage>,
    /// the adaptive trailing-quiesce estimator (pure; timings
    /// arrive as data on `observe_settle_gap`). Parameters arrive from the
    /// driver via `set_quiesce_params`; defaults mirror the historical
    /// fixed-debounce posture.
    quiesce: QuiesceEstimator,
}

impl StageMachine {
    #[must_use]
    pub fn new(current_block: u64, now_ms: u64) -> Self {
        Self {
            current_block,
            current_metadata: BlockMetadata::default(),
            first_header: true,
            recovery_anchor: Epoch::at(0),
            rewind_seq: 0,
            block_metadata: HashMap::new(),
            block_anchors: HashMap::new(),
            ws_delivered: HashMap::new(),
            last_header_at_ms: now_ms,
            last_log_at_ms: now_ms,
            log_silence_alarm_latched: false,
            blocks: HashMap::new(),
            cursor: None,
            latest_header: None,
            mode: TrackingMode::Forward { open: None },
            stage_in_cycle: None,
            quiesce: QuiesceEstimator::new(QuiesceParams::default()),
        }
    }

    /// The last block the pump's cursor has reached (read accessor).
    #[must_use]
    pub fn current_block(&self) -> u64 {
        self.current_block
    }

    /// Metadata of the current block (read accessor).
    #[must_use]
    pub fn current_metadata(&self) -> BlockMetadata {
        self.current_metadata
    }

    /// Whether the open block holds an untaken publish arm — the driver's
    /// settle-window selector: armed → the FSM's settle window, idle → the
    /// long inactivity window. There is no machine-wide arm to consult: an arm
    /// with no open block is unrepresentable.
    #[must_use]
    pub fn publish_armed(&self) -> bool {
        self.latest_observed()
            .is_some_and(|open| self.publish_phase(open) == PublishPhase::Armed)
    }

    /// The publish phase of `block`. `Idle` for any block that is not in its
    /// log window — absent, tombstoned, or reorg-tainted — because none of them
    /// owns a cycle to publish.
    ///
    /// An open reorg window answers `Idle` for EVERY block: the suspended open
    /// coordinate still names the pre-fork block, but nothing armed before the
    /// window may publish while its segment is unwound. The fresh epoch arms its
    /// own cycle on the first log applied after the window closes.
    fn publish_phase(&self, block: u64) -> PublishPhase {
        if matches!(self.mode, TrackingMode::Reorg { .. }) {
            return PublishPhase::Idle;
        }
        match self.blocks.get(&block) {
            Some(BlockState::LogsArriving { publish, .. }) => *publish,
            _ => PublishPhase::Idle,
        }
    }

    /// The FSM's CURRENT epoch: the cursor block in the current rewind
    /// generation. Contexts minted earlier — before the last
    /// reorg episode bumped the generation — fail `ensure_current`
    /// against this epoch instead of silently applying.
    #[must_use]
    pub fn current_epoch(&self) -> Epoch {
        Epoch::with_generation(self.current_block, self.rewind_seq)
    }

    /// Mint a `BlockContext` for work about `block` carrying `metadata`:
    /// THE single-answer coordinate (the FSM's rewind generation stamped
    /// onto the work's block, plus the block's exact anchor). The driver calls
    /// this at every decision point that hands work downstream, so every stage
    /// work item and every verifier anchor carries the same epoch type.
    ///
    /// The work item carries the block's exact anchor when an accepted header
    /// (or a backfill's header read) named it, and states the coordinate alone
    /// when none did — a fixture block the session never observed, or a state
    /// head ahead of every header. Absent identity never blocks the work
    /// (eligibility is unchanged); it only means the batch cannot claim a hash
    /// (ADR-105 D1).
    #[must_use]
    pub fn context_for(&self, block: u64, metadata: BlockMetadata) -> BlockContext {
        let epoch = Epoch::with_generation(block, self.rewind_seq);
        match self.block_anchor_for(block) {
            Some(anchor) => BlockContext::new(epoch, metadata, anchor),
            None => BlockContext::without_anchor(epoch, metadata),
        }
    }

    /// A reorg episode opened (the FSM's `Rewind`): the rewind generation
    /// bumps, so every context minted before this point is stale and must
    /// fail `ensure_current` rather than silently applying to the rewound
    /// chain view. No separate driver call — the bump lives
    /// inside the window's entry transition.
    fn rewind(&mut self, reorg_block: u64) {
        self.rewind_seq += 1;
        // tighten the retained per-block
        // keys to the epoch-voided window — the replaced chain segment (the
        // fork block and everything above it) keeps no pre-rewind
        // bookkeeping. Fresh WS logs + headers re-populate both maps in the
        // new generation; nothing outside the segment is touched (I2: the
        // seq bump invalidates every pre-rewind context anyway).
        self.ws_delivered.retain(|&block, _| block < reorg_block);
        self.block_metadata.retain(|&block, _| block < reorg_block);
        self.block_anchors.retain(|&block, _| block < reorg_block);
    }

    /// The snapshotted metadata for `block` (deferred tombstone finalize).
    #[must_use]
    pub fn block_metadata_for(&self, block: u64) -> Option<BlockMetadata> {
        self.block_metadata.get(&block).copied()
    }

    /// The exact anchor the accepted header for `block` stated.
    #[must_use]
    pub fn block_anchor_for(&self, block: u64) -> Option<ChainAnchor> {
        self.block_anchors.get(&block).copied()
    }

    /// Record the exact anchor of a block no accepted header named — the
    /// historical backfill's per-block header read. Only the anchor is written:
    /// the backfill's metadata and solved-bookkeeping rules are unchanged.
    pub fn record_block_anchor(&mut self, block: u64, anchor: ChainAnchor) {
        self.block_anchors.insert(block, anchor);
    }

    /// Whether a `WsEvent::Log` is relevant to any tracked pool (the driver's
    /// fast-path topic pre-filter, the lock-avoidance gate).
    #[must_use]
    pub fn is_relevant_topic(log_topics_first: Option<&B256>) -> bool {
        log_topics_first.is_some_and(|t| RELEVANT_TOPICS.contains(t))
    }

    /// The top-of-loop dirty-drain decision (only called when the driver sees
    /// dirty paths). Emits the solve anchor per ADR-008 D2.
    #[must_use]
    pub fn drain_decision(&self, state_head: u64) -> StageDecision {
        StageDecision::Drain {
            block: self.solve_anchor(state_head),
            metadata: self.current_metadata,
        }
    }

    /// The solver-release solve anchor (ADR-008 D2): the LOG-DRIVEN settled
    /// block (`clock.latest_observed()`), falling back to `current_block` when
    /// no block logs are open, resolved through the shared solve-anchor rule
    /// (`super::solve_anchor` — the head floor + future-hop rule; the rule's
    /// failure history lives in that module).
    fn solve_anchor(&self, state_head: u64) -> u64 {
        super::solve_anchor::SolveAnchor::for_head(
            self.latest_observed().unwrap_or(self.current_block),
            state_head,
        )
        .block()
    }

    /// record that an authoritative catch-up (a header-gap backfill
    /// or a `handle_timeout_eager` recovery) has OWNED the range up to the
    /// epoch of that catch-up's work. Per the single-writer rule,
    /// the live WS no longer owns any block at/below the anchor's block, so
    /// later recovered forwards there are benign duplicates (dropped) rather
    /// than re-asserted faults. The anchor is stamped in the CURRENT rewind
    /// generation and only ever extends (monotone in the block coordinate —
    /// the anchor is an `Epoch` now).
    pub fn record_backfill(&mut self, through: impl Into<Epoch>) {
        let through = through.into();
        if through.block() > self.recovery_anchor.block() {
            self.recovery_anchor = Epoch::with_generation(through.block(), self.rewind_seq);
        }
    }

    /// The recovery anchor's block coordinate (the single-writer boundary
    /// `should_drop_recovered_forward` / `completeness_decision` apply).
    #[must_use]
    pub fn recovery_anchor_block(&self) -> u64 {
        self.recovery_anchor.block()
    }

    /// Record that a relevant live `WsEvent::Log` was delivered for `block`
    /// (the WS-completeness tracker cross-checked at the tombstone).
    pub fn record_ws_delivered(&mut self, block: u64, log_index: u64) {
        self.ws_delivered
            .entry(block)
            .or_default()
            .insert(log_index);
    }

    /// The per-event transition for a relevant WS log whose `removed` flag has
    /// NOT passed the single-writer / boundary drops. THE single authority for
    /// the tracking mode: it classifies the event against the current mode and
    /// applies every consequence in the same call — the tombstone, cursor, and
    /// stage moves while tracking forward, and the window's enter / continue /
    /// close (with the episode's one generation bump, the taint, the reopen, and
    /// the header watermark) while unwinding — returning the `LogDecision` so
    /// the driver knows which I/O effects to run (apply the log, reach for the
    /// reorg coordinator, finalize a tombstoned block, or drop a late forward).
    /// Reorg paths deliberately do NOT arm a publish.
    ///
    /// Publish-cycle invalidation needs no write here: the arm lives on the
    /// block's own `LogsArriving` phase, so a tombstone (`LogsApplied`) or a
    /// rewind taint (`Tainted`) leaves the only state that can publish, and an
    /// open window voids every arm through the mode
    /// ([`Self::publish_phase`]) — there is no second flag left to disarm and
    /// drift.
    pub fn on_log(&mut self, block: u64, removed: bool) -> LogDecision {
        match self.mode {
            TrackingMode::Reorg { .. } => self.transition_reorg(block, removed),
            TrackingMode::Forward { open } if removed => self.enter_reorg(block, open),
            TrackingMode::Forward { open } => self.transition_forward(open, block),
        }
    }

    /// Enter the removed-log window at its fork block: the episode's ONE
    /// generation bump (every context minted before it is stale), the replaced
    /// segment's bookkeeping prune, the fresh epoch's stage cycle at Streaming,
    /// and the mode move. `entry` is kept for the episode's duration — a
    /// continued chunk is the same episode, whatever block its logs name — and
    /// the interrupted open block travels with it as the episode's suspended
    /// coordinate.
    fn enter_reorg(&mut self, entry: u64, suspended_open: Option<u64>) -> LogDecision {
        self.rewind(entry);
        self.stage_in_cycle = None;
        self.mode = TrackingMode::Reorg {
            entry,
            suspended_open,
        };
        LogDecision::EnterReorg(entry)
    }

    /// A log inside the open window: a further removed log is the same episode
    /// (no bump, no taint, no header move), and the first forward log closes the
    /// window at its own block. The close is ONE transition — taint, reopen,
    /// header watermark, cursor block, and the mode move together — so no read
    /// can catch a half-closed window.
    fn transition_reorg(&mut self, block: u64, removed: bool) -> LogDecision {
        if removed {
            return LogDecision::ContinueReorg;
        }
        self.taint_range_before(block);
        self.enter_logs_arriving(block);
        self.latest_header = Some(block);
        self.current_block = block;
        self.stage_in_cycle = None;
        self.mode = TrackingMode::Forward { open: Some(block) };
        LogDecision::CloseReorg { new_head: block }
    }

    /// A forward log while tracking forward: a block below the open one is
    /// counted lateness that moves nothing (I4/I5/I7), a straggler keeps the
    /// open window, and a block above it tombstones its predecessor (D1).
    fn transition_forward(&mut self, open: Option<u64>, block: u64) -> LogDecision {
        // The open block has moved past this one: a late forward on a
        // tombstoned block. BENIGN under the no-landmine ruling — the pump drops
        // and counts it (the `LateForward` late-admit class).
        if open.is_some_and(|open| block < open) {
            return LogDecision::LateForward(block);
        }

        // A straggler for the open block keeps its window; the first log of any
        // other block tombstones its predecessor — the latest non-tombstoned
        // tracked block strictly below it (the open block, or — before the first
        // log — the latest header-observed block, i.e. an empty block: ADR-008
        // covers that case).
        let predecessor = if open == Some(block) {
            None
        } else {
            self.predecessor_block(open, block)
        };
        if let Some(prev) = predecessor {
            self.tombstone(prev);
            self.advance_to_drained(prev);
            self.stage_in_cycle = Some(Stage::Finalize); // tombstone finalize window (Finalized row)
        }
        self.enter_logs_arriving(block);
        self.mode = TrackingMode::Forward { open: Some(block) };
        if block > self.current_block {
            self.current_block = block;
        }
        match predecessor {
            Some(prev) => LogDecision::TombstonePrevious(prev),
            None => LogDecision::DispatchForward,
        }
    }

    /// Mark a forward/tombstone log as applied to engine state (call AFTER the
    /// driver ran `dispatch_log`). Records the clock's received/applied edges
    /// (ADR-008); the apply itself arms the block's quiesce cycle.
    pub fn on_log_applied(&mut self, block: u64) {
        self.log_received(block);
        self.log_applied(block);
        // The applied log quiesces the open block's window: the Quiesced
        // (streaming-complete) row is now the epoch's stage (bookkeeping — the
        // cycle's arm is the block's own `PublishPhase`).
        self.stage_in_cycle = Some(Stage::StreamingComplete);
    }

    /// Mark an authoritative backfill-range complete: advance the cursor and
    /// extend the single-writer recovery anchor.
    pub fn on_backfill_range_done(&mut self, through: u64) {
        self.current_block = self.current_block.max(through);
        self.record_backfill(through);
    }

    /// The per-event decision for a `WsEvent::BlockHeader`. Returns the effects
    /// the driver must execute (notify, backfill, mark-solved).
    pub fn on_header(
        &mut self,
        number: u64,
        metadata: BlockMetadata,
        anchor: Option<ChainAnchor>,
        now_ms: u64,
    ) -> Vec<StageDecision> {
        let mut decisions = Vec::new();
        self.last_header_at_ms = now_ms;

        // Snapshot the just-finished block's metadata BEFORE overwriting
        // `current_metadata`: the batch finalizing `current_block`
        // must carry ITS metadata, not the incoming header's.
        self.current_metadata = metadata;
        if matches!(self.observe_header(number), HeaderDecision::Stale) {
            return decisions; // duplicate/stale header — no effect.
        }
        self.block_metadata.insert(number, self.current_metadata);
        // A header that named no exact identity records none: the block's
        // coordinate stays metadata-only and no work item can be minted for it.
        if let Some(anchor) = anchor {
            self.block_anchors.insert(number, anchor);
        }

        if self.first_header {
            self.first_header = false;
            if number > self.current_block {
                if number > self.current_block + 1 {
                    decisions.push(StageDecision::Backfill {
                        from: self.current_block + 1,
                        to: Some(number - 1),
                    });
                    self.record_backfill(number - 1);
                }
                self.current_block = number;
                decisions.push(StageDecision::SetLastSolved { block: number });
                decisions.push(StageDecision::Notify {
                    block: number,
                    metadata: self.current_metadata,
                });
            }
        } else if number > self.current_block {
            if number > self.current_block + 1 {
                decisions.push(StageDecision::Backfill {
                    from: self.current_block + 1,
                    to: Some(number - 1),
                });
                // this authoritative header-gap catch-up OWNS
                // `[old+1, number-1]`; a recovering WS flushing those blocks
                // must be discarded (single-writer), not re-asserted.
                self.record_backfill(number - 1);
            }
            self.current_block = number;
            decisions.push(StageDecision::Notify {
                block: number,
                metadata: self.current_metadata,
            });
        }
        decisions
    }

    /// Single-writer recovery discard. A stalled WS that
    /// recovers flushes buffered forward logs for blocks ≤ `recovery_anchor` —
    /// duplicates of state the authoritative catch-up already applied. These
    /// are DROPPED (never reaching `on_log`'s `LateForward` class).
    /// Reorg logs (`removed: true`) are NEVER dropped — they must reach the
    /// log transition to unwind the backfilled range. A forward ABOVE
    /// `recovery_anchor` that is still stale takes the same benign
    /// `LateForward` drop as any other post-tombstone survivor:
    /// lateness is never a fatal signal — only the pump's own single-writer
    /// range is a silent duplicate).
    #[must_use]
    pub fn should_drop_recovered_forward(&self, log_block: u64, removed: bool) -> bool {
        let anchor_block = self.recovery_anchor.block();
        !removed && anchor_block > 0 && log_block <= anchor_block
    }

    /// Feed a log-activity event (a `WsEvent::Log` that passed the topic
    /// pre-filter). Refreshes the logs-silence watchdog clock and clears the
    /// alarm's latch: the log resumed the subscription, so the next silence is
    /// a fresh episode and warns once.
    pub fn record_log(&mut self, now_ms: u64) {
        self.last_log_at_ms = now_ms;
        self.log_silence_alarm_latched = false;
    }

    /// Feed a header-activity event. Refreshes the header-staleness watchdog
    /// clock (the still-inline header arm updates it here; `on_header` sets it
    /// too once the arm routes through the FSM).
    pub fn record_header(&mut self, now_ms: u64) {
        self.last_header_at_ms = now_ms;
    }

    /// The ONE watchdog classification: the two injected clocks against their
    /// windows. Total over the windows (a zero window is already elapsed at the
    /// instant of its clock), inclusive at each boundary, and ordered — header
    /// staleness first, because a dead `newHeads` subscription outranks a quiet
    /// logs arm. Both readers of the watchdog share this answer; they differ
    /// only in what they do with it ([`Self::watchdog_phase`] reports it,
    /// [`Self::on_tick`] applies the silence latch).
    #[must_use]
    fn classify_watchdog(
        &self,
        now_ms: u64,
        header_staleness_ms: u64,
        log_silence_ms: u64,
    ) -> WatchdogPhase {
        if now_ms.saturating_sub(self.last_header_at_ms) >= header_staleness_ms {
            WatchdogPhase::HeaderStale
        } else if now_ms.saturating_sub(self.last_log_at_ms) >= log_silence_ms {
            WatchdogPhase::LogsSilent
        } else {
            WatchdogPhase::Healthy
        }
    }

    /// The watchdog tick the driver's interval fires, fed a synthetic `now_ms`;
    /// the windows enter as data (`header_staleness_ms`, `log_silence_ms`). The
    /// decisions are [`Self::classify_watchdog`]'s phase, applied:
    ///
    /// - `HeaderStale` → `Recover` (an authoritative `eth_getLogs` catch-up) on
    ///   EVERY stale tick, because the catch-up cadence is the driver's, not an
    ///   episode's. The stall also ends the silence episode, so the latch
    ///   clears: silence found after headers resume warns once more.
    /// - `LogsSilent` → `LogSilence` once per episode. The latch records the
    ///   warning, and only a log or the stall above starts the next episode.
    /// - `Healthy` → nothing.
    ///
    /// The FSM owns no timer.
    pub fn on_tick(
        &mut self,
        now_ms: u64,
        header_staleness_ms: u64,
        log_silence_ms: u64,
    ) -> Vec<StageDecision> {
        match self.classify_watchdog(now_ms, header_staleness_ms, log_silence_ms) {
            WatchdogPhase::Healthy => Vec::new(),
            WatchdogPhase::HeaderStale => {
                self.log_silence_alarm_latched = false;
                vec![StageDecision::Recover]
            }
            WatchdogPhase::LogsSilent if self.log_silence_alarm_latched => Vec::new(),
            WatchdogPhase::LogsSilent => {
                self.log_silence_alarm_latched = true;
                vec![StageDecision::LogSilence]
            }
        }
    }

    /// The WS-completeness verdict at a block's tombstone.
    /// The FSM owns the full accountability policy, deriving BOTH arms from
    /// the same single-writer rule that governs recovered-forward dedup:
    ///
    /// - Blocks at/below `recovery_anchor` were owned by an authoritative
    ///   `eth_getLogs` catch-up; the live websocket is NOT their delivery
    ///   authority, so the cross-check is vacuous → [`CompletenessDecision::BackfillOwned`].
    /// - Any other just-confirmed-complete block is verified against the
    ///   tracked delivered set → [`CompletenessDecision::Verify`].
    #[must_use]
    pub fn completeness_decision(&mut self, prev: u64) -> CompletenessDecision {
        // Consume any tracked set in both arms: the map must stay bounded
        // regardless of the verdict.
        let delivered = self.ws_delivered.remove(&prev).unwrap_or_default();
        let anchor_block = self.recovery_anchor.block();
        if anchor_block > 0 && prev <= anchor_block {
            CompletenessDecision::BackfillOwned
        } else {
            CompletenessDecision::Verify {
                block: prev,
                delivered_log_indices: delivered,
            }
        }
    }

    /// A quiesce point — the settle window elapsing ([`Self::on_settle`]) and
    /// the stream ending ([`Self::on_stream_end`]) both come through here, so
    /// I5's one publish has one site: take the open block's arm and, when it
    /// was quiesced at the moment of the take, emit the cycle's `Publish`.
    ///
    /// Stage-row bookkeeping stays with the caller ([`QuiescePoint`] tells it
    /// what happened): the row is telemetry, and the two quiesce points have
    /// always differed there.
    fn take_quiesce_publish(&mut self, decisions: &mut Vec<StageDecision>) -> QuiescePoint {
        let Some(open) = self.latest_observed() else {
            return QuiescePoint::Unarmed;
        };
        if self.publish_phase(open) != PublishPhase::Armed {
            return QuiescePoint::Unarmed;
        }
        if !self.take_publish(open) {
            return QuiescePoint::Spent;
        }
        decisions.push(StageDecision::Publish {
            open,
            metadata: self.current_metadata,
        });
        QuiescePoint::Published(open)
    }

    /// The settle-point decision (no new event in the window): the quiesce-
    /// gated publish (ADR-008 D2) when the open block holds an arm, else the
    /// 60s inactivity backfill.
    pub fn on_settle(&mut self) -> Vec<StageDecision> {
        let mut decisions = Vec::new();
        match self.take_quiesce_publish(&mut decisions) {
            QuiescePoint::Unarmed => {
                // 60s inactivity — the driver resolves the range and backfills.
                decisions.push(StageDecision::Backfill {
                    from: self.current_block + 1,
                    to: None,
                });
            }
            QuiescePoint::Published(_) => {
                // The Published row: the quiesce cycle's one publish (I5).
                self.stage_in_cycle = Some(Stage::Publish);
            }
            // The arm was spent mid-dispatch: neither a publish nor the
            // inactivity backfill — the burst is still draining.
            QuiescePoint::Spent => {}
        }
        decisions
    }

    /// The stream-exhaustion (final settle) decision: the same quiesce point as
    /// [`on_settle`](Self::on_settle), then stop — an idle stream end emits the
    /// stop alone, because there is no window left to backfill behind. The
    /// stage row is left as the epoch last staged it: the loop ends here.
    pub fn on_stream_end(&mut self) -> Vec<StageDecision> {
        let mut decisions = Vec::new();
        let _ = self.take_quiesce_publish(&mut decisions);
        decisions.push(StageDecision::Stop);
        decisions
    }
}

#[cfg(test)]
mod block_clock_contract {
    use super::*;

    fn meta(ts: u64) -> BlockMetadata {
        BlockMetadata {
            timestamp: ts,
            base_fee_per_gas: Some(ts),
            gas_used: 1,
            gas_limit: 2,
        }
    }

    fn anchor(block: u64) -> degenbot_core::canonical_head::ChainAnchor {
        degenbot_substrate::fixture_anchor(block)
    }

    #[test]
    fn header_notify_and_solve_anchor_from_clock() {
        let mut fsm = StageMachine::new(100, 0);
        // First header after resume > current: mark solved + notify, no drain.
        let d = fsm.on_header(101, meta(101_000), Some(anchor(101)), 1_000);
        assert!(matches!(d[0], StageDecision::SetLastSolved { block: 101 }));
        assert!(matches!(d[1], StageDecision::Notify { block: 101, .. }));
        assert_eq!(fsm.current_block, 101);

        // Sequential header: notify only (never marks solved again).
        let d = fsm.on_header(102, meta(102_000), Some(anchor(102)), 2_000);
        assert_eq!(d.len(), 1);
        assert!(matches!(&d[0], StageDecision::Notify { block: 102, .. }));
    }

    #[test]
    fn header_gap_backfills_and_advances_recovery_anchor() {
        let mut fsm = StageMachine::new(100, 0);
        // Non-first-gap: first header to close a gap.
        let d = fsm.on_header(105, meta(105_000), Some(anchor(105)), 1_000);
        assert!(d.iter().any(|x| matches!(
            x,
            StageDecision::Backfill {
                from: 101,
                to: Some(104)
            }
        )));
        assert_eq!(fsm.recovery_anchor, 104);
    }

    #[test]
    fn stale_header_produces_no_effect() {
        let mut fsm = StageMachine::new(100, 0);
        let _ = fsm.on_header(101, meta(101_000), Some(anchor(101)), 1_000);
        let before = fsm.current_block;
        // A duplicate/stale header (< current) must not advance or fire.
        let d = fsm.on_header(100, meta(100_000), Some(anchor(100)), 2_000);
        assert!(d.is_empty());
        assert_eq!(fsm.current_block, before);
    }

    #[test]
    fn non_first_gap_header_extends_recovery_anchor() {
        // The non-first-header gap branch must also own `[old+1, number-1]` for
        // the single-writer recovery anchor — the old inline driver
        // copy did; `on_header` is now the single authority and must too.
        let mut fsm = StageMachine::new(100, 0);
        let _ = fsm.on_header(101, meta(101_000), Some(anchor(101)), 1_000); // contiguous first header
        assert_eq!(fsm.recovery_anchor, 0);
        let d = fsm.on_header(105, meta(105_000), Some(anchor(105)), 2_000); // non-first gap
        assert!(d.iter().any(|x| matches!(
            x,
            StageDecision::Backfill {
                from: 102,
                to: Some(104)
            }
        )));
        assert_eq!(fsm.recovery_anchor, 104);
        assert_eq!(fsm.current_block(), 105);
    }

    #[test]
    fn on_log_forward_advances_cursor_and_applied_arms_publish() {
        let mut fsm = StageMachine::new(100, 0);
        // A forward log on the next block advances the cursor (forward edge).
        let d = fsm.on_log(101, false);
        assert!(matches!(d, LogDecision::DispatchForward));
        assert_eq!(fsm.current_block(), 101);
        assert!(!fsm.publish_armed());
        // The driver applies the log, which arms the block's quiesce cycle.
        fsm.on_log_applied(101);
        assert!(fsm.publish_armed());
    }

    #[test]
    fn on_log_tombstone_advances_cursor_and_publish_rearms() {
        let mut fsm = StageMachine::new(100, 0);
        // Open block 100 with an applied log.
        fsm.on_log(100, false);
        fsm.on_log_applied(100);
        // First log of 101 tombstones 100, advances the cursor to 101.
        let d = fsm.on_log(101, false);
        assert!(matches!(d, LogDecision::TombstonePrevious(100)));
        assert_eq!(fsm.current_block(), 101);
        fsm.on_log_applied(101);
        assert!(fsm.publish_armed());
    }

    #[test]
    fn on_log_reorg_disarms_publish() {
        let mut fsm = StageMachine::new(100, 0);
        // Arm a publish from a forward apply.
        fsm.on_log(101, false);
        fsm.on_log_applied(101);
        assert!(fsm.publish_armed());
        // A removed log opens the reorg window, which voids every pre-reorg
        // arm (state on both sides of the fork is being unwound).
        let d = fsm.on_log(101, true);
        assert!(matches!(d, LogDecision::EnterReorg(_)));
        assert!(!fsm.publish_armed());
    }

    #[test]
    fn completeness_decision_verifies_tracked_block_and_clears_it() {
        let mut fsm = StageMachine::new(200, 0);
        // Track delivered relevant log indices for block 201.
        fsm.ws_delivered.entry(201).or_default().extend([7, 8, 9]);

        // Tombstone → the FSM passes the delivered set to the driver and
        // clears the tracking map (one-shot: a re-verify yields empty).
        let CompletenessDecision::Verify {
            block,
            delivered_log_indices,
        } = fsm.completeness_decision(201)
        else {
            unreachable!("completeness_decision must emit Verify");
        };
        assert_eq!(block, 201);
        assert_eq!(delivered_log_indices, HashSet::from([7, 8, 9]));
        assert!(!fsm.ws_delivered.contains_key(&201), "tracked set consumed");

        // A block with no tracked relevant logs yields an empty set (the
        // authoritative side is empty too, so the cross-check is a no-op).
        let CompletenessDecision::Verify {
            delivered_log_indices,
            ..
        } = fsm.completeness_decision(202)
        else {
            unreachable!()
        };
        assert!(delivered_log_indices.is_empty());
    }

    #[test]
    fn completeness_backfill_owned_block_is_not_ws_accountable() {
        // Single-writer rule: a block <= recovery_anchor was
        // owned by an authoritative eth_getLogs catch-up, so the live WS is
        // NOT its delivery authority — the completeness cross-check is
        // vacuous there (an empty delivered set is expected, not a drop).
        let mut fsm = StageMachine::new(200, 0);
        fsm.record_backfill(205);

        // An owned block must yield BackfillOwned even if a racing WS log
        // left a stale tracked set behind (cleared to bound the map).
        fsm.ws_delivered.entry(204).or_default().insert(3);
        assert!(matches!(
            fsm.completeness_decision(204),
            CompletenessDecision::BackfillOwned
        ));
        assert!(
            !fsm.ws_delivered.contains_key(&204),
            "stale tracked set consumed on the skip path too"
        );

        // A live-WS-owned block above the anchor still verifies.
        fsm.ws_delivered.entry(206).or_default().extend([7, 8]);
        match fsm.completeness_decision(206) {
            CompletenessDecision::Verify {
                block,
                delivered_log_indices,
            } => {
                assert_eq!(block, 206);
                assert_eq!(delivered_log_indices, HashSet::from([7, 8]));
            }
            CompletenessDecision::BackfillOwned => {
                unreachable!("block above the anchor must verify")
            }
        }
    }

    #[test]
    fn reorg_routing_is_the_single_log_transition() {
        // Reorg routing is FSM state: the machine classifies removed logs into
        // an unwind window (enter → continue → close) in the same call that
        // applies it. The driver only executes the returned routing against the
        // coordinator.
        let mut fsm = StageMachine::new(200, 0);
        // Enter: a removed:true log opens the reorg window at its block.
        assert!(matches!(fsm.on_log(201, true), LogDecision::EnterReorg(_)));
        // Continue: a further removed log in the same window.
        assert!(matches!(fsm.on_log(201, true), LogDecision::ContinueReorg));
        // Close: the window ends and forward tracking resumes from a new head.
        assert!(matches!(
            fsm.on_log(202, false),
            LogDecision::CloseReorg { .. }
        ));
    }

    #[test]
    fn watchdog_tick_fires_on_stale_not_fresh_and_arms_code_episode() {
        let mut fsm = StageMachine::new(200, 1_000);
        // Fresh (just recorded a header): a tick must not fire.
        fsm.record_header(1_000);
        fsm.record_log(1_000);
        assert!(fsm.on_tick(1_050, 500, 300).is_empty());

        // Headers stale: Recover fires (header clock quiet long enough).
        let d = fsm.on_tick(1_600, 500, 300);
        assert!(d.iter().any(|x| matches!(x, StageDecision::Recover)));

        // Fresh headers (new header), but logs silent: one LogSilence per
        // episode — a second tick without a log doesn't re-emit.
        fsm.record_header(1_600); // headers fresh again at 1600
        let d = fsm.on_tick(2_000, 500, 300);
        assert!(d.iter().any(|x| matches!(x, StageDecision::LogSilence)));
        assert!(d.iter().all(|x| !matches!(x, StageDecision::Recover)));
        // Still silent but the alarm is armed and headers stay fresh → no
        // re-emit (one LogSilence per episode).
        fsm.record_header(2_300);
        let d = fsm.on_tick(2_500, 500, 300);
        assert!(d.is_empty());
        // A log arrives → re-arms; another silence window (headers kept fresh)
        // fires a fresh LogSilence.
        fsm.record_log(2_500);
        fsm.record_header(2_600);
        let d = fsm.on_tick(2_900, 500, 300);
        assert!(d.iter().any(|x| matches!(x, StageDecision::LogSilence)));
    }

    #[test]
    fn single_writer_recovery_anchor_drops_owned_range_only() {
        // Record an authoritative catch-up owning [.., 205]. Per the
        // single-writer rule the WS no longer owns those blocks.
        let mut fsm = StageMachine::new(200, 0);
        fsm.record_backfill(205);
        assert_eq!(fsm.recovery_anchor, 205);

        // A recovered forward INSIDE the owned range is a benign duplicate:…
        // dropped, not re-asserted (no recover-forward re-assert; the
        // recover flush never reaches the `LateForward` drop either).
        assert!(fsm.should_drop_recovered_forward(205, false));
        assert!(fsm.should_drop_recovered_forward(201, false));
        // A reorg log (removed:true) is NEVER dropped — it must unwind the
        // backfilled range through the reorg classifier.
        assert!(!fsm.should_drop_recovered_forward(205, true));
        assert!(!fsm.should_drop_recovered_forward(150, true));
        // A forward ABOVE the anchor is not owned — still a hard D3 fault
        // (surfaces to the driver, never silently dropped).
        assert!(!fsm.should_drop_recovered_forward(206, false));

        // record_backfill only extends the anchor (monotone), never shrinks.
        fsm.record_backfill(200);
        assert_eq!(fsm.recovery_anchor, 205);
        fsm.record_backfill(210);
        assert_eq!(fsm.recovery_anchor, 210);
    }

    #[test]
    fn settle_publishes_quiesced_block_or_backfills() {
        // Nothing pending → inactivity backfill (range owned by driver).
        let mut fsm = StageMachine::new(200, 0);
        let d = fsm.on_settle();
        assert!(matches!(
            d[0],
            StageDecision::Backfill {
                from: 201,
                to: None
            }
        ));
        // A forward log arms the block's cycle + makes it observable: a settle
        // emits the quiesce-gated Publish and consumes the arm.
        let mut fsm = StageMachine::new(200, 0);
        fsm.on_log(201, false);
        fsm.on_log_applied(201);
        let d = fsm.on_settle();
        assert!(d
            .iter()
            .any(|x| matches!(x, StageDecision::Publish { open: 201, .. })));
        assert!(!fsm.publish_armed());
    }

    #[test]
    fn quiesce_gate_emits_exactly_one_publish_never_premature() {
        // Premature: the cycle is armed but a log is still in-flight (received,
        // not yet applied) — the block is NOT quiesced, so a settle must NOT
        // publish, and the settle spends the arm (the burst is still draining).
        let mut fsm = StageMachine::new(200, 0);
        fsm.on_log(201, false);
        fsm.on_log_applied(201); // arms the cycle
        fsm.log_received(201); // in_flight = 1 → not quiesced
        let d = fsm.on_settle();
        assert!(
            d.iter()
                .all(|x| !matches!(x, StageDecision::Publish { .. })),
            "premature publish before the block quiesces: {d:?}"
        );
        assert!(!fsm.publish_armed(), "the settle spent the arm");
        assert!(
            !fsm.logs_quiesced(201),
            "an in-flight log leaves the block unquiesced"
        );

        // Quiesced: every log applied. A settle emits EXACTLY one Publish for
        // the block, never a second.
        let mut fsm = StageMachine::new(200, 0);
        fsm.on_log(201, false);
        fsm.on_log_applied(201); // in_flight = 0 → armed + quiesced
        assert!(fsm.logs_quiesced(201));
        let d = fsm.on_settle();
        let publishes = d
            .iter()
            .filter(|x| matches!(x, StageDecision::Publish { .. }))
            .count();
        assert_eq!(publishes, 1, "exactly one publish for the quiesced block");
        assert!(d
            .iter()
            .any(|x| matches!(x, StageDecision::Publish { open: 201, .. })));
        // A second settle with nothing new armed must not re-publish: the
        // quiesce signal was consumed by the first settle.
        let d2 = fsm.on_settle();
        assert!(
            d2.iter()
                .all(|x| !matches!(x, StageDecision::Publish { .. })),
            "no duplicate publish — the quiesce signal was consumed: {d2:?}"
        );
    }

    #[test]
    fn stream_end_flushes_then_stops() {
        let mut fsm = StageMachine::new(300, 0);
        fsm.on_log(301, false);
        fsm.on_log_applied(301);
        let d = fsm.on_stream_end();
        assert!(d
            .iter()
            .any(|x| matches!(x, StageDecision::Publish { open: 301, .. })));
        assert!(d.last().is_some_and(StageDecision::stops));
    }
}

#[test]
fn drain_decision_anchor_follows_log_driven_block_not_racing_header() {
    // Header races ahead to 102 while only block 101's logs are open:
    // anchor at 101 (open), NOT 102 (current_block).
    let mut fsm = StageMachine::new(102, 0);
    fsm.on_log(101, false);
    fsm.log_received(101);
    fsm.log_applied(101);
    let StageDecision::Drain { block, .. } = fsm.drain_decision(100) else {
        unreachable!("drain_decision must emit a Drain");
    };
    assert_eq!(
        block, 101,
        "anchor at the open (log-driven) block, not the racing header"
    );
    // State head dominates on a backfill-ahead stall.
    let StageDecision::Drain { block, .. } = fsm.drain_decision(500) else {
        unreachable!()
    };
    assert_eq!(block, 500);
    // No open block yet (cold start, headers only): fall back to the header.
    let fsm2 = StageMachine::new(102, 0);
    let StageDecision::Drain { block, .. } = fsm2.drain_decision(100) else {
        unreachable!()
    };
    assert_eq!(block, 102);
}

// ======================================================================
// The per-block quiesce cycle (I5: exactly one `Publish` per cycle)
// ======================================================================

/// The publication behavior the driver depends on, pinned at its two entry
/// points ([`StageMachine::on_settle`] and [`StageMachine::on_stream_end`])
/// without reaching into the machine's interior: which block publishes, when
/// a publish is withheld, and what a spent cycle leaves behind.
#[cfg(test)]
mod publish_cycle_contract {
    use super::*;

    fn publishes(decisions: &[StageDecision]) -> Vec<u64> {
        decisions
            .iter()
            .filter_map(|d| match d {
                StageDecision::Publish { open, .. } => Some(*open),
                _ => None,
            })
            .collect()
    }

    fn backfills(decisions: &[StageDecision]) -> usize {
        decisions
            .iter()
            .filter(|d| matches!(d, StageDecision::Backfill { .. }))
            .count()
    }

    /// A forward log for `block` arrives and is applied to engine state — the
    /// production driver's order within one loop iteration.
    fn apply_forward_log(fsm: &mut StageMachine, block: u64) {
        let verdict = fsm.on_log(block, false);
        assert!(
            matches!(
                verdict,
                LogDecision::DispatchForward | LogDecision::TombstonePrevious(_)
            ),
            "unexpected verdict for a forward log on {block}: {verdict:?}"
        );
        fsm.on_log_applied(block);
    }

    #[test]
    fn one_publish_per_quiesce_cycle_at_the_settle_point() {
        let mut fsm = StageMachine::new(200, 0);
        apply_forward_log(&mut fsm, 201);

        let decisions = fsm.on_settle();
        assert_eq!(
            publishes(&decisions),
            vec![201],
            "the settled cycle publishes its open block once: {decisions:?}"
        );

        // The cycle is spent: a second settle point with no new log is the
        // inactivity path, never a second publish of the same cycle.
        let decisions = fsm.on_settle();
        assert!(
            publishes(&decisions).is_empty(),
            "no second publish for a spent cycle: {decisions:?}"
        );
        assert_eq!(
            backfills(&decisions),
            1,
            "the spent cycle hands the settle point to the inactivity backfill: {decisions:?}"
        );
    }

    #[test]
    fn straggler_log_re_arms_the_cycle_for_a_second_publish() {
        let mut fsm = StageMachine::new(200, 0);
        apply_forward_log(&mut fsm, 201);
        assert_eq!(publishes(&fsm.on_settle()), vec![201]);

        // A straggler for the same block lands after the cycle's publish: it
        // opens a fresh cycle, so the next settle publishes the block again.
        apply_forward_log(&mut fsm, 201);
        assert_eq!(
            publishes(&fsm.on_settle()),
            vec![201],
            "an applied straggler settles a fresh cycle"
        );
    }

    #[test]
    fn no_publish_while_a_log_is_in_flight_and_the_settle_spends_the_arm() {
        let mut fsm = StageMachine::new(200, 0);
        apply_forward_log(&mut fsm, 201);

        // A second log for the same block is received but not yet applied: the
        // block is NOT quiesced, so the settle point must not publish.
        fsm.log_received(201);
        let decisions = fsm.on_settle();
        assert!(
            publishes(&decisions).is_empty(),
            "publish before quiescence: {decisions:?}"
        );

        // A settle point spends the cycle's arm instead of holding it: the
        // next settle (no new applied log) is the inactivity path, so a
        // mid-dispatch settle can never park a publish behind that window.
        let decisions = fsm.on_settle();
        assert!(
            publishes(&decisions).is_empty(),
            "a spent arm cannot publish later: {decisions:?}"
        );
        assert_eq!(backfills(&decisions), 1);
    }

    #[test]
    fn tombstone_supersedes_the_open_blocks_cycle() {
        let mut fsm = StageMachine::new(200, 0);
        apply_forward_log(&mut fsm, 201);

        // The first forward log for 202 tombstones 201. The tombstone's
        // finalize is 201's terminal publish, so its armed quiesce cycle must
        // never fire afterwards.
        assert!(matches!(
            fsm.on_log(202, false),
            LogDecision::TombstonePrevious(201)
        ));
        let decisions = fsm.on_settle();
        assert!(
            publishes(&decisions).is_empty(),
            "the tombstoned block's cycle must not publish: {decisions:?}"
        );
        assert_eq!(backfills(&decisions), 1);

        // 202's own applied log opens the fresh cycle.
        fsm.on_log_applied(202);
        assert_eq!(publishes(&fsm.on_settle()), vec![202]);
    }

    #[test]
    fn reorg_rewind_invalidates_the_open_blocks_cycle() {
        let mut fsm = StageMachine::new(200, 0);
        apply_forward_log(&mut fsm, 201);

        assert!(matches!(
            fsm.on_log(201, true),
            LogDecision::EnterReorg(201)
        ));
        let decisions = fsm.on_settle();
        assert!(
            publishes(&decisions).is_empty(),
            "pre-rewind state must not publish: {decisions:?}"
        );

        // The window closes on the first forward log; its apply opens the
        // fresh epoch's cycle.
        assert!(matches!(
            fsm.on_log(202, false),
            LogDecision::CloseReorg { new_head: 202 }
        ));
        fsm.on_log_applied(202);
        assert_eq!(publishes(&fsm.on_settle()), vec![202]);
    }

    #[test]
    fn stream_end_takes_the_same_cycle_the_settle_point_would_have() {
        let mut fsm = StageMachine::new(200, 0);
        apply_forward_log(&mut fsm, 201);
        let decisions = fsm.on_stream_end();
        assert_eq!(
            publishes(&decisions),
            vec![201],
            "stream end flushes the armed cycle: {decisions:?}"
        );
        assert!(decisions.last().is_some_and(StageDecision::stops));

        // Nothing armed: stream end stops without a publish and WITHOUT the
        // inactivity backfill — there is no window left to wait for.
        let mut fsm = StageMachine::new(200, 0);
        let decisions = fsm.on_stream_end();
        assert_eq!(publishes(&decisions), [] as [u64; 0]);
        assert_eq!(backfills(&decisions), 0);
        assert!(
            matches!(decisions.as_slice(), [only] if only.stops()),
            "an unarmed stream end emits the stop alone: {decisions:?}"
        );
    }

    #[test]
    fn an_applied_log_arms_the_next_cycle_by_itself() {
        // The arm is a consequence of the apply, not a second write somebody
        // could forget: a log applied after the settle already spent the cycle
        // publishes at the next quiesce point.
        let mut fsm = StageMachine::new(200, 0);
        fsm.on_log(201, false);
        fsm.log_received(201);
        assert!(publishes(&fsm.on_settle()).is_empty(), "still in flight");
        fsm.log_applied(201);
        assert_eq!(
            publishes(&fsm.on_settle()),
            vec![201],
            "the apply itself arms the next cycle"
        );
    }

    #[test]
    fn stream_end_publishes_without_stamping_the_published_row() {
        let mut fsm = StageMachine::new(200, 0);
        apply_forward_log(&mut fsm, 201);
        assert_eq!(
            fsm.stage(),
            Some(Stage::StreamingComplete),
            "the applied log stages the Quiesced row"
        );

        let decisions = fsm.on_stream_end();
        assert_eq!(
            publishes(&decisions),
            vec![201],
            "stream end flushes the armed cycle: {decisions:?}"
        );
        assert_eq!(
            fsm.stage(),
            Some(Stage::StreamingComplete),
            "the stream-end quiesce point leaves the stage row untouched"
        );
        assert!(decisions.last().is_some_and(StageDecision::stops));
    }

    #[test]
    fn stream_end_does_not_publish_a_block_still_in_flight() {
        let mut fsm = StageMachine::new(200, 0);
        apply_forward_log(&mut fsm, 201);
        fsm.log_received(201);
        let decisions = fsm.on_stream_end();
        assert!(
            publishes(&decisions).is_empty(),
            "stream end publishes no non-quiesced block: {decisions:?}"
        );
        assert!(decisions.last().is_some_and(StageDecision::stops));
    }
}

// ======================================================================
// The tracking-mode contract: forward tracking vs. an open reorg window
// ======================================================================

/// The machine's tracking mode is the ONE authority for the two chain-tracking
/// phases: [`TrackingMode::Forward`] while a block's forward logs are arriving,
/// [`TrackingMode::Reorg`] while a contiguous removed chunk unwinds the chain.
/// The pins below read the machine's own projection
/// ([`StageMachine::tracking_mode`], [`StageMachine::latest_observed`], the
/// per-block map, the rewind generation), so a copy of the phase kept anywhere
/// else drifts from the machine and fails here.
#[cfg(test)]
mod tracking_mode_contract {
    use super::*;

    fn meta(ts: u64) -> BlockMetadata {
        BlockMetadata {
            timestamp: ts,
            base_fee_per_gas: Some(ts),
            gas_used: 1,
            gas_limit: 2,
        }
    }

    fn anchor(block: u64) -> degenbot_core::canonical_head::ChainAnchor {
        degenbot_substrate::fixture_anchor(block)
    }

    /// One forward log for `block`, delivered and applied in the driver's
    /// order within a loop iteration.
    fn apply_forward(fsm: &mut StageMachine, block: u64) {
        fsm.on_log(block, false);
        fsm.on_log_applied(block);
    }

    /// One generation bump per episode: the entry bumps it, the rest of the
    /// chunk and the close are the same episode, and a later episode gets its
    /// own single bump.
    #[test]
    fn one_generation_bump_per_reorg_episode() {
        let mut fsm = StageMachine::new(200, 0);
        apply_forward(&mut fsm, 201);
        assert_eq!(fsm.rewind_seq(), 0);

        assert!(matches!(
            fsm.on_log(201, true),
            LogDecision::EnterReorg(201)
        ));
        assert_eq!(fsm.rewind_seq(), 1, "entry is the episode's one bump");

        assert_eq!(fsm.on_log(200, true), LogDecision::ContinueReorg);
        assert_eq!(fsm.on_log(199, true), LogDecision::ContinueReorg);
        assert_eq!(fsm.rewind_seq(), 1, "a continued chunk is the same episode");

        assert!(matches!(
            fsm.on_log(202, false),
            LogDecision::CloseReorg { new_head: 202 }
        ));
        assert_eq!(
            fsm.rewind_seq(),
            1,
            "the close ends the episode without a bump"
        );

        assert!(matches!(
            fsm.on_log(202, true),
            LogDecision::EnterReorg(202)
        ));
        assert_eq!(
            fsm.rewind_seq(),
            2,
            "a later episode gets its own single bump"
        );
    }

    /// An open window owns every forward log: it is the close, never a
    /// `DispatchForward` and never a benign late admit — whichever block it
    /// names.
    #[test]
    fn an_open_window_routes_every_forward_log_to_the_close() {
        let mut fsm = StageMachine::new(200, 0);
        apply_forward(&mut fsm, 210);
        assert!(matches!(
            fsm.on_log(210, true),
            LogDecision::EnterReorg(210)
        ));

        // A forward log BELOW the open block is a late admit while tracking
        // forward; inside the window it closes the window at its own block.
        assert!(matches!(
            fsm.on_log(200, false),
            LogDecision::CloseReorg { new_head: 200 }
        ));
        assert_eq!(
            fsm.tracking_mode(),
            TrackingMode::Forward { open: Some(200) }
        );
    }

    /// A window closing BELOW its entry block still reopens exactly the closing
    /// block as the forward head, with the header watermark moved with it.
    #[test]
    fn a_window_closing_below_its_entry_reopens_the_new_head() {
        let mut fsm = StageMachine::new(200, 0);
        apply_forward(&mut fsm, 205);
        apply_forward(&mut fsm, 206);
        let cursor_before = fsm.cursor();
        assert_eq!(cursor_before, Some(205), "206's first log drained 205");

        assert!(matches!(
            fsm.on_log(206, true),
            LogDecision::EnterReorg(206)
        ));
        assert!(matches!(
            fsm.on_log(204, false),
            LogDecision::CloseReorg { new_head: 204 }
        ));

        assert_eq!(
            fsm.tracking_mode(),
            TrackingMode::Forward { open: Some(204) }
        );
        assert_eq!(fsm.latest_observed(), Some(204));
        assert_eq!(
            fsm.current_block(),
            204,
            "forward tracking resumes at the closed head, below the entry"
        );
        assert_eq!(
            fsm.state_of(204),
            Some(BlockState::LogsArriving {
                in_flight: 0,
                publish: PublishPhase::Idle
            }),
            "the closed head is a live log window"
        );

        // The header watermark moved with the reopen: the closed head's own
        // header is stale, and the next header probes a successor of it.
        assert_eq!(fsm.observe_header(204), HeaderDecision::Stale);
        assert_eq!(
            fsm.observe_header(205),
            HeaderDecision::PendingSuccessor {
                sealed: 204,
                pending: 205
            }
        );

        // The cursor is orthogonal to the window: a close below the drained
        // block never rolls the verify-sealed coordinate back.
        assert_eq!(fsm.cursor(), cursor_before);
    }

    /// The close is ONE transition: the surviving segment below the new head is
    /// tainted, the head is the live forward window, and the header watermark
    /// already names it — no second call can observe a half-applied close.
    #[test]
    fn the_close_is_one_transition_for_taint_reopen_and_header() {
        let mut fsm = StageMachine::new(200, 0);
        apply_forward(&mut fsm, 204);
        apply_forward(&mut fsm, 205);
        assert_eq!(fsm.state_of(204), Some(BlockState::Drained));

        assert!(matches!(
            fsm.on_log(205, true),
            LogDecision::EnterReorg(205)
        ));
        assert_eq!(
            fsm.tracking_mode(),
            TrackingMode::Reorg {
                entry: 205,
                suspended_open: Some(205)
            },
            "the window keeps the interrupted open block as its suspended coordinate"
        );

        assert!(matches!(
            fsm.on_log(205, false),
            LogDecision::CloseReorg { new_head: 205 }
        ));
        assert_eq!(
            fsm.tracking_mode(),
            TrackingMode::Forward { open: Some(205) }
        );
        assert_eq!(fsm.state_of(204), Some(BlockState::Tainted));
        assert_eq!(fsm.latest_observed(), Some(205));
        assert_eq!(fsm.observe_header(205), HeaderDecision::Stale);
        assert_eq!(
            fsm.observe_header(206),
            HeaderDecision::PendingSuccessor {
                sealed: 205,
                pending: 206
            }
        );
    }

    /// Entry prunes the replaced segment's per-block bookkeeping at the fork
    /// boundary: metadata for the deferred finalize and the WS-completeness
    /// tracker both keep only what the rewind did not void.
    #[test]
    fn entering_the_window_prunes_the_replaced_segments_bookkeeping() {
        let mut fsm = StageMachine::new(200, 0);
        for block in [201, 202, 203] {
            fsm.on_header(block, meta(block), Some(anchor(block)), block);
            fsm.record_ws_delivered(block, 7);
        }
        assert!(fsm.block_metadata_for(203).is_some());

        assert!(matches!(
            fsm.on_log(202, true),
            LogDecision::EnterReorg(202)
        ));

        assert!(
            fsm.block_metadata_for(201).is_some(),
            "below the fork: retained"
        );
        assert!(
            fsm.block_metadata_for(202).is_none(),
            "the fork block: voided"
        );
        assert!(
            fsm.block_metadata_for(203).is_none(),
            "above the fork: voided"
        );

        let CompletenessDecision::Verify {
            delivered_log_indices,
            ..
        } = fsm.completeness_decision(201)
        else {
            unreachable!("block 201 is not backfill-owned: it verifies")
        };
        assert_eq!(delivered_log_indices, HashSet::from([7]));
        let CompletenessDecision::Verify {
            delivered_log_indices,
            ..
        } = fsm.completeness_decision(203)
        else {
            unreachable!("block 203 is not backfill-owned: it verifies")
        };
        assert!(
            delivered_log_indices.is_empty(),
            "the voided segment keeps no delivered-log set"
        );
    }

    /// The window voids the open block's quiesce cycle through the mode while
    /// the suspended coordinate stays readable; the fresh epoch arms its own
    /// cycle from the close.
    #[test]
    fn the_window_voids_the_open_blocks_publish_cycle() {
        let mut fsm = StageMachine::new(200, 0);
        apply_forward(&mut fsm, 201);
        assert!(fsm.publish_armed());

        assert!(matches!(
            fsm.on_log(201, true),
            LogDecision::EnterReorg(201)
        ));
        assert_eq!(
            fsm.latest_observed(),
            Some(201),
            "the window keeps the interrupted open block on the projection"
        );
        assert!(
            !fsm.publish_armed(),
            "the mode voids the arm while the segment unwinds"
        );

        // A settle point inside the window is the inactivity path, never a
        // publish of pre-rewind state.
        let decisions = fsm.on_settle();
        assert!(
            decisions
                .iter()
                .all(|d| !matches!(d, StageDecision::Publish { .. })),
            "pre-rewind state must not publish: {decisions:?}"
        );
        assert!(decisions.iter().any(|d| matches!(
            d,
            StageDecision::Backfill {
                from: 202,
                to: None
            }
        )));

        // The close's forward log opens the fresh epoch's cycle.
        assert!(matches!(
            fsm.on_log(202, false),
            LogDecision::CloseReorg { new_head: 202 }
        ));
        fsm.on_log_applied(202);
        assert!(fsm.publish_armed());
        assert_eq!(fsm.stage(), Some(Stage::StreamingComplete));
    }

    /// The pre-fork log-driven coordinate survives the window: while a removed
    /// chunk unwinds, the drain anchor still names the suspended open block
    /// rather than the cursor block a racing header already reached.
    #[test]
    fn the_drain_anchor_keeps_the_suspended_open_block_through_the_window() {
        let mut fsm = StageMachine::new(200, 0);
        // A header races ahead to 205 while only block 203's logs are open.
        fsm.on_header(205, meta(205), Some(anchor(205)), 1);
        apply_forward(&mut fsm, 203);
        let StageDecision::Drain { block, .. } = fsm.drain_decision(200) else {
            unreachable!("drain_decision must emit a Drain");
        };
        assert_eq!(
            block, 203,
            "anchor at the open block, not the racing header"
        );

        assert!(matches!(
            fsm.on_log(203, true),
            LogDecision::EnterReorg(203)
        ));
        let StageDecision::Drain { block, .. } = fsm.drain_decision(200) else {
            unreachable!("drain_decision must emit a Drain");
        };
        assert_eq!(
            block, 203,
            "the window keeps the pre-fork open coordinate, not current_block"
        );
    }

    /// The liveness-probe signal keeps its open-block-or-latest-header selection
    /// through the window: a successor header arriving mid-episode still reports
    /// the suspended open block as sealed.
    #[test]
    fn the_header_liveness_probe_keeps_the_suspended_open_block_through_the_window() {
        let mut fsm = StageMachine::new(200, 0);
        fsm.on_header(202, meta(202), Some(anchor(202)), 1);
        apply_forward(&mut fsm, 201);
        assert!(matches!(
            fsm.on_log(201, true),
            LogDecision::EnterReorg(201)
        ));

        assert_eq!(
            fsm.observe_header(203),
            HeaderDecision::PendingSuccessor {
                sealed: 201,
                pending: 203
            },
            "sealed is the suspended open block, not the header watermark"
        );
    }

    /// The projection is exhaustive over the two phases, and a state-changing
    /// log is the only way to move between them (a late forward moves nothing).
    #[test]
    fn the_tracking_mode_projection_covers_the_phase_space() {
        let mut fsm = StageMachine::new(200, 0);
        assert_eq!(fsm.tracking_mode(), TrackingMode::Forward { open: None });

        apply_forward(&mut fsm, 201);
        assert_eq!(
            fsm.tracking_mode(),
            TrackingMode::Forward { open: Some(201) }
        );
        assert!(!fsm.tracking_mode().is_reorg());

        assert_eq!(fsm.on_log(200, false), LogDecision::LateForward(200));
        assert_eq!(
            fsm.tracking_mode(),
            TrackingMode::Forward { open: Some(201) },
            "a benign late admit moves no phase"
        );

        assert!(matches!(
            fsm.on_log(201, true),
            LogDecision::EnterReorg(201)
        ));
        assert_eq!(
            fsm.tracking_mode(),
            TrackingMode::Reorg {
                entry: 201,
                suspended_open: Some(201)
            }
        );
        assert!(fsm.tracking_mode().is_reorg());
        assert_eq!(fsm.on_log(200, true), LogDecision::ContinueReorg);
        assert_eq!(
            fsm.tracking_mode(),
            TrackingMode::Reorg {
                entry: 201,
                suspended_open: Some(201)
            },
            "the chunk keeps the episode's entry block and suspended coordinate"
        );
    }
}

impl StageMachine {
    /// The deepest `Drained` block, or `None` if no block has reached
    /// `Drained` yet. A header alone can never advance this (ADR-008 D1).
    #[must_use]
    pub fn cursor(&self) -> Option<u64> {
        self.cursor
    }

    /// Observe a `newHeads` event. A header alone NEVER advances the cursor or
    /// opens a block for log-arrival — it only records the block's existence +
    /// metadata and feeds the stale-header + liveness-probe decisions. The
    /// tombstone is driven by LOGS (D1).
    pub fn observe_header(&mut self, block: u64) -> HeaderDecision {
        match self.latest_header {
            None => {
                self.blocks.entry(block).or_insert(BlockState::Observed);
                self.latest_header = Some(block);
                HeaderDecision::OpenNew(block)
            }
            Some(latest) if block <= latest => HeaderDecision::Stale,
            Some(_) => {
                // A header for a new block. The still-open block (logs in
                // flight, not yet tombstoned) is the log-driven open block, or
                // — if no log has arrived yet — the latest header block. Signal
                // the liveness probe; do NOT advance the cursor or open block.
                let sealed = self.latest_observed().or(self.latest_header).unwrap_or(0);
                self.blocks.entry(block).or_insert(BlockState::Observed);
                self.latest_header = Some(block);
                HeaderDecision::PendingSuccessor {
                    sealed,
                    pending: block,
                }
            }
        }
    }

    /// The latest non-tombstoned tracked block strictly below `block` — i.e. the
    /// block a forward log for `block` tombstones. Either the open log block
    /// (O(1)), or — if no log has arrived yet — the latest header-observed
    /// non-tombstoned block below `block` (a scan, run only on the very first
    /// log). `None` if `block` is the first block.
    fn predecessor_block(&self, open: Option<u64>, block: u64) -> Option<u64> {
        if let Some(open) = open {
            return (open < block).then_some(open);
        }
        // No log has arrived yet: scan for the latest non-tombstoned tracked
        // block strictly below `block` (the empty-block predecessor case).
        self.blocks
            .iter()
            .filter(|(b, s)| {
                **b < block && matches!(s, BlockState::Observed | BlockState::LogsArriving { .. })
            })
            .map(|(b, _)| *b)
            .max()
    }

    /// Mark a block's log as received (enter `LogsArriving` if needed + bump
    /// the in-flight counter). Called by the pump when it begins dispatching a
    /// log for `block`.
    pub fn log_received(&mut self, block: u64) {
        self.enter_logs_arriving(block);
        if let Some(BlockState::LogsArriving { in_flight, .. }) = self.blocks.get_mut(&block) {
            *in_flight += 1;
        }
    }

    /// Mark a block's log as fully applied (decrement the in-flight counter)
    /// and arm its quiesce cycle. Called by the pump after `dispatch_log`
    /// completes for `block`. Every applied log arms the cycle, so a straggler
    /// landing after the cycle's one `Publish` opens the next one.
    pub fn log_applied(&mut self, block: u64) {
        if let Some(BlockState::LogsArriving { in_flight, publish }) = self.blocks.get_mut(&block) {
            if *in_flight > 0 {
                *in_flight -= 1;
            }
            *publish = PublishPhase::Armed;
        }
    }

    /// The `LogsQuiesced` predicate (ADR-008 D2): true when every log the WS
    /// has given us for `block` has been fully applied to pool state AND the
    /// block still holds an untaken publish arm. This requires BOTH that some
    /// log's apply armed the cycle (`PublishPhase::Armed`) AND that no log is
    /// currently being dispatched (`in_flight == 0`). A block that merely
    /// entered `LogsArriving` (a tombstone-triggering log observed but not yet
    /// dispatched) is NOT quiesced, and neither is one whose cycle already
    /// published. Used as the solver-release gate; NOT a state transition.
    #[must_use]
    pub fn logs_quiesced(&self, block: u64) -> bool {
        matches!(
            self.blocks.get(&block),
            Some(
                BlockState::LogsArriving {
                    in_flight: 0,
                    publish: PublishPhase::Armed
                } | BlockState::LogsApplied
                    | BlockState::Drained
            )
        )
    }

    /// Take `block`'s publish arm — the quiesce cycle's publication decision
    /// and I5's single authority: one taken arm publishes at most once, and a
    /// straggler log's apply arms the next cycle.
    ///
    /// The arm is spent (`Armed → Idle`) either way; the return value says
    /// whether the cycle is publishable NOW. A block still dispatching a log
    /// (`in_flight > 0`) is not quiesced, so a take that races an in-flight log
    /// publishes nothing — the driver never settles mid-dispatch, and that
    /// log's own apply arms the next cycle. Blocks at or past their tombstone
    /// (`LogsApplied`/`Drained`) own no arm: the tombstone's finalize is their
    /// terminal publish, never the quiesce gate.
    fn take_publish(&mut self, block: u64) -> bool {
        if let Some(BlockState::LogsArriving { in_flight, publish }) = self.blocks.get_mut(&block) {
            let was_armed = *publish == PublishPhase::Armed;
            *publish = PublishPhase::Idle;
            was_armed && *in_flight == 0
        } else {
            false
        }
    }

    /// Transition `block` from `LogsArriving` to `LogsApplied` (the tombstone).
    /// The pump driver mirrors this verdict into `BotState`'s delivery cutoff
    /// — the clock holds no shared cutoff interior.
    fn tombstone(&mut self, block: u64) {
        if let Some(state) = self.blocks.get_mut(&block) {
            *state = BlockState::LogsApplied;
        }
    }

    /// The deepest tombstoned (`LogsApplied`/`Drained`) block — the test-side
    /// read of the delivery cutoff (last complete block). Computed
    /// over the per-block map; `0` until the first tombstone. Production
    /// authority for the cutoff lives on `BotState`; this
    /// accessor exists so the clock's own tests pin the tombstone-only
    /// advance semantics.
    #[cfg(test)]
    #[must_use]
    fn highest_applied(&self) -> u64 {
        self.blocks
            .iter()
            .filter(|(_, s)| matches!(s, BlockState::LogsApplied | BlockState::Drained))
            .map(|(b, _)| *b)
            .max()
            .unwrap_or(0)
    }

    /// Mark every tracked block strictly before `head` as `Tainted` (reorg
    /// rewind) so the replay can re-track them forward through the SM.
    fn taint_range_before(&mut self, head: u64) {
        for (&b, state) in &mut self.blocks {
            if b < head {
                *state = BlockState::Tainted;
            }
        }
    }

    /// Transition `block` to `LogsArriving` (from `Observed` or absent).
    /// Counter stays at 0 — `log_received`/`log_applied` own the in-flight
    /// accounting. Idempotent on blocks already in `LogsArriving`.
    fn enter_logs_arriving(&mut self, block: u64) {
        let entry = self.blocks.entry(block).or_insert(BlockState::Observed);
        if matches!(entry, BlockState::Observed) {
            *entry = BlockState::LogsArriving {
                in_flight: 0,
                publish: PublishPhase::Idle,
            };
        }
    }

    /// Transition `block` from `LogsApplied` to `Drained` (verify sealed).
    /// This is the ONLY mutator that lets [`cursor`](Self::cursor) return N.
    /// Does nothing if the block is not `LogsApplied`.
    pub fn advance_to_drained(&mut self, block: u64) {
        if let Some(state) = self.blocks.get_mut(&block) {
            if matches!(state, BlockState::LogsApplied) {
                *state = BlockState::Drained;
                self.cursor = match self.cursor {
                    Some(c) if c >= block => self.cursor,
                    _ => Some(block),
                };
            }
        }
    }

    /// The machine's tracking-mode projection — the chain-phase read for
    /// diagnostics and tests ([`TrackingMode`]).
    #[must_use]
    pub const fn tracking_mode(&self) -> TrackingMode {
        self.mode
    }

    /// The LOG-driven open block — the block whose forward logs are currently
    /// arriving (the next tombstone target). Headers do not change this. An open
    /// reorg window keeps the block the window interrupted: the drain anchor and
    /// the header liveness probe keep naming the pre-fork coordinate while the
    /// segment unwinds, and only publication is void for the window's duration
    /// ([`Self::publish_phase`]).
    #[must_use]
    pub fn latest_observed(&self) -> Option<u64> {
        match self.mode {
            TrackingMode::Forward { open } => open,
            TrackingMode::Reorg { suspended_open, .. } => suspended_open,
        }
    }

    /// Read a block's state (for tests + diagnostics).
    #[cfg(test)]
    #[must_use]
    pub fn state_of(&self, block: u64) -> Option<BlockState> {
        self.blocks.get(&block).copied()
    }
}

// ======================================================================
// the adaptive trailing-quiesce estimator.
// ======================================================================

/// The settle-window mode declared by the typed config schema
/// (degenbot-config `pump.quiesce_mode`). Re-exported here because the FSM
/// owns the estimator the mode drives.
pub use degenbot_config::QuiesceMode;

/// Parameters of the adaptive trailing-quiesce estimator — one snapshot of
/// the `pump.quiesce_*` schema keys, copied in by the driver at pump
/// startup (the FSM owns no config access; the driver decides, see ADR-008).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct QuiesceParams {
    /// `fixed` = constant `fixed_ms` (today's debounce); `adaptive` = the
    /// EWMA map below.
    pub mode: QuiesceMode,
    /// How many late-admit events in a sliding hour hold the window at the
    /// ceiling.
    pub late_budget: u64,
    /// Fixed-mode window; also the adaptive fallback when the estimator
    /// cannot produce a value.
    pub fixed_ms: u64,
    /// Adaptive floor ms (the configuration load refuses 0).
    pub floor_ms: u64,
    /// Adaptive ceiling ms (never exceeded, even under straggler regimes;
    /// the load refuses a ceiling below `floor_ms`).
    pub ceil_ms: u64,
    /// Safety multiplier over the silence-gap EWMA (a finite value > 0; the
    /// load refuses anything else, so the estimator never re-clamps it).
    pub margin: f64,
    /// EWMA smoothing constant over per-block max silence gaps (a finite
    /// value in (0, 1]; the load refuses anything else).
    pub alpha: f64,
}

impl Default for QuiesceParams {
    fn default() -> Self {
        Self {
            mode: QuiesceMode::Fixed,
            late_budget: 120,
            fixed_ms: 50,
            floor_ms: 2,
            ceil_ms: 20,
            margin: 3.0,
            alpha: 0.1,
        }
    }
}

impl QuiesceParams {
    /// The parameters a test (or a fallback driver) that mirrors the
    /// historical 50 ms debounce posture needs.
    ///
    /// The window is used exactly as given: a zero is refused by the
    /// configuration load that owns the key, never repaired here.
    #[must_use]
    pub fn fixed(fixed_ms: u64) -> Self {
        Self {
            fixed_ms,
            ..Self::default()
        }
    }

    /// Snapshot the `pump.quiesce_*` schema keys. `fixed_ms` is
    /// the pump's live debounce — the fixed-mode window. Every value here was
    /// validated at the configuration boundary, so it is copied through as
    /// written and never re-clamped. The FSM stays I/O-free: it never reads
    /// the ambient config stance itself; the driver copies this snapshot in
    /// via `set_quiesce_params`.
    #[must_use]
    pub fn from_schema(config: &degenbot_config::BotConfig, fixed_ms: u64) -> Self {
        let pump = &config.pump;
        Self {
            mode: pump.quiesce_mode,
            fixed_ms,
            floor_ms: pump.quiesce_floor_ms,
            ceil_ms: pump.quiesce_ceil_ms,
            margin: pump.quiesce_margin_ms,
            alpha: pump.quiesce_ewma_alpha,
            late_budget: pump.quiesce_late_budget,
        }
    }
}

/// Sliding-hour retention of the late-admit ledger (the backstop
/// contract window).
pub const LATE_LEDGER_WINDOW_MS: u64 = 60 * 60 * 1000;

/// Bound on the ledger's physical length: the budget backstop needs at
/// most `late_budget + 1` recent entries; anything beyond that can never
/// change the hold decision, so the ring is capped for memory discipline.
const LATE_LEDGER_CAP: usize = 4_096;

/// f64 ms → u64 ms, saturating and sign-safe (the `as` cast below saturates
/// in modern Rust; the guards keep NaN/negatives out entirely).
#[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
#[must_use]
fn f64_ms_to_u64(v: f64) -> u64 {
    if !v.is_finite() || v <= 0.0 {
        0
    } else {
        v as u64
    }
}

/// The pure EWMA trailing-quiesce estimator. NO clock, NO I/O:
/// all timings arrive as data — the driver feeds each block's observed max
/// intra-block silence gap at the settle point and the late-admit events
/// with their driver-clock stamps, exactly like the watchdog's `now_ms`s.
///
/// Window rule: `W_next = clamp(EWMA × margin, floor, ceil)`, with the
/// backstop that exceeding `late_budget` late admits in a sliding hour
/// holds `W` at `ceil` until the ledger drains. The EWMA's first
/// observation seeds it fully (no halved cold-start update).
#[derive(Debug, Clone)]
struct QuiesceEstimator {
    params: QuiesceParams,
    /// EWMA of the per-block max intra-block silence gap, ms.
    ewma_ms: f64,
    /// Whether the EWMA has its first (fully-seeding) observation.
    seeded: bool,
    /// Driver-clock stamps (ms) of observed late admissions, oldest first,
    /// kept within `LATE_LEDGER_WINDOW_MS`.
    late_admits: std::collections::VecDeque<u64>,
    /// Whether the backstop currently holds the window at the ceiling.
    held_at_ceil: bool,
}

impl QuiesceEstimator {
    fn new(params: QuiesceParams) -> Self {
        Self {
            params,
            ewma_ms: 0.0,
            seeded: false,
            late_admits: std::collections::VecDeque::new(),
            held_at_ceil: false,
        }
    }

    /// The currently-armed settle window in ms: the window rule applied to
    /// the parameters exactly as the configuration load validated them
    /// (`floor >= 1`, `ceil >= floor`, a finite `margin > 0`, an `alpha` in
    /// `(0, 1]`). The only clamp is the rule itself — `W = clamp(EWMA ×
    /// margin, floor, ceil)` — so nothing is re-imposed at the site.
    fn window_ms(&self) -> u64 {
        let QuiesceParams {
            floor_ms,
            ceil_ms,
            margin,
            ..
        } = self.params;
        match self.params.mode {
            // Fixed mode ignores the estimator entirely (today's behavior).
            QuiesceMode::Fixed => self.params.fixed_ms,
            QuiesceMode::Adaptive => {
                if self.held_at_ceil || !self.seeded {
                    // Pre-seed and backstop both arm at the ceiling: an
                    // unknown regime defaults to conservative coverage and
                    // descends as observations accumulate.
                    return ceil_ms;
                }
                f64_ms_to_u64(self.ewma_ms * margin).clamp(floor_ms, ceil_ms)
            }
        }
    }

    /// Feed one per-block max intra-block silence-gap observation (ms) at
    /// its settle point, and prune the late ledger against the same
    /// driver-clock `now_ms` (the hold re-evaluates at least once per
    /// settled block).
    fn observe(&mut self, max_gap_ms: u64, now_ms: u64) {
        self.prune_late_ledger(now_ms);
        if self.mode_is_fixed() {
            return;
        }
        let g = f64::from(u32::try_from(max_gap_ms).unwrap_or(u32::MAX));
        if self.seeded {
            let alpha = self.params.alpha;
            self.ewma_ms = alpha * g + (1.0 - alpha) * self.ewma_ms;
        } else {
            // Seed fully: the first settled block anchors the estimator.
            self.ewma_ms = g;
            self.seeded = true;
        }
        self.refresh_hold();
    }

    /// Record one late-admit event (benign counted delivery noise)
    /// at driver-clock stamp `now_ms`.
    fn record_late_admit(&mut self, now_ms: u64) {
        self.prune_late_ledger(now_ms);
        if self.late_admits.len() < LATE_LEDGER_CAP {
            self.late_admits.push_back(now_ms);
        }
        self.refresh_hold();
    }

    /// Whether the window is currently held at the ceiling by the backstop
    /// (telemetry).
    const fn held_at_ceil(&self) -> bool {
        self.held_at_ceil
    }

    const fn mode_is_fixed(&self) -> bool {
        matches!(self.params.mode, QuiesceMode::Fixed)
    }

    fn prune_late_ledger(&mut self, now_ms: u64) {
        while let Some(front) = self.late_admits.front() {
            if now_ms.saturating_sub(*front) > LATE_LEDGER_WINDOW_MS {
                self.late_admits.pop_front();
            } else {
                break;
            }
        }
    }

    /// Backstop: more late admits in the trailing hour than the budget →
    /// hold at the ceiling; otherwise the estimator may resume descending.
    fn refresh_hold(&mut self) {
        if !self.mode_is_fixed() {
            self.held_at_ceil =
                u64::try_from(self.late_admits.len()).unwrap_or(u64::MAX) > self.params.late_budget;
        }
    }
}

impl StageMachine {
    /// Swap in quiesce-estimator parameters (driver, at pump startup). The
    /// estimator state resets with the new parameters — operator tuning is
    /// a stance, not a mid-stream instrument nudge.
    ///
    /// `params` is expected to be a load-validated snapshot (`floor >= 1`,
    /// `ceil >= floor`, finite `margin > 0`, `alpha` in `(0, 1]`): the
    /// estimator applies those values as given instead of repairing them, so
    /// an unvalidated snapshot that crosses floor and ceiling is a
    /// programming error, not a value this layer quietly fixes.
    pub fn set_quiesce_params(&mut self, params: QuiesceParams) {
        self.quiesce = QuiesceEstimator::new(params);
    }

    /// The currently-armed settle (quiesce) window in ms — the value the
    /// driver arms its settle timers with. Fixed mode returns the declared
    /// `pump_debounce_ms`; adaptive mode the EWMA projection held within the
    /// declared floor/ceiling.
    #[must_use]
    pub fn settle_window_ms(&self) -> u64 {
        self.quiesce.window_ms()
    }

    /// Feed one settle-point observation: the settled block's max
    /// intra-block silence gap (ms) between consecutive relevant logs, and
    /// the driver clock (`now_ms`, ms) for the late-admit ledger prune.
    /// Pure — the FSM owns no timer; timings arrive as data.
    pub fn observe_settle_gap(&mut self, max_gap_ms: u64, now_ms: u64) {
        self.quiesce.observe(max_gap_ms, now_ms);
    }

    /// Record one benign late-admit event (the counted class) at
    /// driver-clock `now_ms` for the sliding-hour budget backstop: over
    /// budget → the window is held at the ceiling.
    pub fn record_late_admit(&mut self, now_ms: u64) {
        self.quiesce.record_late_admit(now_ms);
    }

    /// Whether the late-budget backstop currently holds the window at the
    /// ceiling (telemetry for the `quiesce_window_ms` gauge).
    #[must_use]
    pub const fn quiesce_held_at_ceil(&self) -> bool {
        self.quiesce.held_at_ceil()
    }

    /// The estimator's current EWMA of per-block max silence gaps (ms; test
    /// + telemetry read accessor).
    #[must_use]
    pub fn quiesce_ewma_ms(&self) -> f64 {
        self.quiesce.ewma_ms
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// **Tracer bullet (ADR-008 D1):** a header alone MUST NOT advance the
    /// cursor. `cursor()` is `None` until a block reaches `Drained`, and the
    /// only path to `Drained` is `advance_to_drained` after `LogsApplied`,
    /// which requires the tombstone (a real successor log). This is the
    /// invalid transition the current pump makes (`block_pump.rs:593-595`)
    /// — the whole reason ADR-008 exists.
    #[test]
    fn header_alone_never_advances_cursor() {
        let mut machine = StageMachine::new(0, 0);
        // Observe a block header — opens the block but does NOT drain it.
        assert_eq!(machine.observe_header(100), HeaderDecision::OpenNew(100));
        assert_eq!(
            machine.cursor(),
            None,
            "a header alone must not set the cursor"
        );

        // Even observing a later header does NOT help — still no log tombstoned 100.
        assert_eq!(
            machine.observe_header(101),
            HeaderDecision::PendingSuccessor {
                sealed: 100,
                pending: 101
            },
        );
        assert_eq!(
            machine.cursor(),
            None,
            "headers alone can never reach Drained"
        );
    }

    /// The `highest_applied` cutoff — the registration drain's
    /// single source of truth — advances ONLY on the tombstone (the first
    /// `removed: false` log of N+1), exactly as the retired buffer
    /// `last_complete_block` marker did.
    #[test]
    fn highest_applied_cutoff_advances_on_tombstone_only() {
        let mut machine = StageMachine::new(0, 0);
        assert_eq!(machine.highest_applied(), 0, "no tombstone yet");

        // Observe headers — a header alone must NOT advance the cutoff.
        machine.observe_header(100);
        assert_eq!(machine.highest_applied(), 0);
        machine.observe_header(101);
        assert_eq!(machine.highest_applied(), 0);

        // The first removed:false log for 101 tombstones 100.
        assert_eq!(
            machine.on_log(101, false),
            LogDecision::TombstonePrevious(100)
        );
        assert_eq!(
            machine.highest_applied(),
            100,
            "a successor log tombstones the predecessor into the cutoff"
        );

        // A further tombstone (a log for 102 closes 101) advances monotonically.
        assert_eq!(
            machine.on_log(102, false),
            LogDecision::TombstonePrevious(101)
        );
        assert_eq!(machine.highest_applied(), 101);
    }

    /// The full happy path: `Observed → LogsArriving → Drained`, where the
    /// tombstone is the first `removed: false` log for N+1 (D1) and the
    /// successor log — never a header, never the block's own logs — is what
    /// seals the cursor.
    #[test]
    fn full_lifecycle_tombstone_via_successor_log_then_drained() {
        let mut machine = StageMachine::new(0, 0);
        machine.observe_header(100); // Observed(100)
        assert_eq!(machine.state_of(100), Some(BlockState::Observed));

        // First log for 100 → LogsArriving.
        assert_eq!(machine.on_log(100, false), LogDecision::DispatchForward);
        machine.log_received(100); // in_flight = 1
        assert_eq!(
            machine.state_of(100),
            Some(BlockState::LogsArriving {
                in_flight: 1,
                publish: PublishPhase::Idle
            })
        );
        assert!(!machine.logs_quiesced(100), "in-flight log → not quiesced");

        machine.log_applied(100); // in_flight = 0 → quiesced
        assert!(machine.logs_quiesced(100), "all applied → quiesced");
        assert_eq!(
            machine.cursor(),
            None,
            "a fully delivered block is still unsealed"
        );

        // First forward log for 101 → tombstone 100, which seals it.
        assert_eq!(
            machine.on_log(101, false),
            LogDecision::TombstonePrevious(100),
        );
        assert_eq!(machine.state_of(100), Some(BlockState::Drained));
        assert_eq!(
            machine.cursor(),
            Some(100),
            "the successor log is the only cursor source"
        );
    }

    /// `advance_to_drained` on a block that is only `Observed` (no logs, no
    /// tombstone) must be a no-op — the invalid `Observed → Drained` transition
    /// has no API path (ADR-008). A header alone can never drain.
    #[test]
    fn advance_to_drained_on_non_applied_block_is_noop() {
        let mut machine = StageMachine::new(0, 0);
        machine.observe_header(100); // Observed only — no log ever tombstoned it
        machine.advance_to_drained(100); // must not transition
        assert_eq!(machine.cursor(), None);
        assert_eq!(machine.state_of(100), Some(BlockState::Observed));
    }

    /// A late `removed: false` log on a `Drained` block, outside a reorg,
    /// takes the BENIGN late-admit class (no-landmine ruling):
    /// `LateForward` — never a fatal signal. The pinned invariants: the
    /// cursor never silently regresses (I7), the block's tombstoned state is
    /// untouched (I4: no re-entry into a writable state), and the publish
    /// arm is neither armed nor consumed by the late arrival (I5: exactly
    /// one publish per quiesce cycle, the late log is not a new quiesce).
    #[test]
    fn late_forward_log_on_drained_block_is_benign_late_admit() {
        let mut machine = StageMachine::new(0, 0);
        // Drive 100 + 101 to Drained the honest way: each block is sealed by
        // the next block's first log.
        machine.observe_header(100);
        machine.on_log(100, false);
        machine.log_received(100);
        machine.log_applied(100);
        machine.on_log(101, false); // tombstone 100
        machine.log_received(101);
        machine.log_applied(101);
        machine.on_log(102, false); // tombstone 101
        assert_eq!(machine.cursor(), Some(101));

        // Arm a cycle on the open block so we can pin that the late log leaves
        // it untouched (I5).
        machine.log_received(102);
        machine.log_applied(102);

        // A forward log for 100 now arrives — late forward on a Drained
        // block: benign late admission, NOT a fatal signal.
        assert_eq!(machine.on_log(100, false), LogDecision::LateForward(100),);
        assert_eq!(machine.cursor(), Some(101), "cursor holds — no regression");
        assert_eq!(
            machine.state_of(100),
            Some(BlockState::Drained),
            "the tombstoned block stays tombstoned — late log cannot reopen it (I4)"
        );
        assert!(
            machine.publish_armed(),
            "the late log must not arm or disarm the open block's cycle (I5)"
        );
    }

    /// A `removed: true` log on a tombstoned block enters the reorg path; the
    /// first `removed: false` after entry closes the window and that block
    /// becomes the new head. Earlier tracked blocks are tainted for replay
    /// (ADR-008 D3).
    #[test]
    fn reorg_path_closes_on_first_forward_after_removed_chunk() {
        let mut machine = StageMachine::new(0, 0);
        // Drive 100 + 101 to Drained the honest way. 102 tombstones 101.
        machine.observe_header(100);
        machine.on_log(100, false);
        machine.log_received(100);
        machine.log_applied(100);
        machine.on_log(101, false); // tombstone 100
        machine.log_received(101);
        machine.log_applied(101);
        machine.on_log(102, false); // tombstone 101
        assert_eq!(machine.state_of(101), Some(BlockState::Drained));
        assert_eq!(machine.cursor(), Some(101));

        // Reorg: removed:true logs arrive (any order) — enter + continue.
        assert_eq!(machine.on_log(101, true), LogDecision::EnterReorg(101),);
        assert!(machine.tracking_mode().is_reorg());
        assert_eq!(machine.on_log(100, true), LogDecision::ContinueReorg);
        assert_eq!(machine.on_log(99, true), LogDecision::ContinueReorg);

        // First removed:false → window closes, block 103 is the new head.
        assert_eq!(
            machine.on_log(103, false),
            LogDecision::CloseReorg { new_head: 103 },
        );
        assert!(!machine.tracking_mode().is_reorg());
        // Earlier tracked blocks tainted for replay; 103 now LogsArriving.
        assert_eq!(machine.state_of(101), Some(BlockState::Tainted));
        assert_eq!(machine.state_of(100), Some(BlockState::Tainted));
        assert_eq!(
            machine.cursor(),
            Some(101),
            "drained common ancestor survives"
        );
        assert_eq!(machine.latest_observed(), Some(103));
    }

    /// `logs_quiesced` re-enters (becomes false) on a straggler log landing
    /// after the first quiesce (ADR-008 D2). The solver-release gate must
    /// re-close until the straggler is applied.
    #[test]
    fn logs_quiesced_re_opens_on_straggler() {
        let mut machine = StageMachine::new(0, 0);
        machine.observe_header(100);
        machine.on_log(100, false);
        machine.log_received(100);
        machine.log_applied(100);
        assert!(machine.logs_quiesced(100), "first quiesce");

        // Straggler log for 100 lands (still LogsArriving — same block, same
        // latest_observed).
        machine.on_log(100, false);
        machine.log_received(100); // in_flight=1
        assert!(!machine.logs_quiesced(100), "straggler re-opens");

        machine.log_applied(100); // in_flight=0
        assert!(machine.logs_quiesced(100), "straggler applied → re-quiesce");
    }

    /// `take_publish` is the solver-release gate (ADR-008 D2): it returns
    /// `true` ONCE per quiesce cycle, then `false` until a new log re-arms it.
    /// This is what lets the pump publish exactly once per burst (not once
    /// per log), and again after a straggler settles.
    #[test]
    fn take_publish_consumes_the_cycle_once_and_re_arms_on_a_straggler() {
        let mut machine = StageMachine::new(0, 0);
        machine.observe_header(100);
        machine.on_log(100, false);
        machine.log_received(100);
        machine.log_applied(100);

        // First take → true (publish). Second take (no new log) → false.
        assert!(machine.take_publish(100), "first quiesce publishes");
        assert!(!machine.take_publish(100), "no new log → no re-publish");

        // Straggler log re-arms the cycle.
        machine.on_log(100, false);
        machine.log_received(100);
        assert!(!machine.take_publish(100), "in-flight log → not quiesced");
        machine.log_applied(100);

        assert!(
            machine.take_publish(100),
            "straggler settled → publish again"
        );
        assert!(!machine.take_publish(100), "second take dry");
    }
}

#[cfg(test)]
mod quiesce_estimator_contract {
    use super::*;
    use degenbot_config::QuiesceMode;

    fn params(mode: QuiesceMode, overrides: impl FnOnce(&mut QuiesceParams)) -> QuiesceParams {
        let mut p = QuiesceParams {
            mode,
            fixed_ms: 50,
            floor_ms: 2,
            ceil_ms: 20,
            margin: 3.0,
            alpha: 0.1,
            late_budget: 120,
        };
        overrides(&mut p);
        p
    }

    fn adaptive(overrides: impl FnOnce(&mut QuiesceParams)) -> QuiesceParams {
        params(QuiesceMode::Adaptive, overrides)
    }

    /// Fixed mode is today's behavior: a constant window, blind to (and
    /// unperturbed by) the estimator's observations.
    #[test]
    fn fixed_mode_window_is_constant_and_ignores_observations() {
        let mut fsm = StageMachine::new(0, 0);
        fsm.set_quiesce_params(params(QuiesceMode::Fixed, |p| p.fixed_ms = 50));
        fsm.observe_settle_gap(40, 1_000);
        fsm.observe_settle_gap(1, 2_000);
        fsm.record_late_admit(2_000);
        fsm.record_late_admit(3_000);
        fsm.record_late_admit(4_000);
        assert_eq!(
            fsm.settle_window_ms(),
            50,
            "fixed mode ignores the estimator"
        );
        assert!(
            !fsm.quiesce_held_at_ceil(),
            "backstop never latches in fixed mode"
        );
    }

    /// The fixed window is the declared `pump.pump_debounce_ms` as written:
    /// a zero window is refused where the key is loaded, so the estimator
    /// never re-clamps the value it is handed.
    #[test]
    fn fixed_mode_window_is_the_declared_debounce_exactly() {
        for declared in [1, 15, 50, 250] {
            let mut fsm = StageMachine::new(0, 0);
            fsm.set_quiesce_params(params(QuiesceMode::Fixed, |p| p.fixed_ms = declared));
            assert_eq!(
                fsm.settle_window_ms(),
                declared,
                "a validated debounce is used as declared"
            );
        }
    }

    /// The FIRST observation seeds the EWMA fully (no
    /// halved first update), so the estimator arms at a meaningful window
    /// from the very first block instead of drifting up from the floor.
    #[test]
    fn first_observation_seeds_the_ewma_within_bounds() {
        let mut fsm = StageMachine::new(0, 0);
        fsm.set_quiesce_params(adaptive(|p| p.alpha = 0.1));
        // Seed gap 6ms → W = min(6 × 3.0, ceil 20) = 18.
        fsm.observe_settle_gap(6, 100);
        assert_eq!(fsm.settle_window_ms(), 18);
    }

    /// `W_next = clamp(EWMA × SAFETY_MULT, W_FLOOR, W_CEIL)` — the EWMA
    /// (α = 0.5 for exact-arithmetic assertions) descends toward the
    /// coalescing regime and eventually parks at the floor.
    #[test]
    fn window_tracks_toward_the_gap_ewma_and_parks_at_the_floor() {
        let mut fsm = StageMachine::new(0, 0);
        fsm.set_quiesce_params(adaptive(|p| {
            p.alpha = 0.5;
            p.margin = 3.0;
        }));
        fsm.observe_settle_gap(4, 100);
        assert_eq!(fsm.settle_window_ms(), 12, "seeded EWMA 4 → 4×3");
        fsm.observe_settle_gap(0, 200);
        assert_eq!(fsm.settle_window_ms(), 6, "EWMA 2 → 2×3");
        fsm.observe_settle_gap(0, 300);
        assert_eq!(fsm.settle_window_ms(), 3, "EWMA 1 → 1×3");
        fsm.observe_settle_gap(0, 400);
        assert_eq!(fsm.settle_window_ms(), 2, "EWMA 0.5 → clamped at floor 2");
    }

    /// A 20ms+ WS-straggler regime may raise W toward the ceil but never
    /// through it (the D1 tombstone stays the correctness authority).
    #[test]
    fn ceiling_is_respected_under_straggler_bursts() {
        let mut fsm = StageMachine::new(0, 0);
        fsm.set_quiesce_params(adaptive(|p| p.alpha = 1.0));
        for i in 0..10u64 {
            fsm.observe_settle_gap(1_000, i * 100);
        }
        assert_eq!(
            fsm.settle_window_ms(),
            20,
            "W never grows beyond the ceiling"
        );
    }

    /// The pure-coalescing regime (sub-ms WS frame jitter) bottoms out at
    /// the floor, never 0.
    #[test]
    fn floor_is_respected_under_coalescing_bursts() {
        let mut fsm = StageMachine::new(0, 0);
        fsm.set_quiesce_params(adaptive(|p| p.alpha = 1.0));
        fsm.observe_settle_gap(0, 100);
        assert_eq!(
            fsm.settle_window_ms(),
            2,
            "W never collapses below the floor"
        );
    }

    /// The multiplier and smoothing constant reach the estimator exactly as
    /// declared (no re-clamping to a stand-in): a sub-unit margin scales the
    /// EWMA down and a sub-unit alpha smooths it, both at their own values.
    #[test]
    fn declared_multiplier_and_alpha_are_used_exactly() {
        let mut fsm = StageMachine::new(0, 0);
        fsm.set_quiesce_params(adaptive(|p| {
            p.floor_ms = 1;
            p.ceil_ms = 100;
            p.alpha = 0.25;
            p.margin = 0.5;
        }));
        // Seed the EWMA at 40 ms, then blend a 0 ms gap: 0.25 × 0 + 0.75 × 40.
        fsm.observe_settle_gap(40, 100);
        fsm.observe_settle_gap(0, 200);
        assert!(
            (fsm.quiesce_ewma_ms() - 30.0).abs() < f64::EPSILON,
            "alpha 0.25 is the smoothing constant as declared, got {}",
            fsm.quiesce_ewma_ms()
        );
        assert_eq!(
            fsm.settle_window_ms(),
            15,
            "30 × the declared margin 0.5, not a clamped stand-in"
        );
    }

    /// A single-point window (`floor == ceil`) is a legal setting, not a
    /// crossed one: the rule pins the window there whatever the estimate.
    #[test]
    fn equal_floor_and_ceiling_pin_the_window() {
        let mut fsm = StageMachine::new(0, 0);
        fsm.set_quiesce_params(adaptive(|p| {
            p.floor_ms = 7;
            p.ceil_ms = 7;
        }));
        fsm.observe_settle_gap(1, 100);
        assert_eq!(fsm.settle_window_ms(), 7);
        fsm.observe_settle_gap(10_000, 200);
        assert_eq!(fsm.settle_window_ms(), 7, "the ceiling is the floor");
    }

    /// Late-admit contract: exceeding the late-admit budget in a sliding
    /// hour HOLDS the window at the ceiling; the hold releases once the
    /// ledger ages out. At-budget (not over) must NOT hold.
    #[test]
    fn late_budget_backstop_holds_at_the_ceiling_then_relaxes() {
        let mut fsm = StageMachine::new(0, 0);
        fsm.set_quiesce_params(adaptive(|p| {
            p.alpha = 1.0;
            p.late_budget = 2;
        }));
        fsm.observe_settle_gap(0, 1_000);
        assert_eq!(fsm.settle_window_ms(), 2);
        assert!(!fsm.quiesce_held_at_ceil());
        fsm.record_late_admit(1_100);
        fsm.record_late_admit(1_200);
        assert_eq!(fsm.settle_window_ms(), 2, "at budget is not over budget");
        fsm.record_late_admit(1_300);
        assert_eq!(fsm.settle_window_ms(), 20, "over budget → hold at ceiling");
        assert!(fsm.quiesce_held_at_ceil());
        // An hour after the NEWEST ledger event the entries drain and the
        // estimator relaxes again (the sliding hour measures from each
        // event's own stamp).
        fsm.observe_settle_gap(0, 1_300 + 60 * 60 * 1000 + 1);
        assert_eq!(
            fsm.settle_window_ms(),
            2,
            "aged-out ledger releases the hold"
        );
    }

    /// The estimator is purely additive: observations + the backstop never
    /// perturb the settle-point decision semantics (I5 publish-once).
    #[test]
    fn estimator_is_additive_to_the_settle_decision() {
        let mut fsm = StageMachine::new(0, 0);
        fsm.set_quiesce_params(adaptive(|p| {
            p.alpha = 1.0;
            p.late_budget = 0;
        }));
        fsm.observe_header(100);
        assert_eq!(fsm.on_log(100, false), LogDecision::DispatchForward);
        fsm.on_log_applied(100);
        fsm.record_late_admit(5);
        fsm.observe_settle_gap(3, 10);
        let decisions = fsm.on_settle();
        assert_eq!(decisions.len(), 1, "one publish, once per quiesce cycle");
        assert!(
            matches!(decisions[0], StageDecision::Publish { open: 100, .. }),
            "estimator state must not perturb the publish decision"
        );
    }
}

// ======================================================================
// Fold additions: stage-cycle view + watchdog phase space
// ======================================================================

/// The watchdog phase space (the dissolved `DrainerHealth`'s no-progress
/// obligation must remain representable here — see the module header).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WatchdogPhase {
    /// Headers fresh, logs flowing (or no window exceeded yet).
    Healthy,
    /// Headers have been stale >= the staleness window — the machine's
    /// `Recover` decision covers this phase (authoritative catch-up).
    HeaderStale,
    /// Headers fresh but no log arrived in the silence window — the
    /// `LogSilence` decision covers this phase (one warning per episode).
    LogsSilent,
}

impl WatchdogPhase {
    /// Is the phase a no-progress signal (an obligation for a driver-side
    /// watchdog to act on — recover, warn, or strike)?
    #[must_use]
    pub const fn is_no_progress(self) -> bool {
        !matches!(self, Self::Healthy)
    }
}

impl StageMachine {
    /// The machine's view of the open epoch's stage-table row:
    /// `None` = Streaming (logs open, unquiesced), then the Quiesced /
    /// Published / Finalize rows as their decisions fire (see the module
    /// header's stage table). A rewind resets the row — the fresh epoch
    /// starts the cycle again at Streaming (I2/I6).
    #[must_use]
    pub fn stage(&self) -> Option<Stage> {
        self.stage_in_cycle
    }

    /// The current rewind generation (the `Epoch.seq` of everything the
    /// machine mints; I2: bumps exactly once per `Rewind`). Drain-side
    /// consumers (the machine driver, at each inline work site) mirror this to WARN on
    /// reorg-flying stale work instead of silently consuming its epoch (I3).
    #[must_use]
    pub fn rewind_seq(&self) -> u64 {
        self.rewind_seq
    }

    /// The watchdog phase (see [`WatchdogPhase`]): the no-progress phase
    /// space the dissolved `DrainerHealth` maps its
    /// strike detector onto. Pure: it IS [`on_tick`](Self::on_tick)'s
    /// classification, reported instead of applied — the silence latch is the
    /// only state between the two readers, so neither can drift from the other.
    #[must_use]
    pub fn watchdog_phase(
        &self,
        now_ms: u64,
        header_staleness_ms: u64,
        log_silence_ms: u64,
    ) -> WatchdogPhase {
        self.classify_watchdog(now_ms, header_staleness_ms, log_silence_ms)
    }
}

// ======================================================================
// Watchdog contract: ONE classification behind both readers
// ======================================================================

#[cfg(test)]
mod watchdog_contract {
    use super::*;

    /// The windows these scenarios drive; staleness outranks silence.
    const HEADER_STALENESS_MS: u64 = 500;
    const LOG_SILENCE_MS: u64 = 300;

    fn both_fresh(now_ms: u64) -> StageMachine {
        let mut fsm = StageMachine::new(200, now_ms);
        fsm.record_header(now_ms);
        fsm.record_log(now_ms);
        fsm
    }

    fn recovers(decisions: &[StageDecision]) -> bool {
        decisions
            .iter()
            .any(|d| matches!(d, StageDecision::Recover))
    }

    fn warns_silence(decisions: &[StageDecision]) -> bool {
        decisions
            .iter()
            .any(|d| matches!(d, StageDecision::LogSilence))
    }

    /// A silence episode ends at a log OR at a header stall: the log resumes the
    /// subscription, and the stall hands the tick to the recover path instead.
    /// Either way the next silent stretch is a fresh episode and warns once.
    #[test]
    fn header_stall_re_arms_the_silence_alarm() {
        let mut fsm = both_fresh(1_000);

        // Headers pace, logs are silent: this episode's one warning.
        let d = fsm.on_tick(1_400, HEADER_STALENESS_MS, LOG_SILENCE_MS);
        assert!(warns_silence(&d), "first silent window warns: {d:?}");
        assert!(
            fsm.on_tick(1_450, HEADER_STALENESS_MS, LOG_SILENCE_MS)
                .is_empty(),
            "the episode's warning is spent"
        );

        // The header stream stalls past its window: the recover path owns the
        // tick, and the silence episode is over.
        let d = fsm.on_tick(6_100, HEADER_STALENESS_MS, LOG_SILENCE_MS);
        assert!(recovers(&d), "stale headers recover: {d:?}");
        assert!(!warns_silence(&d), "recover outranks silence: {d:?}");

        // Headers resume while logs stay silent: the fresh episode warns once.
        fsm.record_header(6_200);
        let d = fsm.on_tick(6_300, HEADER_STALENESS_MS, LOG_SILENCE_MS);
        assert!(
            warns_silence(&d),
            "the header stall ended the silence episode, so this one warns: {d:?}"
        );
        assert!(
            fsm.on_tick(6_400, HEADER_STALENESS_MS, LOG_SILENCE_MS)
                .is_empty(),
            "and only once"
        );
    }

    /// Many ticks inside one silence episode warn exactly once; a log ends the
    /// episode, so the silence that follows warns exactly once more.
    #[test]
    fn logs_silence_warns_once_per_episode() {
        let mut fsm = both_fresh(1_000);
        let mut warned = 0;
        for now in [1_400, 1_450, 1_490] {
            fsm.record_header(now);
            if warns_silence(&fsm.on_tick(now, HEADER_STALENESS_MS, LOG_SILENCE_MS)) {
                warned += 1;
            }
        }
        assert_eq!(warned, 1, "one warning for the first silent episode");

        fsm.record_log(1_500);
        fsm.record_header(1_500);
        warned = 0;
        for now in [1_800, 1_850, 1_890] {
            fsm.record_header(now);
            if warns_silence(&fsm.on_tick(now, HEADER_STALENESS_MS, LOG_SILENCE_MS)) {
                warned += 1;
            }
        }
        assert_eq!(warned, 1, "the log ended the episode; the next warns once");
    }

    /// The pure phase and the tick's decisions are two readers of one
    /// classification, so they agree at every bracketing of both windows. The
    /// order is total and both windows are inclusive: the window itself is
    /// already stale/silent, and header staleness is the first key.
    #[test]
    fn watchdog_phase_and_tick_agree_at_every_window_boundary() {
        const NOW: u64 = 10_000;
        for header_age in [0, 1, 299, 300, 499, 500, 501, 900] {
            for log_age in [0, 1, 299, 300, 499, 500, 501, 900] {
                let mut fsm = StageMachine::new(200, NOW);
                fsm.record_header(NOW - header_age);
                fsm.record_log(NOW - log_age);
                let ctx = format!("header_age {header_age}, log_age {log_age}");

                let phase = fsm.watchdog_phase(NOW, HEADER_STALENESS_MS, LOG_SILENCE_MS);
                let expected = if header_age >= HEADER_STALENESS_MS {
                    WatchdogPhase::HeaderStale
                } else if log_age >= LOG_SILENCE_MS {
                    WatchdogPhase::LogsSilent
                } else {
                    WatchdogPhase::Healthy
                };
                assert_eq!(phase, expected, "{ctx}");

                let first = fsm.on_tick(NOW, HEADER_STALENESS_MS, LOG_SILENCE_MS);
                assert_eq!(
                    recovers(&first),
                    phase == WatchdogPhase::HeaderStale,
                    "recover is the HeaderStale phase's decision: {ctx}: {first:?}"
                );
                assert_eq!(
                    warns_silence(&first),
                    phase == WatchdogPhase::LogsSilent,
                    "a fresh silence episode warns at its phase: {ctx}: {first:?}"
                );

                // No clock moved, so no episode did: only the recover cadence
                // may repeat.
                let second = fsm.on_tick(NOW, HEADER_STALENESS_MS, LOG_SILENCE_MS);
                assert_eq!(
                    recovers(&second),
                    phase == WatchdogPhase::HeaderStale,
                    "recover keeps its per-tick cadence: {ctx}: {second:?}"
                );
                assert!(
                    !warns_silence(&second),
                    "no second warning without a new episode: {ctx}: {second:?}"
                );
            }
        }
    }

    /// The windows are data, including zero: at the instant of the newest clock
    /// a zero window is already elapsed, and staleness still wins.
    #[test]
    fn zero_windows_classify_at_the_instant_of_the_clocks() {
        let mut fsm = both_fresh(1_000);
        assert_eq!(fsm.watchdog_phase(1_000, 0, 0), WatchdogPhase::HeaderStale);
        let d = fsm.on_tick(1_000, 0, 0);
        assert!(recovers(&d) && !warns_silence(&d), "{d:?}");

        let mut fsm = both_fresh(1_000);
        assert_eq!(
            fsm.watchdog_phase(1_000, 60_000, 0),
            WatchdogPhase::LogsSilent
        );
        assert!(warns_silence(&fsm.on_tick(1_000, 60_000, 0)));
        assert!(fsm.on_tick(1_000, 60_000, 0).is_empty(), "once per episode");
    }

    /// `Recover` keeps its per-tick cadence while headers stay stale: the
    /// authoritative catch-up is not a per-episode alarm.
    #[test]
    fn recover_cadence_is_unchanged_while_headers_stay_stale() {
        let mut fsm = both_fresh(1_000);
        for now in [1_500, 1_600, 1_700, 1_800] {
            let d = fsm.on_tick(now, HEADER_STALENESS_MS, LOG_SILENCE_MS);
            assert_eq!(d.len(), 1, "the recover path owns the tick at {now}: {d:?}");
            assert!(recovers(&d), "every stale tick recovers at {now}: {d:?}");
        }
    }
}
