//! GIL-release contract test for the `subscribe`/`resume` pump-init seam.
//!
//! Both `PumpState::subscribe` and `PumpState::resume` run a
//! `runtime.block_on(...)` while holding the calling (asyncio main) thread's
//! GIL — the handshake (~12s, one block time) and the snapshot→WS backfill
//! (tens of seconds, ~168k logs) show up as `gil-probe` "GIL held" acquires of
//! 16.6s / 8.4s / 5.0s in the 240s example run.
//! The `block_on` is wrapped in `py.detach(|| { ... })`. This test pins the
//! contract: while a `block_on` future parks, a parallel OS thread's
//! `Python::attach` MUST complete (it would block indefinitely if the calling
//! thread held the GIL without yielding). The futures are pure Rust async (no
//! GIL needed to complete) so `detach` is safe - no re-entry deadlock.

#![cfg(feature = "auto-initialize")]
#![expect(clippy::unwrap_used, clippy::expect_used, clippy::unnecessary_wraps)]

use pyo3::prelude::*;
use std::cell::RefCell;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

/// Bounded wait for the probe's GIL acquire. A `detach` that never runs must
/// fail this test by name, well inside nextest's 20s per-test timeout.
const PROBE_WAIT_MS: u64 = 2_000;
const PROBE_TIMEOUT: Duration = Duration::from_millis(PROBE_WAIT_MS);

thread_local! {
    /// The probe's signal channel, installed by the test and waited on INSIDE the
    /// detached span, so the probe's acquire window is the whole detached region
    /// rather than the parking future's 200 ms.
    static PROBE_ATTACHED: RefCell<Option<mpsc::Receiver<()>>> = const { RefCell::new(None) };
}

/// A `#[pyfunction]` mirroring the `subscribe`/`resume` shape: a
/// synchronous pyo3 call that runs `runtime.block_on(...)` wrapped in
/// `py.detach(...)`. A parallel thread can acquire the GIL while the future
/// parks, proving the GIL was released across the `block_on`.
#[pyfunction]
#[pyo3(signature = (park_ms, wait_ms))]
fn gil_released_block_on(py: Python<'_>, park_ms: u64, wait_ms: u64) -> PyResult<bool> {
    // Phase-check / PyErr construction happen GIL-held (before detach).
    // The long parking future is pure Rust async - no GIL needed to complete.
    let attached = py.detach(|| {
        let _parked = degenbot_core::runtime::get_runtime().block_on(async move {
            tokio::time::sleep(Duration::from_millis(park_ms)).await;
            park_ms
        });
        // The wait belongs to the detached span (PyO3's own detach test waits on
        // a barrier here): a probe slower to schedule than the park still proves
        // the GIL was released, instead of failing on wall-clock luck.
        PROBE_ATTACHED
            .with(|slot| slot.borrow_mut().take())
            .expect("the test installed no probe channel")
            .recv_timeout(Duration::from_millis(wait_ms))
            .is_ok()
    });
    Ok(attached)
}

#[test]
fn test_detach_releases_gil_during_block_on() {
    // The probe signals only from INSIDE its own `Python::attach` scope, and the
    // main thread sends `start` while it already holds the GIL - so the signal
    // can only arrive inside the detached span `gil_released_block_on` opens (the
    // 200 ms park and the bounded wait that follows it, still detached). A
    // `detach` that never released the GIL leaves the probe unable to attach, and
    // the seam's bounded wait expires into the named failure instead of
    // deadlocking (PyO3's own barrier variant of this test hangs in that case).
    let (start_tx, start_rx) = mpsc::channel::<()>();
    let (attached_tx, attached_rx) = mpsc::channel::<()>();
    PROBE_ATTACHED.with(|slot| *slot.borrow_mut() = Some(attached_rx));

    let probe = thread::spawn(move || {
        start_rx
            .recv_timeout(PROBE_TIMEOUT)
            .expect("main thread never started the probe");
        Python::attach(|py| {
            // Touching the interpreter proves we acquired the GIL mid-detach.
            let _ = py.None();
            let _ = attached_tx.send(());
        });
    });

    let attached_during_detach = Python::attach(|py| {
        // Run the pyo3 function on the main GIL thread, mirroring how
        // `subscribe`/`resume` are called from the asyncio main thread.
        start_tx
            .send(())
            .expect("probe thread exited before it started");
        gil_released_block_on(py, 200, PROBE_WAIT_MS).unwrap()
    });

    probe.join().expect("probe thread panicked");
    assert!(
        attached_during_detach,
        "GIL was NOT released during block_on: the probe's `Python::attach` did \
         not complete within {PROBE_WAIT_MS}ms of the detached span while the main \
         thread held the GIL - `detach` (PyO3 0.29; `allow_threads` pre-0.29) is \
         missing from the pump-init block_on seam (the subscribe/resume GIL stall)"
    );
}

#[pymodule]
fn gil_release_contract(_py: Python<'_>, _m: &Bound<'_, PyModule>) -> PyResult<()> {
    Ok(())
}
