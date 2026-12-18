//! The console's progress bar and continuous-run status surfaces (ADR-051 D9).
//!
//! Progress rendering exists ONLY here: `degenbot-cli-core` is indicatif-free
//! (`just check-cli-core-purity`), and the updater cores report through their
//! `ProgressSink` seam. cli-core's arms run the cores with `NoProgress` (the
//! sealed semantic home hard-codes it), so the facade paints the bar from the
//! cores' own operator-facing progress events: the throttled `op_info!` lines
//! carry `progress_pct` + the chunk fields on the closed domain targets, and
//! [`Layer`] turns those events into bar updates (a percentage) or one status
//! line each (an event that names a block, a pass, or a recovery).
//!
//! # The surfaces
//!
//! - **TTY**: [`stderr_opt`] yields a draw target and the bar paints on stderr.
//! - **non-TTY** (a pipe, a CI log, a nohup redirect): [`stderr_opt`] yields
//!   `None`, and the painter falls back to the one-line-per-chunk record on
//!   stdout — cursor, chunks committed, elapsed — so a redirected run is
//!   observable. The cores' throttled INFO `op_info!` lines are NOT that
//!   surface: the console filter defaults to `warn`, so they never reach the
//!   fmt sink — without this layer, a redirected run would print nothing at
//!   all. The progress layer therefore runs without the console filter and
//!   self-filters by target + level — the two chunk-committed targets at INFO
//!   are its whole input domain.
//! - **status**: a bounded-range run reports a percentage, and the bar (or the
//!   record) is its surface. An unbounded continuous run (`aave sync`) has no
//!   percentage to paint: its INFO events on those same targets name one block,
//!   one caught-up pass, or one recovery, and are rendered as one status line
//!   each, beside the bar on stderr. A command that declares `--silent` detaches
//!   every one of these surfaces ([`Surfaces`]).
//!
//! (indicatif 0.18 dropped `ProgressDrawTarget::stderr_opt`; [`stderr_opt`]
//! restores exactly that contract with `std::io::IsTerminal`.)

use std::io::{IsTerminal as _, Write};
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex};
use std::time::Instant;

mod pool;

use pool::{PoolEvent, PoolRenderer};

use indicatif::{ProgressBar, ProgressDrawTarget, ProgressStyle};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::layer::Context;

/// The pool updater's progress-event target (`pool update: chunk committed`).
pub const POOL_TARGET: &str = "degenbot::ingest";

/// The Aave updater's progress-event target (`aave update: chunk committed`).
pub const AAVE_TARGET: &str = "degenbot::aave";

/// A stderr draw target only when stderr is a terminal.
///
/// Off a terminal the console painter falls back to the redirected-stdout
/// record surface (see [`Painter::console`]).
#[must_use]
pub fn stderr_opt() -> Option<ProgressDrawTarget> {
    std::io::stderr()
        .is_terminal()
        .then(ProgressDrawTarget::stderr)
}

/// The non-TTY progress surface: one line per committed chunk on the
/// redirected stdout, carrying the chunk cursor, the running chunk count, and
/// the elapsed time. Progress must never crash or wedge the run, so a poisoned
/// lock or a write failure is swallowed.
struct Record {
    out: Mutex<Box<dyn Write + Send>>,
    start: Instant,
    chunks: AtomicU64,
}

impl Record {
    fn line(&self, percent: u64, cursor: Option<u64>, message: &str) {
        let chunks = self
            .chunks
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            + 1;
        let elapsed = self.start.elapsed().as_secs();
        let line = match cursor {
            Some(cursor) => format!(
                "{message} cursor={cursor} chunks={chunks} elapsed={elapsed}s pct={percent}%"
            ),
            None => format!("{message} chunks={chunks} elapsed={elapsed}s pct={percent}%"),
        };
        if let Ok(mut out) = self.out.lock() {
            let _ = writeln!(out, "{line}");
            let _ = out.flush();
        }
    }
}

/// The bar over `target`, styled for the console.
fn bar_over(target: ProgressDrawTarget) -> ProgressBar {
    let bar = ProgressBar::with_draw_target(Some(100), target);
    let style = ProgressStyle::with_template("{msg} [{bar:40}] {pos:>3}%")
        .unwrap_or_else(|_| ProgressStyle::default_bar());
    bar.set_style(style);
    bar
}

/// The record surface over `out`.
fn record_over(out: Box<dyn Write + Send>) -> Record {
    Record {
        out: Mutex::new(out),
        start: Instant::now(),
        chunks: AtomicU64::new(0),
    }
}

/// The record surface over the redirected stdout.
fn record_over_stdout() -> Record {
    record_over(Box::new(std::io::stdout()))
}

/// The continuous-run status surface: one line per event a run reported, on
/// stderr beside the bar. Progress must never crash or wedge the run, so a
/// poisoned lock or a write failure is swallowed.
struct Status {
    out: Mutex<Box<dyn Write + Send>>,
}

impl Status {
    fn line(&self, line: &str) {
        if let Ok(mut out) = self.out.lock() {
            let _ = writeln!(out, "{line}");
            let _ = out.flush();
        }
    }
}

/// Which console surfaces an invocation asked for: an invocation with
/// `--silent` (`aave sync` and `aave update` declare it) keeps only its own
/// report; every other invocation runs with the whole set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Surfaces {
    /// The terminal bar, the redirected-chunk records, and the continuous
    /// status lines.
    Status,
    /// None of them: only the command's own report reaches the console.
    Silent,
}

/// The bar painter.
pub struct Painter {
    bar: Option<ProgressBar>,
    record: Option<Record>,
    status: Option<Status>,
    pool: Option<PoolRenderer>,
}

impl std::fmt::Debug for Painter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Painter")
            .field("bar", &self.bar)
            .field("record", &self.record.is_some())
            .field("status", &self.status.is_some())
            .field("pool", &self.pool)
            .finish()
    }
}

impl Painter {
    /// Build a bar painter over `target`. `None` builds the strict no-op
    /// painter: there is no bar to write through, so [`Painter::paint`] cannot
    /// reach a console.
    #[must_use]
    pub fn from_draw_target(target: Option<ProgressDrawTarget>) -> Self {
        Self {
            bar: target.map(bar_over),
            record: None,
            status: None,
            pool: None,
        }
    }

    /// The console painter: the bar and the status lines when stderr is a
    /// terminal, otherwise the one-line-per-chunk record on stdout when stdout
    /// itself is redirected, plus the status lines on stderr.
    #[must_use]
    pub fn console() -> Self {
        let status = Some(Status {
            out: Mutex::new(Box::new(std::io::stderr())),
        });
        let pool = Some(PoolRenderer::console());
        if std::io::stderr().is_terminal() {
            return Self {
                bar: Some(bar_over(ProgressDrawTarget::stderr())),
                record: None,
                status,
                pool,
            };
        }
        Self {
            bar: None,
            record: (!std::io::stdout().is_terminal()).then(record_over_stdout),
            status,
            pool,
        }
    }

    /// The silent painter: no bar, no record, no status line. A command that
    /// declared `--silent` keeps only its rendered report.
    #[must_use]
    pub const fn silent() -> Self {
        Self {
            bar: None,
            record: None,
            status: None,
            pool: None,
        }
    }

    /// A painter whose record surface writes into `out`.
    #[cfg(test)]
    fn with_record(out: Box<dyn Write + Send>) -> Self {
        Self {
            bar: None,
            record: Some(record_over(out)),
            status: None,
            pool: None,
        }
    }

    /// A painter whose status surface writes into `out`.
    #[cfg(test)]
    fn with_status(out: Box<dyn Write + Send>) -> Self {
        Self {
            bar: None,
            record: None,
            status: Some(Status {
                out: Mutex::new(out),
            }),
            pool: None,
        }
    }

    /// Whether any progress surface is attached (a terminal bar, a
    /// redirected-stdout record, or the status lines).
    #[must_use]
    pub const fn is_active(&self) -> bool {
        self.bar.is_some() || self.record.is_some() || self.status.is_some() || self.pool.is_some()
    }

    /// Paint the bar at `percent` with `message`. A no-op when no draw target
    /// is attached.
    pub fn paint(&self, percent: u64, message: &str) {
        if let Some(bar) = &self.bar {
            bar.set_length(100);
            bar.set_position(percent.min(100));
            bar.set_message(message.to_string());
        }
    }

    /// Report one committed chunk: paint the bar when a terminal is attached,
    /// otherwise append one progress record line to the redirected stdout.
    pub fn chunk(&self, percent: u64, cursor: Option<u64>, message: Option<&str>) {
        if self.bar.is_some() {
            self.paint(percent, message.unwrap_or("update"));
        } else if let Some(record) = &self.record {
            record.line(percent, cursor, message.unwrap_or("update"));
        }
    }

    /// Report one status line from a continuous run's own event: printed above
    /// the bar when one draws, on stderr otherwise.
    pub fn status(&self, line: &str) {
        if let Some(bar) = &self.bar {
            bar.println(line);
        } else if let Some(status) = &self.status {
            status.line(line);
        }
    }

    /// The bar's current position (`None` without a draw target).
    #[must_use]
    pub fn position(&self) -> Option<u64> {
        self.bar.as_ref().map(ProgressBar::position)
    }

    /// The bar's current message (`None` without a draw target).
    #[must_use]
    pub fn message(&self) -> Option<String> {
        self.bar.as_ref().map(ProgressBar::message)
    }

    /// Clear the bar (the run is over).
    pub fn finish(&self) {
        if let Some(bar) = &self.bar {
            bar.finish_and_clear();
        }
        if let Some(pool) = &self.pool {
            pool.finish();
        }
    }

    fn pool_event(&self, event: &PoolEvent) {
        if let Some(pool) = &self.pool {
            pool.handle_event(event);
        }
    }
}

/// The tracing layer that paints [`Painter`] from the cores' chunk progress
/// events.
#[derive(Debug)]
pub struct Layer {
    painter: Arc<Painter>,
}

impl Layer {
    /// A layer painting into `painter`.
    #[must_use]
    pub fn new(painter: Arc<Painter>) -> Self {
        Self { painter }
    }
}

impl<S: Subscriber> tracing_subscriber::Layer<S> for Layer {
    fn on_event(&self, event: &Event<'_>, _context: Context<'_, S>) {
        let metadata = event.metadata();
        if metadata.target() != POOL_TARGET && metadata.target() != AAVE_TARGET {
            return;
        }
        if *metadata.level() != Level::INFO {
            return;
        }
        let mut fields = Fields::default();
        event.record(&mut fields);
        if metadata.target() == POOL_TARGET {
            if let Some(pool_event) = PoolEvent::from_fields(&fields) {
                self.painter.pool_event(&pool_event);
                return;
            }
        }
        if let Some(percent) = fields.progress_pct {
            self.painter
                .chunk(percent, fields.chunk_end, fields.message.as_deref());
        } else if let Some(line) = fields.status_line() {
            self.painter.status(&line);
        }
    }
}

/// The fields the progress events carry that the surfaces need: the bar's own
/// (`progress_pct` + `chunk_end`), the event's message, and every other field in
/// emission order as the status line's `name=value` pairs.
#[derive(Debug, Default)]
struct Fields {
    progress_pct: Option<u64>,
    chunk_end: Option<u64>,
    message: Option<String>,
    pairs: Vec<(String, String)>,
}

impl Fields {
    /// Record one field in emission order. Status-line rendering drops the
    /// run-constant identity fields; the pool-event parser reads them.
    fn push(&mut self, field: &tracing::field::Field, value: String) {
        self.pairs.push((field.name().to_string(), value));
    }

    /// Look up one recorded field by name.
    fn get(&self, name: &str) -> Option<&str> {
        self.pairs
            .iter()
            .find(|(field, _)| field == name)
            .map(|(_, value)| value.as_str())
    }

    /// Parse one recorded unsigned field.
    fn u64(&self, name: &str) -> Option<u64> {
        self.get(name)?.parse().ok()
    }

    /// Parse one recorded signed field.
    fn i64(&self, name: &str) -> Option<i64> {
        self.get(name)?.parse().ok()
    }

    /// Parse one recorded boolean field.
    fn bool(&self, name: &str) -> Option<bool> {
        match self.get(name)? {
            "true" | "1" => Some(true),
            "false" | "0" => Some(false),
            _ => None,
        }
    }

    /// The one-line status form of the event: its message, then every other
    /// field in emission order. `None` for an event that carried no message.
    fn status_line(&self) -> Option<String> {
        use std::fmt::Write as _;

        let message = self.message.as_ref()?;
        let mut line = message.clone();
        for (name, value) in &self.pairs {
            if matches!(name.as_str(), "chain_id" | "market_id") {
                continue;
            }
            let _ = write!(line, " {name}={value}");
        }
        Some(line)
    }
}

impl tracing::field::Visit for Fields {
    fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
        match field.name() {
            "progress_pct" => self.progress_pct = Some(value),
            "chunk_end" => self.chunk_end = Some(value),
            _ => self.push(field, value.to_string()),
        }
    }

    fn record_i64(&mut self, field: &tracing::field::Field, value: i64) {
        self.push(field, value.to_string());
    }

    fn record_bool(&mut self, field: &tracing::field::Field, value: bool) {
        self.push(field, value.to_string());
    }

    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        if field.name() == "message" {
            self.message = Some(value.to_string());
            return;
        }
        self.push(field, value.to_string());
    }

    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            if self.message.is_none() {
                self.message = Some(format!("{value:?}"));
            }
            return;
        }
        self.push(field, format!("{value:?}"));
    }
}

#[cfg(test)]
mod tests {
    #![expect(clippy::unwrap_used)]

    use std::io::Write;
    use std::sync::{Arc, Mutex};

    use indicatif::ProgressDrawTarget;
    use tracing_subscriber::layer::SubscriberExt as _;

    use super::{Layer, Painter, AAVE_TARGET, POOL_TARGET};

    /// A writer capturing the record surface's output for assertions.
    struct CaptureSink(Arc<Mutex<Vec<u8>>>);

    impl Write for CaptureSink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn no_draw_target_means_no_painter_and_no_write() {
        let painter = Painter::from_draw_target(None);
        assert!(!painter.is_active());
        painter.paint(100, "pool update: chunk committed");
        assert_eq!(painter.position(), None);
        assert_eq!(painter.message(), None);
        painter.finish();
    }

    #[test]
    fn progress_layer_paints_from_the_core_progress_event() {
        let painter = Arc::new(Painter::from_draw_target(
            Some(ProgressDrawTarget::hidden()),
        ));
        assert!(painter.is_active());
        let subscriber = tracing_subscriber::registry().with(Layer::new(Arc::clone(&painter)));
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!(
                target: POOL_TARGET,
                chain_id = 8453i64,
                chunk_start = 1u64,
                chunk_end = 500u64,
                progress_pct = 42u64,
                "pool update: chunk committed"
            );
        });
        assert_eq!(painter.position(), Some(42));
        assert_eq!(
            painter.message().as_deref(),
            Some("pool update: chunk committed")
        );
        painter.finish();
    }

    #[test]
    fn unrelated_events_do_not_paint() {
        let painter = Arc::new(Painter::from_draw_target(
            Some(ProgressDrawTarget::hidden()),
        ));
        let subscriber = tracing_subscriber::registry().with(Layer::new(Arc::clone(&painter)));
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!(target: "degenbot::rpc", progress_pct = 99u64, "not a chunk");
        });
        assert_eq!(painter.position(), Some(0));
        painter.finish();
    }

    #[test]
    fn a_continuous_event_renders_one_status_line() {
        let captured = Arc::new(Mutex::new(Vec::<u8>::new()));
        let painter = Arc::new(Painter::with_status(Box::new(CaptureSink(Arc::clone(
            &captured,
        )))));
        let subscriber = tracing_subscriber::registry().with(Layer::new(Arc::clone(&painter)));
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!(
                target: AAVE_TARGET,
                chain_id = 1i64,
                market_id = 3i64,
                block = 20_123_457u64,
                events_applied = 12usize,
                touched_users = 7usize,
                verify_ms = 9u64,
                "aave continuous: block committed"
            );
        });
        let text = String::from_utf8(captured.lock().unwrap().clone()).unwrap();
        assert_eq!(
            text,
            "aave continuous: block committed block=20123457 events_applied=12 \
             touched_users=7 verify_ms=9\n",
            "one status line per event, in emission order, without the run identity"
        );
    }

    /// A `pool bootstrap` ENUMERATION event paints the bar: the factory's count is
    /// read once up front, so enumeration progress has a real percentage (unlike a
    /// committed batch, which does not).
    ///
    /// This is the console half of the enumeration seam
    /// (`degenbot_rpc::factory_enumeration::enumerate_factory_pools_with` reports
    /// `read`/`total` per 1024-entry leg): an event on this target carrying those
    /// fields as `progress_pct` needs no change here, so the driver's emit is the
    /// only remaining hop for mid-enumeration progress on a 3.09M-pair run.
    #[test]
    fn a_bootstrap_enumeration_event_paints_the_bar() {
        let painter = Arc::new(Painter::from_draw_target(
            Some(ProgressDrawTarget::hidden()),
        ));
        let subscriber = tracing_subscriber::registry().with(Layer::new(Arc::clone(&painter)));
        tracing::subscriber::with_default(subscriber, || {
            // Exactly the event the run's driver emits from inside the enumeration
            // seam (`chain_id` is dropped by the layer; the batch line carries the
            // run identity).
            tracing::info!(
                target: POOL_TARGET,
                chain_id = 8453i64,
                exchange_id = 3i64,
                exchange = %"uniswap_v2",
                read = 2_048u64,
                total = 4_096u64,
                progress_pct = 50u64,
                "pool bootstrap: enumerating"
            );
        });
        assert_eq!(
            painter.position(),
            Some(50),
            "enumeration progress is a percentage of the factory's own count"
        );
        assert_eq!(
            painter.message().as_deref(),
            Some("pool bootstrap: enumerating"),
            "the bar states the phase; the position is the percentage of the factory count"
        );
        painter.finish();
    }

    /// A `pool bootstrap` batch event renders ONE status line: a bootstrap has no
    /// percentage (the run's whole work is unknown until the enumeration answers),
    /// so the record is the line, and the line carries the pools this batch
    /// committed, the run's running total, and the elapsed time.
    #[test]
    fn a_bootstrap_batch_event_renders_one_status_line() {
        let captured = Arc::new(Mutex::new(Vec::<u8>::new()));
        let painter = Arc::new(Painter::with_status(Box::new(CaptureSink(Arc::clone(
            &captured,
        )))));
        let subscriber = tracing_subscriber::registry().with(Layer::new(Arc::clone(&painter)));
        tracing::subscriber::with_default(subscriber, || {
            for (batches_committed, pools_committed, pools_committed_total) in
                [(1usize, 2usize, 2usize), (2, 2, 4)]
            {
                tracing::info!(
                    target: POOL_TARGET,
                    block = 26_000_000u64 + u64::try_from(batches_committed).unwrap_or(0),
                    pools_committed,
                    pools_committed_total,
                    liquidity_maps_committed = 0usize,
                    batches_committed,
                    elapsed_ms = 1_234u64,
                    "pool bootstrap: batch committed"
                );
            }
        });
        let text = String::from_utf8(captured.lock().unwrap().clone()).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines.len(),
            2,
            "one line per committed batch, never a bar: {text}"
        );
        assert_eq!(
            lines[0],
            "pool bootstrap: batch committed block=26000001 pools_committed=2 \
             pools_committed_total=2 liquidity_maps_committed=0 batches_committed=1 \
             elapsed_ms=1234"
        );
        assert_eq!(
            lines[1],
            "pool bootstrap: batch committed block=26000002 pools_committed=2 \
             pools_committed_total=4 liquidity_maps_committed=0 batches_committed=2 \
             elapsed_ms=1234"
        );
        assert_eq!(
            painter.position(),
            None,
            "a bootstrap event draws no bar: it has no percentage to state"
        );
    }

    #[test]
    fn a_percentage_event_paints_and_renders_no_status_line() {
        let captured = Arc::new(Mutex::new(Vec::<u8>::new()));
        let painter = Arc::new(Painter::with_status(Box::new(CaptureSink(Arc::clone(
            &captured,
        )))));
        let subscriber = tracing_subscriber::registry().with(Layer::new(Arc::clone(&painter)));
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!(
                target: AAVE_TARGET,
                chunk_start = 1u64,
                chunk_end = 500u64,
                progress_pct = 42u64,
                "aave backfill: chunk committed"
            );
        });
        assert!(
            captured.lock().unwrap().is_empty(),
            "a percentage event belongs to the bar, never to the status lines"
        );
    }

    #[test]
    fn the_silent_painter_attaches_no_surface() {
        let painter = Painter::silent();
        assert!(!painter.is_active());
        painter.status("aave continuous: caught up head=1 finalized=0");
        painter.chunk(50, Some(500), None);
        assert_eq!(painter.position(), None);
        painter.finish();
    }

    #[test]
    fn non_tty_run_records_one_line_per_chunk() {
        let captured = Arc::new(Mutex::new(Vec::<u8>::new()));
        let painter = Arc::new(Painter::with_record(Box::new(CaptureSink(Arc::clone(
            &captured,
        )))));
        let subscriber = tracing_subscriber::registry().with(Layer::new(Arc::clone(&painter)));
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!(
                target: AAVE_TARGET,
                chain_id = 8453i64,
                chunk_start = 1u64,
                chunk_end = 500u64,
                chunks_committed = 1u64,
                progress_pct = 42u64,
                "aave update: chunk committed"
            );
            tracing::info!(
                target: AAVE_TARGET,
                chunk_end = 1000u64,
                chunks_committed = 2u64,
                progress_pct = 84u64,
                "aave update: chunk committed"
            );
        });
        let text = String::from_utf8(captured.lock().unwrap().clone()).unwrap();
        let mut lines = text.lines();
        let first = lines.next().unwrap();
        assert!(
            first.starts_with("aave update: chunk committed cursor=500 chunks=1 elapsed="),
            "unexpected first record: {first}"
        );
        assert!(
            first.ends_with("pct=42%"),
            "unexpected first record: {first}"
        );
        let second = lines.next().unwrap();
        assert!(
            second.contains("cursor=1000 chunks=2 ") && second.ends_with("pct=84%"),
            "unexpected second record: {second}"
        );
        assert!(
            lines.next().is_none(),
            "one line per committed chunk: {text}"
        );
    }

    #[test]
    fn pool_progress_events_round_trip_from_tracing_fields() {
        let captured = Arc::new(Mutex::new(Vec::<u8>::new()));
        let painter = Arc::new(super::Painter {
            bar: None,
            record: None,
            status: None,
            pool: Some(super::PoolRenderer::with_capture(
                Arc::clone(&captured),
                std::time::Duration::ZERO,
            )),
        });
        let subscriber = tracing_subscriber::registry().with(Layer::new(Arc::clone(&painter)));
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!(
                target: POOL_TARGET,
                pool_event = "run_start",
                mode = "one-shot",
                target = "latest",
                chains = %"1",
                "pool update: run start"
            );
            tracing::info!(
                target: POOL_TARGET,
                pool_event = "chain_start",
                chain_id = 1i64,
                mode = "one-shot",
                target = "latest",
                "pool update: chain start"
            );
            tracing::info!(
                target: POOL_TARGET,
                pool_event = "exchange_start",
                chain_id = 1i64,
                exchange_id = 7i64,
                exchange = "uniswap_v4",
                "pool update: exchange start"
            );
            tracing::info!(
                target: POOL_TARGET,
                pool_event = "catch_up_start",
                chain_id = 1i64,
                exchange_id = 7i64,
                exchange = "uniswap_v4",
                from_block = 100u64,
                through_block = 300u64,
                head_block = 500u64,
                "pool update: catch-up start"
            );
            tracing::info!(
                target: POOL_TARGET,
                pool_event = "catch_up_commit",
                chain_id = 1i64,
                exchange_id = 7i64,
                exchange = "uniswap_v4",
                through_block = 300u64,
                head_block = 500u64,
                complete = false,
                "pool update: catch-up commit"
            );
        });
        let text = String::from_utf8(captured.lock().unwrap().clone()).unwrap();
        assert!(text.contains("pool update · chain 1 · one-shot · target latest"));
        assert!(text.contains("catch-up  uniswap_v4"));
        assert!(text.contains("50%"), "missing percent in log: {text}");
        painter.finish();
    }

    #[test]
    fn core_progress_emitters_round_trip_through_the_layer() {
        use degenbot_cli_core::pool_progress as emit;

        let captured = Arc::new(Mutex::new(Vec::<u8>::new()));
        let painter = Arc::new(super::Painter {
            bar: None,
            record: None,
            status: None,
            pool: Some(super::PoolRenderer::with_capture(
                Arc::clone(&captured),
                std::time::Duration::ZERO,
            )),
        });
        let subscriber = tracing_subscriber::registry().with(Layer::new(Arc::clone(&painter)));
        tracing::subscriber::with_default(subscriber, || {
            emit::run_start("one-shot", "latest", &[1]);
            emit::chain_prepare(1, "latest");
            emit::chain_prepared(1);
            emit::chain_start(1, "one-shot", "latest");
            emit::exchange_start(1, 7, "uniswap_v4");
            emit::census_progress(1, 7, "uniswap_v4", 50, 100);
            emit::census_done(1, 7, "uniswap_v4", 100, 0);
            emit::catch_up_start(1, 7, "uniswap_v4", 100, 300, 500);
            emit::catch_up_commit(1, 7, "uniswap_v4", 300, 500, false);
            emit::snapshot_start(1, 7, "uniswap_v4", 500, 19, 100, 20, 80);
            emit::snapshot_read(1, 500, "bitmap", 5, 10);
            emit::snapshot_commit(1, 7, "uniswap_v4", 500, 19, 1_500);
            emit::snapshot_abort(1, 7, "uniswap_v4", 500, 1, 100, "PrunedState");
            emit::state(1, 7, "uniswap_v4", 100, 40, 60, 60);
            emit::idle(1, 7, "uniswap_v4", 500);
            emit::exchange_done(1, 7, "uniswap_v4", "complete", 5_000, 100, 100, 0);
            emit::chain_done(1, "complete", 5_100, 100, 100, 0);
        });
        let text = String::from_utf8(captured.lock().unwrap().clone()).unwrap();
        assert!(text.contains("pool update · chain 1 · one-shot · target latest"));
        assert!(text.contains("census  uniswap_v4  50 / 100 factories"));
        assert!(text.contains("catch-up  uniswap_v4"));
        assert!(text.contains("bitmap words 5 / 10"));
        assert!(text.contains("✓ snapshot uniswap_v4 · 19 pool(s) at pin 500"));
        assert!(text.contains("✗ snapshot uniswap_v4 · 1 pool(s) aborted at pin 500"));
        assert!(text.contains("✓ uniswap_v4 · 100 / 100 pool(s) ready"));
        assert!(text.contains("✓ chain 1 · complete · 100 / 100 pool(s) ready"));
        painter.finish();
    }
}
