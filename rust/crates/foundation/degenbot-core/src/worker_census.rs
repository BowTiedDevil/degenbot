//! Worker census registry (observability surface of the
//! ADR-042 role-switching fleet, section 7).
//!
//! Every execution resource — a tokio runtime, a worker seat pool, a semaphore
//! capacity, a sidecar/drainer thread — SELF-REGISTERS one census entry
//! (id, kind, worker count, OS thread-name pattern, sizing rule) into one
//! process-wide table:
//!
//! - [`snapshot`] is the table (sorted, stable `resource` ids usable as the
//!   `resource` label of the `degenbot_worker_census{resource=...}` gauge,
//!   exported by `degenbot-bot::instruments` via the hook installed at
//!   metrics init);
//! - [`emit_boot_table`] fires the one structured `info!` boot line with
//!   the full table (called by the drivers' boot prelude — NOT by a
//!   one-shot command's sink boot, see degenbot-cli);
//! - registrations AFTER the boot dump each emit their own structured
//!   `info!` line, so lazily-booted resources are visible in the log too.
//!
//! # Lesson: distinct thread names
//!
//! Two concurrent multi-thread tokio runtimes must never share a thread
//! name: a dump must stay attributable to the runtime that owns the thread.
//! Spawn sites name their threads with the census-declared pattern (e.g.
//! `degenbot-io-rt-{n}`) and REGISTER here.
//! The solve-fleet naming (`degenbot-solve-*`) and the hotpath
//! profiler-owned `hp-*` threads are untouched by this registry.
//!
//! # Registration is gate-enforced
//!
//! **Every production spawn site registers.** Any `thread::Builder::new`, a bare
//! `thread::spawn`, a `tokio::runtime::Builder` (a solve executor), or a capacity
//! constant that bounds concurrent execution MUST register here via [`register`]: an
//! unregistered thread is invisible to the gauge, the boot dump, and the /proc
//! comm cross-check.
//!
//! The rule is mechanical, not documentary. `just check-worker-census-spawn`
//! (`scripts/hooks/worker_census_spawn_gate.py`, docs/gates.md section 3) scans
//! the production sources under `rust/crates` for the spawn shapes and requires
//! each site to sit in a function that registers — directly, or through a helper
//! in the same file (the [`crate::pubsub_runtime::OwnedPubsubRuntime`] shape) — or
//! to be listed in `scripts/hooks/worker-census-spawn-inventory.txt` under a
//! written reason. That inventory is the reviewed exception list (production
//! spawners whose census row is registered a frame above them, and the shipped
//! one-shot witness threads of the GIL diagnostic seams), and it is a ratchet: it
//! grows only with a reviewed reason.
//!
//! Test code is out of that gate's scope by design: a `tests/` target, a
//! `cfg(test)` region and the files such a region declares spawn threads no
//! reader sees — a test process exports no gauge, dumps no boot table, and is
//! never the process the /proc comm cross-check reads — and a `cfg(test)`
//! registration would upsert the one process-global table a sibling production
//! assertion in the same binary reads. A feature-gated module is not test code:
//! `#[cfg(feature = "auto-initialize")] pub mod test_gil` ships, so its sites are
//! reviewed like any other.
//!
//! [`REGISTERED_RESOURCE_IDS`] is the closed set of `resource` ids the metric and
//! the boot dump may carry. A named test pins it against the tree's registration
//! sites in both directions, so a phantom id and an undeclared one both fail. The
//! two pubsub ids are in it once each:
//! [`crate::pubsub_runtime::OwnedPubsubRuntime`] publishes them with the LIVE
//! instance count.
//!
//! # Fleet roles
//!
//! The `degenbot-workers` fleet (ADR-042) registers ITS worker slots with
//! role labels through the same [`register`] entry point: its boot census
//! walks the active `WorkerRole` set and hands each role's resource, kind,
//! thread name and sizing strings plus the boot plan's binding label. The
//! registration API is label-driven, not enum-driven, so fleet roles need no
//! change here.

use parking_lot::Mutex;
use std::sync::{LazyLock, OnceLock};

/// One execution resource: a pool/runtime/capacity owning concurrent work.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerCensusEntry {
    /// Stable, low-cardinality resource id — the `resource` metric label.
    /// Must be a member of [`REGISTERED_RESOURCE_IDS`] (the metric cardinality
    /// rule); reuse an id already there instead of minting a near-duplicate.
    pub resource: &'static str,
    /// What kind of execution resource this is (fleet `kind` label surface).
    pub kind: &'static str,
    /// Worker / slot count. For burst resources: the sustained cap enforced
    /// by the pacer (the `sizing` text documents the burst behavior).
    pub count: usize,
    /// OS thread-name pattern (`{n}` = pool index, `{pid}` = path id).
    /// `n/a (hoisted capacity)` for capacities that own no thread.
    pub thread_name: &'static str,
    /// Sizing rule in words: what derives the count and which override wins.
    pub sizing: &'static str,
    /// How this row's work binds to host threads (the closed vocabulary in
    /// `docs/architecture/worker-fleet.md` section 13): `pinned` = dedicated
    /// thread(s) owned by the row (the fleet's pinned-binding seats;
    /// single-purpose infra threads), `shared` = threads shared across
    /// concerns (the ambient I/O runtime, runtime pools), `logical` = a
    /// lane/capacity with no thread of its own (hoisted capacities, registry
    /// probes; the fleet roles become logical lanes under the serial
    /// binding).
    pub binding: &'static str,
}

/// The closed set of `resource` ids a production process may publish — the
/// cardinality contract for the `resource` label of
/// `degenbot_worker_census{resource=...}`.
///
/// Sorted, one row per id. A new execution resource adds its id in the same change
/// that registers it; a `cfg(test)`-only registration stays out (a test row
/// reaches a test binary's table, never a production scrape) and is named for what
/// it is — `census-*` or `*_test`.
pub const REGISTERED_RESOURCE_IDS: &[&str] = &[
    "cli_progress_heartbeat",
    "cli_sigint_listener",
    "fleet_merge_slots",
    "fleet_pool_state_updater_slots",
    "fleet_registrar_slots",
    "fleet_resolve_slots",
    "fleet_simdriver_slots",
    "fleet_solver_slots",
    "fleet_submitter_slots",
    "fleet_verifier_slots",
    "fork_pubsub_workers",
    "gil_probe",
    "hosted_pubsub_workers",
    "inline_sim_runtime_workers",
    "io_runtime_workers",
    "metrics_scrape",
    "rust_log_drainer",
];

/// One census owner: the table, boot-dump latch, and first-install export
/// hook travel together so tests can exercise the contract on a private
/// instance without mutating the process-global registry. A `FleetHost` can
/// boot against an isolated instance through its census-injected constructor.
pub struct WorkerCensus {
    table: Mutex<Vec<WorkerCensusEntry>>,
    boot_dumped: OnceLock<()>,
    export_hook: OnceLock<fn(&[WorkerCensusEntry])>,
}

impl WorkerCensus {
    /// A fresh, empty registry owned by the caller.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            table: Mutex::new(Vec::new()),
            boot_dumped: OnceLock::new(),
            export_hook: OnceLock::new(),
        }
    }

    fn set_export_hook(&self, hook: fn(&[WorkerCensusEntry])) {
        let _ = self.export_hook.set(hook);
    }

    fn emit_boot_table(&self) {
        let table = self.snapshot();
        self.boot_dumped.get_or_init(|| {
            crate::op_info!(domain = pump, entries = ?table,
                "boot table full",
            );
        });
    }

    /// Register (or update) this registry's entry for `entry.resource`.
    pub fn register(&self, entry: WorkerCensusEntry) {
        let late = self.boot_dumped.get().is_some();
        // Copy the logging fields out before the move into the table.
        let announced = (entry.resource, entry.count, entry.thread_name, entry.sizing);
        {
            let mut table = self.table.lock();
            match table.iter_mut().find(|e| e.resource == entry.resource) {
                Some(slot) => *slot = entry,
                None => table.push(entry),
            }
            table.sort_by(|a, b| a.resource.cmp(b.resource));
        }
        if late {
            crate::op_info!(
                domain = pump,
                resource = announced.0,
                count = announced.1,
                thread_name = announced.2,
                sizing = announced.3,
                "registered after boot dump — new spawn site must register",
            );
        }
        if let Some(hook) = self.export_hook.get() {
            hook(&self.snapshot());
        }
    }

    /// Sorted table snapshot of this registry.
    #[must_use]
    pub fn snapshot(&self) -> Vec<WorkerCensusEntry> {
        self.table.lock().clone()
    }
}

impl Default for WorkerCensus {
    fn default() -> Self {
        Self::new()
    }
}

static CENSUS: LazyLock<WorkerCensus> = LazyLock::new(WorkerCensus::new);

/// The process-global census registry.
#[must_use]
pub fn global() -> &'static WorkerCensus {
    &CENSUS
}

/// Install the metric exporter (called by degenbot-bot at metrics init,
/// before any registration site runs). Idempotent; the first installation
/// wins — a fleet crate must EXPORT through the bot layer, not replace it.
pub fn set_export_hook(hook: fn(&[WorkerCensusEntry])) {
    CENSUS.set_export_hook(hook);
}

/// Publish the full table as the ONE structured `info!` boot line and arm
/// the late-registration notice. Called once by the drivers' boot prelude
/// (degenbot-python pyinit) after the eager registrations.
pub fn emit_boot_table() {
    CENSUS.emit_boot_table();
}

/// Register (or update) this process's census entry for `resource`.
/// Cheap: one short, unpoisoned mutex section over a handful of rows,
/// called once per resource init (idempotent upsert, so
/// lazily-initialized sites may call it unconditionally). Fires the
/// export hook after the upsert; a registration arriving AFTER the boot
/// dump emits its own structured `info!` line, so a lazily-booted resource is
/// visible in the log too.
pub fn register(entry: WorkerCensusEntry) {
    CENSUS.register(entry);
}

/// Sorted table snapshot (metric export + boot dump + tests).
#[must_use]
pub fn snapshot() -> Vec<WorkerCensusEntry> {
    CENSUS.snapshot()
}

#[cfg(test)]
#[expect(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn probe(n: usize, name: &str) -> WorkerCensusEntry {
        WorkerCensusEntry {
            resource: Box::leak(format!("census-probe-{n}").into_boxed_str()),
            kind: "test resource",
            count: n + 1,
            thread_name: Box::leak(name.to_string().into_boxed_str()),
            sizing: "test sizing rule",
            binding: "logical",
        }
    }

    #[test]
    fn register_upserts_by_resource_and_snapshot_is_sorted() {
        let census = WorkerCensus::new();
        let a = probe(1, "census-probe-a-{n}");
        let b = probe(2, "census-probe-b-{n}");
        census.register(a.clone());
        // Upsert: same id, new count.
        let mut updated = a.clone();
        updated.count = 7;
        census.register(updated.clone());
        census.register(b);

        let snap = census.snapshot();
        let ra = snap
            .iter()
            .find(|e| e.resource == "census-probe-1")
            .expect("probe-1 registered");
        assert_eq!(
            ra.count, 7,
            "re-registering an id must UPSERT, not duplicate"
        );
        assert_eq!(
            snap.iter()
                .filter(|e| e.resource == "census-probe-1")
                .count(),
            1,
            "duplicate ids must not double-count in the census"
        );
        let rb = snap
            .iter()
            .find(|e| e.resource == "census-probe-2")
            .expect("probe-2 registered");

        // Sorted, stable: ids order before later-added resources.
        let idx = |id: &str| snap.iter().position(|e| e.resource == id).unwrap();
        assert!(
            idx("census-probe-1") < idx("census-probe-2"),
            "snapshot must be sorted by resource id"
        );
        assert_eq!(ra.thread_name, "census-probe-a-{n}");
        assert_eq!(rb.count, 3);
    }

    #[test]
    fn export_hook_fires_on_registration_with_full_snapshot() {
        static FIRES: AtomicUsize = AtomicUsize::new(0);
        static LAST_LEN: AtomicUsize = AtomicUsize::new(0);
        fn counting_hook(entries: &[WorkerCensusEntry]) {
            FIRES.fetch_add(1, Ordering::SeqCst);
            LAST_LEN.store(entries.len(), Ordering::SeqCst);
        }
        // First installation wins (single set per process by design).
        let census = WorkerCensus::new();
        census.set_export_hook(counting_hook);
        let before = FIRES.load(Ordering::SeqCst);
        census.register(probe(3, "census-probe-hook"));
        assert!(
            FIRES.load(Ordering::SeqCst) > before,
            "each registration must re-fire the export hook"
        );
        let len = LAST_LEN.load(Ordering::SeqCst);
        assert!(
            len >= 1,
            "hook must receive the FULL snapshot, not the entry"
        );
        assert!(
            census
                .snapshot()
                .iter()
                .any(|e| e.resource == "census-probe-3"),
            "hook-fired snapshot must contain the new resource"
        );
    }

    // ---- boot dump (the one structured info! line) ----

    /// Mirror of the [cpu-budget] recording-subscriber probe: asserts the
    /// boot line without a tracing-subscriber dependency in this leaf crate.
    struct RecordingSubscriber(std::sync::Mutex<String>);

    struct LogLineVisitor<'a>(&'a mut String);

    impl tracing_core::field::Visit for LogLineVisitor<'_> {
        fn record_debug(
            &mut self,
            field: &tracing_core::field::Field,
            value: &dyn std::fmt::Debug,
        ) {
            std::fmt::write(self.0, format_args!("{}={:?} ", field.name(), value)).ok();
        }
    }

    impl tracing_core::Subscriber for RecordingSubscriber {
        fn enabled(&self, _: &tracing_core::Metadata<'_>) -> bool {
            true
        }
        fn new_span(&self, _: &tracing_core::span::Attributes<'_>) -> tracing_core::span::Id {
            tracing_core::span::Id::from_u64(1)
        }
        fn record(&self, _: &tracing_core::span::Id, _: &tracing_core::span::Record<'_>) {}
        fn enter(&self, _: &tracing_core::span::Id) {}
        fn exit(&self, _: &tracing_core::span::Id) {}
        fn record_follows_from(&self, _: &tracing_core::span::Id, _: &tracing_core::span::Id) {}
        fn event(&self, event: &tracing_core::event::Event<'_>) {
            let mut buf = String::new();
            event.record(&mut LogLineVisitor(&mut buf));
            if let Ok(mut s) = self.0.lock() {
                s.push_str(&buf);
            }
        }
    }

    #[test]
    fn boot_table_emits_one_info_line_with_the_full_table() {
        let census = WorkerCensus::new();
        census.register(probe(4, "census-probe-boot"));
        let rec = std::sync::Arc::new(RecordingSubscriber(std::sync::Mutex::new(String::new())));
        let sunk = std::sync::Arc::clone(&rec);
        tracing::subscriber::with_default(sunk, || census.emit_boot_table());
        let logged = rec.0.lock().unwrap().clone();
        // The area is derived from the target, not carried in the message
        // (ADR-043 section 7) - the table itself must stay intact.
        assert!(
            !logged.contains("[worker-census]"),
            "tag left in message: {logged}"
        );
        assert!(
            logged.contains("census-probe-boot"),
            "boot table missing the registered resource: {logged}"
        );
    }

    // ---- /proc comm histogram cross-check (the live dry-run acceptance) ----

    /// The dry-run acceptance ("the /proc/<pid>/task comm histogram
    /// census-matches the metric") as an executable process-level check:
    /// spawn REAL threads carrying the census-declared thread-name pattern,
    /// read `/proc/self/task/*/comm`, build the histogram, and match it
    /// against the registered census. Documented manual cross-check on a
    /// live bot: contrast the `degenbot_worker_census` rows on the /metrics
    /// scrape against `for t in /proc/<pid>/task/*; do cat $t/comm; done |
    /// sort | uniq -c` (15-char comm truncation: compare on the census
    /// `thread_name` prefix).
    #[test]
    fn comm_histogram_census_matches_registry() {
        const THREAD_NAME: &str = "census-comm-probe";
        // Kernel `comm` holds at most 15 bytes (TASK_COMM_LEN - 1): the
        // cross-check compares the census thread_name on the same form.
        const COMM_MAX: usize = 15;
        let census = WorkerCensus::new();
        census.register(WorkerCensusEntry {
            resource: Box::leak("census-probe-comm".to_string().into_boxed_str()),
            kind: "comm-probe threads",
            count: 3,
            thread_name: THREAD_NAME,
            sizing: "test: exactly 3 threads",
            binding: "pinned",
        });

        let comm = &THREAD_NAME[..THREAD_NAME.len().min(COMM_MAX)];
        let (tid_tx, tid_rx) = std::sync::mpsc::channel();
        std::thread::scope(|s| {
            let parked = std::sync::Arc::new(std::sync::Barrier::new(4));
            for _ in 0..3 {
                let parked = std::sync::Arc::clone(&parked);
                let tid_tx = tid_tx.clone();
                std::thread::Builder::new()
                    .name(THREAD_NAME.to_string())
                    .spawn_scoped(s, move || {
                        let tid = std::fs::read_link("/proc/thread-self")
                            .ok()
                            .and_then(|p| p.file_name().map(std::ffi::OsString::from))
                            .expect("thread-self resolves to its task directory");
                        tid_tx.send(tid).expect("parent receives every probe tid");
                        parked.wait();
                        // Held: the parent reads /proc while every probe lives.
                        parked.wait();
                    })
                    .expect("comm-probe thread spawn");
            }
            drop(tid_tx);
            parked.wait();

            // Each probe signals its own OS tid from inside the running task,
            // so its /proc entry already exists; no wall-clock settle retry.
            // Read exactly one tid per probe: the probe threads still hold
            // their sender clones while parked on the barrier, so waiting for
            // channel closure would deadlock.
            let tids: Vec<std::ffi::OsString> = (0..3)
                .map(|_| tid_rx.recv().expect("probe reports its OS tid"))
                .collect();
            assert_eq!(tids.len(), 3, "three probe tasks must report their tids");
            let mut histogram = std::collections::BTreeMap::new();
            for task in std::fs::read_dir("/proc/self/task")
                .expect("task dir is present on linux")
                .flatten()
            {
                if let Ok(comm) = std::fs::read_to_string(task.path().join("comm")) {
                    *histogram.entry(comm.trim().to_string()).or_insert(0_u64) += 1;
                }
            }
            let observed = histogram.get(comm).copied().unwrap_or(0);
            let registered = census
                .snapshot()
                .into_iter()
                .find(|e| e.resource == "census-probe-comm")
                .expect("comm probe registered");
            assert_eq!(
                registered.count, 3,
                "the census row declares the spawned thread count"
            );
            assert_eq!(
                observed,
                u64::try_from(registered.count).expect("thread count fits u64"),
                "live /proc comm histogram must census-match the registry: {histogram:?}"
            );
            parked.wait();
        });
    }
}
