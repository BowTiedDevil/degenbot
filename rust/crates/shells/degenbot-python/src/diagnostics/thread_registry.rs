//! Thread-identity registry: maps each thread's std thread-id to its OS TID
//! (+ the last span it created), so a GIL-deadlock dump can be cross-
//! referenced against the /proc futex table.
//!
//! The registry fills passively: `PythonLogLayer::on_new_span` (present in
//! every registry stack) calls [`note_current_thread`] on the span-CREATING
//! thread. The watchdog (never GIL) calls [`dump_to_file`] on a confirmed
//! GIL-deadlock alarm, writing a `std-thread-id -> os_tid + last span` map joined
//! with every thread's /proc state + waited futex to a JSON file. Std
//! thread-ids are the same ids that appear as the `thread.id` span tag
//! on `OTel` spans (scrape from Jaeger to join a span to an OS TID).
use degenbot_core::op_error;
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

struct ThreadInfo {
    os_tid: u64,
    name: String,
    last_span: Option<String>,
    last_span_loc: Option<String>,
    last_span_ns: u128,
}

impl ThreadInfo {
    fn new() -> Self {
        Self {
            os_tid: read_os_tid(),
            name: std::thread::current()
                .name()
                .unwrap_or("<unnamed>")
                .to_string(),
            last_span: None,
            last_span_loc: None,
            last_span_ns: 0,
        }
    }
}

fn registry() -> &'static Mutex<HashMap<std::thread::ThreadId, ThreadInfo>> {
    static REGISTRY: OnceLock<Mutex<HashMap<std::thread::ThreadId, ThreadInfo>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

fn mono_ns() -> u128 {
    static T0: OnceLock<Instant> = OnceLock::new();
    T0.get_or_init(Instant::now).elapsed().as_nanos()
}

/// Read the calling thread's OS TID via `/proc/thread-self/stat` (no libc
/// dep; only hit on each thread's FIRST span, then cached).
fn read_os_tid() -> u64 {
    match std::fs::read_to_string("/proc/thread-self/stat") {
        Ok(s) => s
            .split_whitespace()
            .next()
            .and_then(|t| t.parse().ok())
            .unwrap_or(0),
        Err(_) => 0,
    }
}

/// Record `span_name` as the last span created by the CALLING thread.
/// Cheap: one map lookup; the /proc read happens once per thread lifetime.
pub(crate) fn note_current_thread(span_name: &str, span_loc: Option<&str>) {
    if span_name.is_empty() {
        return;
    }
    let tid = std::thread::current().id();
    let now = mono_ns();
    let mut map = match registry().lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };
    let entry = map.entry(tid).or_insert_with(ThreadInfo::new);
    entry.last_span = Some(span_name.to_string());
    if let Some(l) = span_loc {
        entry.last_span_loc = Some(l.to_string());
    }
    entry.last_span_ns = now;
}

/// Dump the thread registry + the /proc futex table to a JSON file. Returns
/// the path on success. Designed for the watchdog thread (never takes the
/// GIL; safe to call during a permanent GIL deadlock).
#[must_use]
pub fn dump_to_file() -> Option<std::path::PathBuf> {
    let pid = std::process::id();
    // typed schema key `state_lock.thread_registry_path`
    // (`DEGENBOT_THREAD_REGISTRY_PATH`; `{pid}` expands here at use time).
    let path = ::degenbot_config::holder::config()
        .state_lock
        .thread_registry_path
        .to_string_lossy()
        .replace("{pid}", &pid.to_string());
    #[cfg(feature = "bot")]
    let holds = degenbot_substrate::state_lock::dump_active_holds();
    #[cfg(not(feature = "bot"))]
    let holds = String::new();
    let holds = (!holds.is_empty()).then_some(holds.as_str());
    dump_to_path(std::path::Path::new(&path), holds)
}

/// Write the dump document to `path`, embedding `state_lock_holds` when
/// supplied. Split from [`dump_to_file`] so a test fixture can choose its own
/// path and hold-table text without touching the process environment.
fn dump_to_path(
    path: &std::path::Path,
    state_lock_holds: Option<&str>,
) -> Option<std::path::PathBuf> {
    let pid = std::process::id();
    let mut os_threads: Vec<serde_json::Value> = Vec::new();
    if let Ok(entries) = std::fs::read_dir("/proc/self/task") {
        for entry in entries.flatten() {
            let tid = entry.file_name().to_string_lossy().into_owned();
            let comm = std::fs::read(format!("/proc/self/task/{tid}/comm"))
                .ok()
                .map_or_default(|b| {
                    String::from_utf8_lossy(&b)
                        .trim_matches(|c| c == '\0' || c == '\n')
                        .to_string()
                });
            let state = std::fs::read_to_string(format!("/proc/self/task/{tid}/stat"))
                .ok()
                .and_then(|s| {
                    s.split_once(')')
                        .and_then(|(_, rest)| rest.trim_start().chars().next())
                })
                .unwrap_or('?');
            // syscall file: "NR ARG1 ARG2 ..." (202 = futex; ARG1 = addr)
            // when the thread is blocked in a syscall; empty when running.
            let (syscall_nr, futex_addr) =
                match std::fs::read_to_string(format!("/proc/self/task/{tid}/syscall")) {
                    Ok(s) => {
                        let mut it = s.split_whitespace();
                        match it.next().and_then(|t| t.parse::<u64>().ok()) {
                            Some(nr) => (Some(nr), it.next().map(str::to_string)),
                            None => (None, None),
                        }
                    }
                    Err(_) => (None, None),
                };
            os_threads.push(serde_json::json!({
                "os_tid": tid,
                "comm": comm,
                "state": state,
                "syscall_nr": syscall_nr,
                "futex_addr": futex_addr,
            }));
        }
    }

    let span_threads: Vec<serde_json::Value> = registry().lock().map_or_default(|map| {
        map.iter()
            .map(|(id, info)| {
                serde_json::json!({
                    "std_thread_id": format!("{id:?}"),
                    "os_tid": info.os_tid.to_string(),
                    "name": info.name,
                    "last_span": info.last_span,
                    "last_span_loc": info.last_span_loc,
                    "idle_ns": mono_ns().saturating_sub(info.last_span_ns),
                })
            })
            .collect()
    });

    // the futex the gil-probe thread itself is blocked on. During a
    // confirmed GIL deadlock every GIL waiter shares that address, and the
    // HOLDER is a thread NOT present in this table's futex waiters — naming
    // the address makes the waiter set (and the holder's absence) explicit.
    let likely_gil_futex = os_threads
        .iter()
        .find(|t| t["comm"] == "gil-probe")
        .and_then(|t| t["futex_addr"].as_str().map(str::to_owned));

    let mut doc = serde_json::json!({
        "pid": pid,
        "captured_at_ns": mono_ns(),
        "note": "std_thread_id matches the OTel span 'thread.id' tag; join os_threads (what each thread waits on) with span_threads (what each thread last did). likely_gil_futex = the futex the gil-probe thread waits on (GIL waiters share it; the GIL holder is NOT among the waiters).",
        "likely_gil_futex": likely_gil_futex,
        "os_threads": os_threads,
        "span_threads": span_threads,
    });
    if let Some(holds) = state_lock_holds {
        doc["state_lock_holds"] = serde_json::Value::String(holds.to_owned());
    }

    match serde_json::to_string(&doc) {
        Ok(s) => match std::fs::write(path, s) {
            Ok(()) => Some(path.to_path_buf()),
            Err(e) => {
                op_error!(domain = pump, error = %e, "dump write failed");
                None
            }
        },
        Err(e) => {
            op_error!(domain = pump, error = %e, "dump serialize failed");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A per-test dump path, so no two tests share one output file.
    fn fixture_path(name: &str) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!(
            "degenbot-thread-registry-{name}-{}.json",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        path
    }

    #[test]
    #[expect(clippy::unwrap_used, clippy::expect_used)]
    fn note_then_dump_captures_the_calling_thread() {
        note_current_thread("test.span", Some("tests.rs:42"));
        let map = registry().lock().unwrap();
        let entry = map
            .get(&std::thread::current().id())
            .expect("the calling thread must be registered");
        assert_eq!(entry.last_span.as_deref(), Some("test.span"));
        assert_eq!(entry.last_span_loc.as_deref(), Some("tests.rs:42"));
        // /proc read must work in this environment (CI = Linux);
        // off-Linux the fallback is 0.
        if std::env::consts::OS == "linux" {
            assert!(entry.os_tid > 0, "os_tid must be non-zero on Linux");
        }
    }

    /// The dump names the actual futex a `gil-probe` thread is parked on —
    /// phantom-reader forensics without gdb.
    #[test]
    #[expect(clippy::expect_used, clippy::unwrap_used)]
    fn dump_names_gil_futex() {
        let path = fixture_path("futex");
        let dump_json = || {
            let written = dump_to_path(&path, None).expect("dump writes");
            std::fs::read_to_string(&written).expect("dump readable")
        };
        note_current_thread("test.span", Some("tests.rs:7"));

        let release =
            std::sync::Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let probe = {
            let release = std::sync::Arc::clone(&release);
            std::thread::Builder::new()
                .name("gil-probe".to_string())
                .spawn(move || {
                    let _ = ready_tx.send(());
                    let (lock, condvar) = &*release;
                    let mut released = lock.lock().unwrap();
                    while !*released {
                        released = condvar.wait(released).unwrap();
                    }
                })
                .expect("spawn gil-probe")
        };
        ready_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("gil-probe started");

        // Poll for the parked probe's /proc futex entry rather than asserting
        // only that the JSON key exists (the key is always emitted).
        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        let (doc, observed_futex) = loop {
            let doc = dump_json();
            let parsed: serde_json::Value = serde_json::from_str(&doc).expect("dump is valid JSON");
            let futex = parsed
                .get("likely_gil_futex")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string);
            if futex.is_some() || Instant::now() >= deadline {
                break (doc, futex);
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        {
            let (lock, condvar) = &*release;
            *lock.lock().unwrap() = true;
            condvar.notify_all();
        }
        probe.join().expect("gil-probe joined");

        #[cfg(target_os = "linux")]
        assert!(
            observed_futex
                .as_deref()
                .is_some_and(|value| !value.is_empty()),
            "dump must name the parked gil-probe futex; got: {doc}"
        );
        #[cfg(not(target_os = "linux"))]
        assert!(
            doc.contains("likely_gil_futex"),
            "dump must carry the likely GIL futex key; got: {doc}"
        );
        let _ = std::fs::remove_file(&path);
    }

    /// The `bot` feature embeds the caller-supplied `StateLock` hold table
    /// verbatim — a deterministic fixture, independent of the ambient
    /// `DEGENBOT_STATE_LOCK_DIAG` environment.
    #[cfg(feature = "bot")]
    #[test]
    #[expect(clippy::expect_used)]
    fn dump_embeds_the_state_lock_hold_table() {
        let path = fixture_path("holds");
        let holds = "state-lock active read holds:
  lock 0x1: 1 active read(s)";
        let written = dump_to_path(&path, Some(holds)).expect("dump writes");
        let doc = std::fs::read_to_string(&written).expect("dump readable");
        let parsed: serde_json::Value = serde_json::from_str(&doc).expect("dump is valid JSON");
        assert_eq!(
            parsed["state_lock_holds"],
            serde_json::json!(holds),
            "the dump embeds the StateLock hold table verbatim"
        );
        let _ = std::fs::remove_file(&path);
    }
}
