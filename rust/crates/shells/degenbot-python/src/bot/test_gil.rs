//! Test-only helper for the GIL/`BotState` concurrency contract: the inversion
//! cycle where a sync FFI pymethod takes the `BotState` WRITE while holding the
//! GIL and parks behind a long-held READ guard whose reader then wants the GIL
//! — permanent inversion, every other thread frozen on the GIL.
//!
//! Rust-callable only (not exported to Python); gated on `auto-initialize`
//! like the integration tests that use it.
use super::PyBot;
use pyo3::prelude::*;
use std::thread;
use std::time::Duration;

/// Arm the inversion cycle around the real `unregister_pool` pymethod and
/// call it from a GIL-held thread.
///
/// Ordering (the inversion shape): the READER (fan-out shape) holds the
/// `BotState` read end FIRST; the writer (the pymethod, GIL-held by the
/// caller) then parks behind it. While parked, the reader wants the GIL
/// (`Python::attach`).
///
/// - Write taken GIL-held: the writer parks behind the read while
///   still holding the GIL; the reader's `attach` parks on that GIL ->
///   permanent inversion; the test's outer deadline fires.
/// - Write acquired via `py.detach`: the writer parks GIL-released,
///   the reader's attach proceeds, the reader drops the read, the write
///   completes.
///
/// Returns the holder's `JoinHandle` - join it OUTSIDE any GIL scope (the
/// holder's final `Python::attach` needs the GIL the caller still holds).
///
/// # Errors
///
/// Returns `Err` if the cycle's Python-side bookkeeping setup fails; the
/// concurrency behavior itself is asserted by the caller.
pub fn state_write_park_cycle(
    py: Python<'_>,
    bot: &PyBot,
    address: &str,
    read_hold_ms: u64,
) -> PyResult<std::thread::JoinHandle<()>> {
    let arc = bot.bot.state_arc();
    let (reads_tx, reads_rx) = std::sync::mpsc::channel();
    let holder = thread::spawn(move || {
        // T1-scan-exempt: pure-Rust test seam — this thread holds no GIL by
        // design; the cycle repro constructs the inversion deliberately.
        let guard = arc.read_at(degenbot_substrate::state_lock::LockSite::Python);
        let _ = reads_tx.send(());
        thread::sleep(Duration::from_millis(read_hold_ms));
        // The reader's next GIL touch (a Python-backed data source). Under
        // the GIL-held shape this is where the cycle closes forever.
        Python::attach(|_p| ());
        drop(guard);
    });
    // Ordering is observed, never slept through: the reader holds the read
    // guard before the writer is called.
    let _ = reads_rx.recv();
    let _ = bot.unregister_pool(py, address, None)?;
    Ok(holder)
}

/// The same cycle around `update_v3_pool` — the build_/register_/update_
/// pymethods carry the same GIL-held `state_arc().write()` shape this cycle
/// pins. GIL-held: the write parks behind the reader while holding the GIL;
/// inside `py.detach`: parks GIL-released.
///
/// # Errors
///
/// Returns `Err` if the cycle's Python-side bookkeeping setup fails; the
/// concurrency behavior itself is asserted by the caller.
pub fn update_v3_park_cycle(
    py: Python<'_>,
    bot: &PyBot,
    address: &str,
    read_hold_ms: u64,
) -> PyResult<std::thread::JoinHandle<()>> {
    let arc = bot.bot.state_arc();
    let (reads_tx, reads_rx) = std::sync::mpsc::channel();
    let holder = thread::spawn(move || {
        // T1-scan-exempt: pure-Rust test seam — this thread holds no GIL by
        // design; the cycle repro constructs the inversion deliberately.
        let guard = arc.read_at(degenbot_substrate::state_lock::LockSite::Python);
        let _ = reads_tx.send(());
        thread::sleep(Duration::from_millis(read_hold_ms));
        Python::attach(|_p| ());
        drop(guard);
    });
    let _ = reads_rx.recv();
    let builtins = py.import("builtins")?;
    let int = builtins.getattr("int")?;
    let spx: Bound<'_, PyAny> = int.call1((1u64,))?;
    let liq: Bound<'_, PyAny> = int.call1((0u64,))?;
    bot.update_v3_pool(py, address, &spx, &liq, 0, 0)?;
    Ok(holder)
}
