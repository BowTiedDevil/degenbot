//! lab instrumentation — cold-fetch + handle-build counters.
//!
//! Counting seams:
//! - [`WarmCodeCache`](super::evm2::warm_code_cache::WarmCodeCache) forwards —
//!   every call reaching the underlying `Db` is BY DEFINITION a `CacheDB` miss
//!   (the engine consults the overlay only after its maps miss).
//!   `basic`/`code` may still be served from the cross-block warm cache (TTL
//!   hit = no underlying call = warm), while `storage`/`block_hash` always
//!   forward. Both the production per-block stack and a frame-replay scratch
//!   stack put this layer directly under their `CacheDB`, so one seam covers
//!   every sim path.
//! - Each forwarded call is split FAST (<100 µs — served by the in-process
//!   layer, state/anchor-adjacent) vs SLOW (>=100 µs — reached the RPC
//!   transport). The SLOW totals are the latency a warm-cache/prefetch path
//!   can remove; the FAST share sizes prefetch headroom.
//! - [`Evm2BlockSimHandle::build`](super::evm2::handle::Evm2BlockSimHandle::build)
//!   — count + duration (the amortization target: today the build re-arms per
//!   1-candidate dispatch).
//!
//! Transport: plain atomics + a per-fan-out DELTA log line (emitted by
//! degenbot-arbitrage at fan-out exit, rendered by `format_delta`) — one
//! grep-able line per fan-out, no Prometheus plumbing for what is a lab
//! instrument; the `sim_lab_cold_fetch` probe ladder reads the same counters.
//!
//! Every counter belongs to an epoch ([reset]): the counters are
//! cumulative, so a sample that crosses a reset has no measurement, and
//! [delta] reports that as absent rather than as the zero a saturating
//! subtraction invents for the interval the reset destroyed.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

// The fan-out identifier minted per dispatch.
static FANOUT_IDS: AtomicU64 = AtomicU64::new(1);

/// FAST vs SLOW split: an anchor/BotStateDb serve lands ~µs, an RPC fetch
/// ~300 µs+; 100 µs separates them with ~two orders of margin.
const SLOW_FETCH_THRESHOLD: Duration = Duration::from_micros(100);

/// One counter set: the epoched lab counters and the reset writer lock.
///
/// Production code shares one process-wide instance through the free
/// functions below; a test owns its own instance so an increment or reset
/// cannot land inside another test's measured interval.
#[derive(Default)]
pub struct SimMetrics {
    // Underlying forward counts (cold to the CacheDB overlay), latency-split.
    cold_basic_fast: AtomicU64,
    cold_basic_slow: AtomicU64,
    cold_basic_slow_ns: AtomicU64,
    basic_warm_hits: AtomicU64,
    cold_code_slow: AtomicU64,
    cold_code_slow_ns: AtomicU64,
    cold_storage_fast: AtomicU64,
    cold_storage_slow: AtomicU64,
    cold_storage_slow_ns: AtomicU64,
    cold_block_hash: AtomicU64,
    // Per-block handle build.
    handle_builds: AtomicU64,
    handle_build_ns: AtomicU64,
    // Completed per-candidate sims.
    sim_calls: AtomicU64,
    sim_total_ns: AtomicU64,
    // The epoch every counter above belongs to. Even between resets, odd while
    // a reset zeroes the counters (the seqlock `snapshot` validates against).
    epoch: AtomicU64,
    // The reset writer's lock: [reset] is the seqlock's single writer, and this
    // is what makes it one.
    //
    // Two unserialized resets interleave their epoch flips with their counter
    // stores: the epoch reads even while one writer is still zeroing, so a
    // [snapshot] that accepts that epoch assembles a sample from two writer
    // states — half the counters zeroed, half still carrying the previous
    // epoch's totals.
    reset_writer: Mutex<()>,
}

impl SimMetrics {
    /// A fresh zeroed counter set in the initial epoch.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            cold_basic_fast: AtomicU64::new(0),
            cold_basic_slow: AtomicU64::new(0),
            cold_basic_slow_ns: AtomicU64::new(0),
            basic_warm_hits: AtomicU64::new(0),
            cold_code_slow: AtomicU64::new(0),
            cold_code_slow_ns: AtomicU64::new(0),
            cold_storage_fast: AtomicU64::new(0),
            cold_storage_slow: AtomicU64::new(0),
            cold_storage_slow_ns: AtomicU64::new(0),
            cold_block_hash: AtomicU64::new(0),
            handle_builds: AtomicU64::new(0),
            handle_build_ns: AtomicU64::new(0),
            sim_calls: AtomicU64::new(0),
            sim_total_ns: AtomicU64::new(0),
            epoch: AtomicU64::new(0),
            reset_writer: Mutex::new(()),
        }
    }

    /// Record one `basic` forward (underlying call latency).
    pub fn record_basic(&self, dur: Duration) {
        if dur >= SLOW_FETCH_THRESHOLD {
            self.cold_basic_slow.fetch_add(1, Ordering::Relaxed);
            self.cold_basic_slow_ns.fetch_add(
                u64::try_from(dur.as_nanos()).unwrap_or(u64::MAX),
                Ordering::Relaxed,
            );
        } else {
            self.cold_basic_fast.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Record one `basic` served by the cross-block warm cache (reuse signal).
    pub fn record_basic_warm_hit(&self) {
        self.basic_warm_hits.fetch_add(1, Ordering::Relaxed);
    }

    /// Record one `code_by_hash` forward.
    pub fn record_code(&self, dur: Duration) {
        if dur >= SLOW_FETCH_THRESHOLD {
            self.cold_code_slow.fetch_add(1, Ordering::Relaxed);
            self.cold_code_slow_ns.fetch_add(
                u64::try_from(dur.as_nanos()).unwrap_or(u64::MAX),
                Ordering::Relaxed,
            );
        }
    }

    /// Record one `storage` forward (always reaches the underlying `Db`).
    pub fn record_storage(&self, dur: Duration) {
        if dur >= SLOW_FETCH_THRESHOLD {
            self.cold_storage_slow.fetch_add(1, Ordering::Relaxed);
            self.cold_storage_slow_ns.fetch_add(
                u64::try_from(dur.as_nanos()).unwrap_or(u64::MAX),
                Ordering::Relaxed,
            );
        } else {
            self.cold_storage_fast.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Record one `block_hash` forward.
    pub fn record_block_hash(&self) {
        self.cold_block_hash.fetch_add(1, Ordering::Relaxed);
    }

    /// Record one `Evm2BlockSimHandle` build.
    pub fn record_handle_build(&self, dur: Duration) {
        self.handle_builds.fetch_add(1, Ordering::Relaxed);
        self.handle_build_ns.fetch_add(
            u64::try_from(dur.as_nanos()).unwrap_or(u64::MAX),
            Ordering::Relaxed,
        );
    }

    /// Record one completed per-candidate sim.
    pub fn record_sim(&self, total: Duration) {
        self.sim_calls.fetch_add(1, Ordering::Relaxed);
        self.sim_total_ns.fetch_add(
            u64::try_from(total.as_nanos()).unwrap_or(u64::MAX),
            Ordering::Relaxed,
        );
    }

    /// Read every counter, tagged with the epoch it belongs to.
    ///
    /// The epoch is read before and after the counters (a seqlock): a [reset]
    /// landing mid-read moves it, and the read retries rather than tagging one
    /// epoch's number with the other epoch's counters.
    #[must_use]
    pub fn snapshot(&self) -> SimLabSnapshot {
        loop {
            let epoch = self.epoch.load(Ordering::Acquire);
            if !epoch.is_multiple_of(2) {
                // A reset is zeroing the counters: they belong to no epoch yet.
                continue;
            }
            let sample = SimLabSnapshot {
                epoch,
                cold_basic_fast: self.cold_basic_fast.load(Ordering::Relaxed),
                cold_basic_slow: self.cold_basic_slow.load(Ordering::Relaxed),
                cold_basic_slow_ns: self.cold_basic_slow_ns.load(Ordering::Relaxed),
                basic_warm_hits: self.basic_warm_hits.load(Ordering::Relaxed),
                cold_code_slow: self.cold_code_slow.load(Ordering::Relaxed),
                cold_code_slow_ns: self.cold_code_slow_ns.load(Ordering::Relaxed),
                cold_storage_fast: self.cold_storage_fast.load(Ordering::Relaxed),
                cold_storage_slow: self.cold_storage_slow.load(Ordering::Relaxed),
                cold_storage_slow_ns: self.cold_storage_slow_ns.load(Ordering::Relaxed),
                cold_block_hash: self.cold_block_hash.load(Ordering::Relaxed),
                handle_builds: self.handle_builds.load(Ordering::Relaxed),
                handle_build_ns: self.handle_build_ns.load(Ordering::Relaxed),
                sim_calls: self.sim_calls.load(Ordering::Relaxed),
                sim_total_ns: self.sim_total_ns.load(Ordering::Relaxed),
            };
            if self.epoch.load(Ordering::Acquire) == epoch {
                return sample;
            }
        }
    }

    /// Zero every counter through `store` — the seam a test uses to hold a reset
    /// mid-flight.
    fn zero_counters(&self, store: impl Fn(&AtomicU64)) {
        for counter in [
            &self.cold_basic_fast,
            &self.cold_basic_slow,
            &self.cold_basic_slow_ns,
            &self.basic_warm_hits,
            &self.cold_code_slow,
            &self.cold_code_slow_ns,
            &self.cold_storage_fast,
            &self.cold_storage_slow,
            &self.cold_storage_slow_ns,
            &self.cold_block_hash,
            &self.handle_builds,
            &self.handle_build_ns,
            &self.sim_calls,
            &self.sim_total_ns,
        ] {
            store(counter);
        }
    }

    /// The reset body: the writer lock brackets both epoch flips and the
    /// zeroing, so the epoch can never read even while a store from another
    /// writer is still in flight.
    fn reset_through(&self, store: impl Fn(&AtomicU64)) -> u64 {
        let _writer = self
            .reset_writer
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        self.epoch.fetch_add(1, Ordering::AcqRel); // odd: counters being zeroed
        self.zero_counters(store);
        self.epoch.fetch_add(1, Ordering::AcqRel) + 1
    }

    /// Bring every counter back to zero and open the next epoch, returning its
    /// number.
    ///
    /// The epoch bump is what tells a later [delta] that the interval crossing
    /// this point has no measurement, so a reset cannot surface as the zero a
    /// saturating subtraction invents. It brackets the zeroing (odd while that
    /// is in flight), which is what [snapshot]'s retry watches for — and the
    /// writer lock makes that bracket a true single-writer window, so the even
    /// epoch a sampler accepts always describes one complete counter set.
    #[must_use]
    pub fn reset(&self) -> u64 {
        self.reset_through(|counter| counter.store(0, Ordering::Relaxed))
    }
}

/// The process-wide counter set production records into.
static PROCESS: SimMetrics = SimMetrics::new();

/// Point-in-time copy of every lab counter, tagged with the epoch it was taken
/// in.
#[derive(Debug, Clone, Copy, Default)]
pub struct SimLabSnapshot {
    /// The counter epoch this sample belongs to ([reset] opens the next one).
    /// The delta of two different epochs names no interval.
    pub epoch: u64,
    pub cold_basic_fast: u64,
    pub cold_basic_slow: u64,
    pub cold_basic_slow_ns: u64,
    pub basic_warm_hits: u64,
    pub cold_code_slow: u64,
    pub cold_code_slow_ns: u64,
    pub cold_storage_fast: u64,
    pub cold_storage_slow: u64,
    pub cold_storage_slow_ns: u64,
    pub cold_block_hash: u64,
    pub handle_builds: u64,
    pub handle_build_ns: u64,
    pub sim_calls: u64,
    pub sim_total_ns: u64,
}

/// Record one `basic` forward (underlying call latency).
pub fn record_basic(dur: Duration) {
    PROCESS.record_basic(dur);
}

/// Record one `basic` served by the cross-block warm cache (reuse signal).
pub fn record_basic_warm_hit() {
    PROCESS.record_basic_warm_hit();
}

/// Record one `code_by_hash` forward.
pub fn record_code(dur: Duration) {
    PROCESS.record_code(dur);
}

/// Record one `storage` forward (always reaches the underlying `Db`).
pub fn record_storage(dur: Duration) {
    PROCESS.record_storage(dur);
}

/// Record one `block_hash` forward.
pub fn record_block_hash() {
    PROCESS.record_block_hash();
}

/// Record one `Evm2BlockSimHandle` build.
pub fn record_handle_build(dur: Duration) {
    PROCESS.record_handle_build(dur);
}

/// Mint the identifier ONE fan-out carries across the rows it emits.
///
/// Process-global and monotonic: a fan-out is a per-dispatch unit of work, not a
/// per-block one, so the identifier is minted where the fan-out starts and rides
/// every seam it reaches — the storage selection, the prefetch batch, the
/// `[sim]` delta summary, and each candidate's `fanout-trace` row. Starting at 1
/// keeps `0` free to mean "unattributed" for a trace row emitted outside any
/// fan-out (the inline hook re-quote arm).
pub fn next_fanout_id() -> u64 {
    FANOUT_IDS.fetch_add(1, Ordering::Relaxed)
}

/// Record one completed per-candidate sim.
pub fn record_sim(total: Duration) {
    PROCESS.record_sim(total);
}

/// Read every process counter, tagged with the epoch it belongs to.
#[must_use]
pub fn snapshot() -> SimLabSnapshot {
    PROCESS.snapshot()
}

/// Bring every process counter back to zero and open the next epoch, returning
/// its number.
#[must_use]
pub fn reset() -> u64 {
    PROCESS.reset()
}

/// Per-field delta between two snapshots of one epoch, or `None` when they
/// straddle a reset.
///
/// The epoch is compared ONCE for the whole sample: a reset invalidates every
/// field at the same instant, so measuring the fields it did not touch while
/// zeroing the ones it did would claim an interval the sample does not have. A
/// counter that went backwards inside one epoch is the same failure one level
/// down (a zeroing that skipped [reset]), so it too yields `None`.
#[must_use]
pub fn delta(after: SimLabSnapshot, before: SimLabSnapshot) -> Option<SimLabSnapshot> {
    if after.epoch != before.epoch {
        return None;
    }
    macro_rules! d {
        ($f:ident) => {
            after.$f.checked_sub(before.$f)?
        };
    }
    Some(SimLabSnapshot {
        epoch: after.epoch,
        cold_basic_fast: d!(cold_basic_fast),
        cold_basic_slow: d!(cold_basic_slow),
        cold_basic_slow_ns: d!(cold_basic_slow_ns),
        basic_warm_hits: d!(basic_warm_hits),
        cold_code_slow: d!(cold_code_slow),
        cold_code_slow_ns: d!(cold_code_slow_ns),
        cold_storage_fast: d!(cold_storage_fast),
        cold_storage_slow: d!(cold_storage_slow),
        cold_storage_slow_ns: d!(cold_storage_slow_ns),
        cold_block_hash: d!(cold_block_hash),
        handle_builds: d!(handle_builds),
        handle_build_ns: d!(handle_build_ns),
        sim_calls: d!(sim_calls),
        sim_total_ns: d!(sim_total_ns),
    })
}

/// Aggregate SLOW (>=100 µs, RPC-reached) forward nanoseconds across kinds.
#[must_use]
pub fn slow_total_ns(d: &SimLabSnapshot) -> u64 {
    d.cold_basic_slow_ns + d.cold_code_slow_ns + d.cold_storage_slow_ns
}

/// One grep-able lab line for a fan-out's delta.
///
/// `fanout` is that fan-out's own identifier ([`next_fanout_id`]), rendered as a
/// trailing `fanout=<n>` field so a capture can join this row to the same
/// fan-out's storage-selection row, its prefetch row, and its candidates' trace
/// rows. Append-only: every pre-existing field keeps its name and position, so a
/// reader that ignores the new one parses an old capture and a new one alike.
#[must_use]
pub fn format_delta(d: &SimLabSnapshot, candidates: usize, fanout: u64) -> String {
    format!(
        "cands={candidates} sims={} sim_ms={} builds={} build_ms={} \
         cold: b_fast={} b_slow={} b_ms={} code={} c_ms={} s_fast={} s_slow={} s_ms={} \
         bh={} warm_basic_hits={} slow_ms={} fanout={fanout}",
        d.sim_calls,
        d.sim_total_ns / 1_000_000,
        d.handle_builds,
        d.handle_build_ns / 1_000_000,
        d.cold_basic_fast,
        d.cold_basic_slow,
        d.cold_basic_slow_ns / 1_000_000,
        d.cold_code_slow,
        d.cold_code_slow_ns / 1_000_000,
        d.cold_storage_fast,
        d.cold_storage_slow,
        d.cold_storage_slow_ns / 1_000_000,
        d.cold_block_hash,
        d.basic_warm_hits,
        slow_total_ns(d) / 1_000_000,
    )
}

/// The fan-out line for an interval a counter reset invalidated: the join keys,
/// then the reset marker in place of every counter field.
///
/// A reset makes the line's measurement absent, so the row keeps the fan-out
/// identity a capture joins on and states why no numbers follow, instead of
/// printing the zeroes a masked subtraction would report.
#[must_use]
pub fn format_reset(candidates: usize, fanout: u64) -> String {
    format!("cands={candidates} delta=reset fanout={fanout}")
}

/// Wall-clock helper for the instrumented call sites.
#[must_use]
pub fn timed<T>(f: impl FnOnce() -> T) -> (T, Duration) {
    let started = Instant::now();
    (f(), started.elapsed())
}

#[expect(clippy::expect_used)] // the sample's absence is what the test names, not a fixture
#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    /// Every counter a delta reports, by name: a reset has to leave ALL of them
    /// unmeasured, so the test names the whole set rather than one field.
    fn fields(sample: &SimLabSnapshot) -> [(&'static str, u64); 14] {
        [
            ("cold_basic_fast", sample.cold_basic_fast),
            ("cold_basic_slow", sample.cold_basic_slow),
            ("cold_basic_slow_ns", sample.cold_basic_slow_ns),
            ("basic_warm_hits", sample.basic_warm_hits),
            ("cold_code_slow", sample.cold_code_slow),
            ("cold_code_slow_ns", sample.cold_code_slow_ns),
            ("cold_storage_fast", sample.cold_storage_fast),
            ("cold_storage_slow", sample.cold_storage_slow),
            ("cold_storage_slow_ns", sample.cold_storage_slow_ns),
            ("cold_block_hash", sample.cold_block_hash),
            ("handle_builds", sample.handle_builds),
            ("handle_build_ns", sample.handle_build_ns),
            ("sim_calls", sample.sim_calls),
            ("sim_total_ns", sample.sim_total_ns),
        ]
    }

    /// Moves every counter once, so a delta has a non-zero value for every
    /// name [`fields`] lists.
    fn move_every_counter(metrics: &SimMetrics) {
        metrics.record_basic(Duration::from_micros(1));
        metrics.record_basic(Duration::from_millis(1));
        metrics.record_basic_warm_hit();
        metrics.record_code(Duration::from_millis(1));
        metrics.record_storage(Duration::from_micros(1));
        metrics.record_storage(Duration::from_millis(1));
        metrics.record_block_hash();
        metrics.record_handle_build(Duration::from_millis(1));
        metrics.record_sim(Duration::from_millis(1));
    }

    /// A reset is the seqlock's only writer: a second reset cannot interleave
    /// with the first, and no snapshot is ever assembled from a half-zeroed
    /// counter set.
    #[test]
    fn concurrent_resets_serialize_and_no_snapshot_is_mixed() {
        let metrics = Arc::new(SimMetrics::new());
        move_every_counter(&metrics);
        let base = metrics.snapshot().epoch;

        // The first writer pauses mid-zeroing (the store seam), so the test can
        // ask what a sampler and a second reset do while the epoch is odd.
        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let pause = std::sync::atomic::AtomicBool::new(true);
        let writer_metrics = Arc::clone(&metrics);
        let first_writer = std::thread::spawn(move || {
            let held_tx = std::sync::Mutex::new(held_tx);
            let release_rx = std::sync::Mutex::new(release_rx);
            writer_metrics.reset_through(move |counter| {
                if pause.swap(false, Ordering::SeqCst) {
                    held_tx
                        .lock()
                        .expect("the pause signal is never poisoned")
                        .send(())
                        .expect("the test is still listening");
                    release_rx
                        .lock()
                        .expect("the release channel is never poisoned")
                        .recv()
                        .expect("the test releases the writer");
                }
                counter.store(0, Ordering::Relaxed);
            })
        });
        held_rx.recv().expect("the writer pauses mid-reset");
        assert!(
            metrics.epoch.load(Ordering::Acquire) % 2 == 1,
            "the writer's epoch is visibly odd mid-reset"
        );
        assert!(
            metrics.reset_writer.try_lock().is_err(),
            "the single-writer lock is held for the whole reset"
        );

        // A sampler must not return while the writer's epoch is odd: a sample
        // that accepted the odd epoch would carry an odd tag and fail the
        // even-epoch assertion below.
        let (sample_tx, sample_rx) = std::sync::mpsc::channel();
        let sampler_metrics = Arc::clone(&metrics);
        std::thread::spawn(move || {
            let _ = sample_tx.send(sampler_metrics.snapshot());
        });
        // A second reset waits on the writer lock, so its epoch opens after the
        // first one's.
        let (second_tx, second_rx) = std::sync::mpsc::channel();
        let resetter_metrics = Arc::clone(&metrics);
        std::thread::spawn(move || {
            let _ = second_tx.send(resetter_metrics.reset());
        });

        release_tx.send(()).expect("the writer is still paused");
        let first = first_writer.join().expect("the first writer completes");
        let second = second_rx.recv().expect("the second reset completes");
        let sample = sample_rx
            .recv()
            .expect("the sampler completes once the epoch is even again");

        // Serialized: two even epochs, the second opening after the first.
        assert!(
            first.is_multiple_of(2) && second.is_multiple_of(2),
            "both resets return an even epoch: {first} then {second}"
        );
        assert!(
            first > base && second > first,
            "the second reset opens the later epoch: base {base}, first {first}, second {second}"
        );
        // The sample is ONE complete counter set — every counter zero — rather
        // than a mixture of the two writer states.
        assert!(
            sample.epoch.is_multiple_of(2),
            "the sampler accepts only an even epoch: {}",
            sample.epoch
        );
        assert!(
            sample.epoch >= first,
            "the sample belongs to an epoch a reset opened ({} vs {first})",
            sample.epoch
        );
        for (name, value) in fields(&sample) {
            assert_eq!(value, 0, "{name} is zero in a post-reset sample");
        }

        let settled = metrics.snapshot();
        for (name, value) in fields(&settled) {
            assert_eq!(value, 0, "{name} stays zero after both resets");
        }
    }

    /// A reset between two samples leaves the interval unmeasured: the delta is
    /// absent, never the zeros a saturating subtraction reports for every field
    /// the reset rewound.
    #[test]
    fn a_reset_between_two_samples_is_absent_for_every_field_not_zero() {
        let metrics = SimMetrics::new();
        let before = metrics.snapshot();
        move_every_counter(&metrics);
        let measured =
            delta(metrics.snapshot(), before).expect("one epoch: the interval is measured");
        for (name, value) in fields(&measured) {
            assert!(value > 0, "{name} moved inside the measured interval");
        }

        let opened = metrics.reset();
        let after = metrics.snapshot();
        assert_eq!(
            after.epoch, opened,
            "the sample is tagged with the epoch the reset opened"
        );
        for (name, value) in fields(&after) {
            assert_eq!(value, 0, "{name} restarts at zero with the new epoch");
        }
        assert!(
            delta(after, before).is_none(),
            "a reset between the samples names no interval: absent, not zero, for every field above"
        );

        move_every_counter(&metrics);
        let next = delta(metrics.snapshot(), after).expect("the fresh epoch measures again");
        for (name, value) in fields(&next) {
            assert!(value > 0, "{name} moves in the epoch the reset opened");
        }
    }
}
