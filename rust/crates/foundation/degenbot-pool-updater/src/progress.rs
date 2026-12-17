//! Structured console progress events for pool synchronization.
//!
//! The pure-Rust updater owns the facts and emits them on the closed ingest
//! telemetry domain; the console façade owns the presentation (ADR-051 D9).
//! Every event carries the common identity fields the renderer needs to keep
//! concurrent chain workers apart, plus the phase-specific counters. A run
//! without a progress listener still emits ordinary tracing events at INFO on
//! this target; the console's progress layer self-filters them, while the
//! default console log filter stays at warn.

/// The telemetry target the console progress layer listens on.
pub const TARGET: &str = "degenbot::ingest";

/// The field carrying the event kind. Kept beside the event names so the
/// console parser and the emitters share one contract.
pub const EVENT_FIELD: &str = "pool_event";

/// Run-level start: the selected chains, policy mode, and target spelling.
pub const RUN_START: &str = "run_start";
/// One chain is resolving its endpoint and target before execution.
pub const CHAIN_PREPARE: &str = "chain_prepare";
/// One chain finished preparing and is ready to execute.
pub const CHAIN_PREPARED: &str = "chain_prepared";
/// One chain's execution started.
pub const CHAIN_START: &str = "chain_start";
/// One chain's execution reached a terminal state.
pub const CHAIN_DONE: &str = "chain_done";
/// One exchange's run started (before census/assembly).
pub const EXCHANGE_START: &str = "exchange_start";
/// Factory enumeration progress for one exchange.
pub const CENSUS_PROGRESS: &str = "census_progress";
/// Factory enumeration completed for one exchange.
pub const CENSUS_DONE: &str = "census_done";
/// A bounded catch-up scan pass started.
pub const CATCH_UP_START: &str = "catch_up_start";
/// A bounded catch-up scan chunk committed (or completed).
pub const CATCH_UP_COMMIT: &str = "catch_up_commit";
/// A snapshot batch started against one pin.
pub const SNAPSHOT_START: &str = "snapshot_start";
/// Subphase progress inside a snapshot read (scalars/bitmap words/ticks).
pub const SNAPSHOT_READ: &str = "snapshot_read";
/// A snapshot batch committed at its pin.
pub const SNAPSHOT_COMMIT: &str = "snapshot_commit";
/// A snapshot batch aborted and returned to pending.
pub const SNAPSHOT_ABORT: &str = "snapshot_abort";
/// Durable derived counts after one coordinator step.
pub const STATE: &str = "state";
/// One exchange's run reached a terminal state.
pub const EXCHANGE_DONE: &str = "exchange_done";
/// A continuous follow member reached an idle head.
pub const IDLE: &str = "idle";

/// Emit the run's single opening event.
pub fn run_start(mode: &str, target: &str, chains: &[i64]) {
    let chains_text = chains
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(",");
    degenbot_core::op_info!(
        domain = ingest,
        pool_event = RUN_START,
        mode = mode,
        target = target,
        chains = %chains_text,
        "pool update: run start"
    );
}

/// Emit that one chain is resolving its endpoint and target.
pub fn chain_prepare(chain_id: i64, target: &str) {
    degenbot_core::op_info!(
        domain = ingest,
        pool_event = CHAIN_PREPARE,
        chain_id = chain_id,
        target = target,
        "pool update: preparing chain"
    );
}

/// Emit that one chain finished preparing.
pub fn chain_prepared(chain_id: i64) {
    degenbot_core::op_info!(
        domain = ingest,
        pool_event = CHAIN_PREPARED,
        chain_id = chain_id,
        "pool update: chain prepared"
    );
}

/// Emit that one chain's execution started.
pub fn chain_start(chain_id: i64, mode: &str, target: &str) {
    degenbot_core::op_info!(
        domain = ingest,
        pool_event = CHAIN_START,
        chain_id = chain_id,
        mode = mode,
        target = target,
        "pool update: chain start"
    );
}

/// Emit that one chain's execution reached its terminal state.
pub fn chain_done(
    chain_id: i64,
    outcome: &str,
    elapsed_ms: u64,
    ready: u64,
    total: u64,
    incomplete: u64,
) {
    degenbot_core::op_info!(
        domain = ingest,
        pool_event = CHAIN_DONE,
        chain_id = chain_id,
        outcome = outcome,
        elapsed_ms = elapsed_ms,
        ready = ready,
        total = total,
        incomplete = incomplete,
        "pool update: chain done"
    );
}

/// Emit that one exchange's run started.
pub fn exchange_start(chain_id: i64, exchange_id: i64, exchange: &str) {
    degenbot_core::op_info!(
        domain = ingest,
        pool_event = EXCHANGE_START,
        chain_id = chain_id,
        exchange_id = exchange_id,
        exchange = exchange,
        "pool update: exchange start"
    );
}

/// Emit factory enumeration progress for one exchange.
pub fn census_progress(chain_id: i64, exchange_id: i64, exchange: &str, read: u64, total: u64) {
    degenbot_core::op_info!(
        domain = ingest,
        pool_event = CENSUS_PROGRESS,
        chain_id = chain_id,
        exchange_id = exchange_id,
        exchange = exchange,
        read = read,
        total = total,
        "pool update: census progress"
    );
}

/// Emit factory enumeration completion for one exchange.
pub fn census_done(
    chain_id: i64,
    exchange_id: i64,
    exchange: &str,
    committed: u64,
    candidates: u64,
) {
    degenbot_core::op_info!(
        domain = ingest,
        pool_event = CENSUS_DONE,
        chain_id = chain_id,
        exchange_id = exchange_id,
        exchange = exchange,
        committed = committed,
        candidates = candidates,
        "pool update: census done"
    );
}

/// Emit that one bounded catch-up scan pass started.
pub fn catch_up_start(
    chain_id: i64,
    exchange_id: i64,
    exchange: &str,
    from_block: u64,
    through_block: u64,
    head_block: u64,
) {
    degenbot_core::op_info!(
        domain = ingest,
        pool_event = CATCH_UP_START,
        chain_id = chain_id,
        exchange_id = exchange_id,
        exchange = exchange,
        from_block = from_block,
        through_block = through_block,
        head_block = head_block,
        "pool update: catch-up start"
    );
}

/// Emit that one bounded catch-up scan chunk completed.
pub fn catch_up_commit(
    chain_id: i64,
    exchange_id: i64,
    exchange: &str,
    through_block: u64,
    head_block: u64,
    complete: bool,
) {
    degenbot_core::op_info!(
        domain = ingest,
        pool_event = CATCH_UP_COMMIT,
        chain_id = chain_id,
        exchange_id = exchange_id,
        exchange = exchange,
        through_block = through_block,
        head_block = head_block,
        complete = complete,
        "pool update: catch-up commit"
    );
}

/// Emit that a snapshot batch started at one pin.
#[expect(
    clippy::too_many_arguments,
    reason = "the progress event names the durable counts the console needs to render one bar without a second DB read"
)]
pub fn snapshot_start(
    chain_id: i64,
    exchange_id: i64,
    exchange: &str,
    pin: u64,
    subjects: u64,
    total: u64,
    ready: u64,
    pending: u64,
) {
    degenbot_core::op_info!(
        domain = ingest,
        pool_event = SNAPSHOT_START,
        chain_id = chain_id,
        exchange_id = exchange_id,
        exchange = exchange,
        pin = pin,
        subjects = subjects,
        total = total,
        ready = ready,
        pending = pending,
        "pool update: snapshot start"
    );
}

/// Emit subphase progress inside one snapshot read. `total == 0` means the
/// subphase has no known denominator yet.
pub fn snapshot_read(chain_id: i64, pin: u64, stage: &str, done: u64, total: u64) {
    degenbot_core::op_info!(
        domain = ingest,
        pool_event = SNAPSHOT_READ,
        chain_id = chain_id,
        pin = pin,
        stage = stage,
        done = done,
        total = total,
        "pool update: snapshot read"
    );
}

/// Emit that a snapshot batch committed at its pin.
pub fn snapshot_commit(
    chain_id: i64,
    exchange_id: i64,
    exchange: &str,
    pin: u64,
    subjects: u64,
    elapsed_ms: u64,
) {
    degenbot_core::op_info!(
        domain = ingest,
        pool_event = SNAPSHOT_COMMIT,
        chain_id = chain_id,
        exchange_id = exchange_id,
        exchange = exchange,
        pin = pin,
        subjects = subjects,
        elapsed_ms = elapsed_ms,
        "pool update: snapshot commit"
    );
}

/// Emit that a snapshot batch aborted uncommitted.
#[expect(
    clippy::too_many_arguments,
    reason = "the abort event carries the batch identity, cost, and reason for the console's abort line"
)]
pub fn snapshot_abort(
    chain_id: i64,
    exchange_id: i64,
    exchange: &str,
    pin: u64,
    subjects: u64,
    elapsed_ms: u64,
    reason: &str,
) {
    degenbot_core::op_info!(
        domain = ingest,
        pool_event = SNAPSHOT_ABORT,
        chain_id = chain_id,
        exchange_id = exchange_id,
        exchange = exchange,
        pin = pin,
        subjects = subjects,
        elapsed_ms = elapsed_ms,
        reason = reason,
        "pool update: snapshot abort"
    );
}

/// Emit the durable derived counts after one coordinator step.
pub fn state(
    chain_id: i64,
    exchange_id: i64,
    exchange: &str,
    total: u64,
    ready: u64,
    pending: u64,
    incomplete: u64,
) {
    degenbot_core::op_info!(
        domain = ingest,
        pool_event = STATE,
        chain_id = chain_id,
        exchange_id = exchange_id,
        exchange = exchange,
        total = total,
        ready = ready,
        pending = pending,
        incomplete = incomplete,
        "pool update: state"
    );
}

/// Emit that one exchange's run reached a terminal state.
pub fn exchange_done(
    chain_id: i64,
    exchange_id: i64,
    exchange: &str,
    outcome: &str,
    elapsed_ms: u64,
    ready: u64,
    total: u64,
    incomplete: u64,
) {
    degenbot_core::op_info!(
        domain = ingest,
        pool_event = EXCHANGE_DONE,
        chain_id = chain_id,
        exchange_id = exchange_id,
        exchange = exchange,
        outcome = outcome,
        elapsed_ms = elapsed_ms,
        ready = ready,
        total = total,
        incomplete = incomplete,
        "pool update: exchange done"
    );
}

/// The exchange identity every coordinator progress event carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    /// The chain the exchange lives on.
    pub chain_id: i64,
    /// The `exchanges.id` the coordinator serves.
    pub exchange_id: i64,
    /// The exchange name the console displays.
    pub exchange: String,
}

impl Identity {
    /// Build one exchange's progress identity.
    #[must_use]
    pub fn new(chain_id: i64, exchange_id: i64, exchange: impl Into<String>) -> Self {
        Self {
            chain_id,
            exchange_id,
            exchange: exchange.into(),
        }
    }

    /// Emit a catch-up scan start for this exchange.
    pub fn catch_up_start(&self, from_block: u64, through_block: u64, head_block: u64) {
        catch_up_start(
            self.chain_id,
            self.exchange_id,
            &self.exchange,
            from_block,
            through_block,
            head_block,
        );
    }

    /// Emit a catch-up scan commit for this exchange.
    pub fn catch_up_commit(&self, through_block: u64, head_block: u64, complete: bool) {
        catch_up_commit(
            self.chain_id,
            self.exchange_id,
            &self.exchange,
            through_block,
            head_block,
            complete,
        );
    }

    /// Emit a snapshot start for this exchange.
    #[expect(
        clippy::too_many_arguments,
        reason = "the snapshot start carries the pin and durable counts the console renders"
    )]
    pub fn snapshot_start(&self, pin: u64, subjects: u64, total: u64, ready: u64, pending: u64) {
        snapshot_start(
            self.chain_id,
            self.exchange_id,
            &self.exchange,
            pin,
            subjects,
            total,
            ready,
            pending,
        );
    }

    /// Emit a snapshot commit for this exchange.
    pub fn snapshot_commit(&self, pin: u64, subjects: u64, elapsed_ms: u64) {
        snapshot_commit(
            self.chain_id,
            self.exchange_id,
            &self.exchange,
            pin,
            subjects,
            elapsed_ms,
        );
    }

    /// Emit a snapshot abort for this exchange.
    pub fn snapshot_abort(&self, pin: u64, subjects: u64, elapsed_ms: u64, reason: &str) {
        snapshot_abort(
            self.chain_id,
            self.exchange_id,
            &self.exchange,
            pin,
            subjects,
            elapsed_ms,
            reason,
        );
    }

    /// Emit durable derived counts for this exchange.
    pub fn state(&self, total: u64, ready: u64, pending: u64, incomplete: u64) {
        state(
            self.chain_id,
            self.exchange_id,
            &self.exchange,
            total,
            ready,
            pending,
            incomplete,
        );
    }

    /// Emit that this exchange reached an idle head.
    pub fn idle(&self, head: u64) {
        idle(self.chain_id, self.exchange_id, &self.exchange, head);
    }
}

/// Emit that a continuous member reached an idle canonical head.
pub fn idle(chain_id: i64, exchange_id: i64, exchange: &str, head: u64) {
    degenbot_core::op_info!(
        domain = ingest,
        pool_event = IDLE,
        chain_id = chain_id,
        exchange_id = exchange_id,
        exchange = exchange,
        head = head,
        "pool update: following idle"
    );
}
