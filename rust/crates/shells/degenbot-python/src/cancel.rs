//! `degenbot._ffi.cancel.CancelHandle` — the cooperative cancel flag for the
//! long-running updater run loops (`run_pool_update` / `run_aave_update`).
//!
//! The cancel flag is a generic primitive (an `Arc<AtomicBool>`-backed
//! handle), NOT pool-specific: the pool and Aave updater seams reuse it
//! without a `pool` feature dependency. Registered on the
//! `degenbot._ffi.cancel` submodule (declarative `#[pymodule]` below, gated
//! on `any(feature = "pool", feature = "aave-updater")` in the parent) so
//! the `from degenbot._ffi.cancel import CancelHandle` import path is stable
//! regardless of which updater features are enabled.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use pyo3::prelude::*;

/// `degenbot._ffi.cancel.CancelHandle` — the cooperative cancel flag for the
/// long-running updater loops (`run_pool_update` / `run_aave_update`).
///
/// Construct up front; pass to `run_pool_update` or `run_aave_update`. The
/// pool continuous-follow entry installs a process SIGINT-to-cancel bridge for
/// the detached run (a Python signal handler cannot execute while the GIL is
/// detached inside Rust), so Ctrl+C sets this flag at the next safe boundary.
/// A caller-installed `signal.SIGINT` handler may also call `.cancel()`; Python's
/// own handler runs when control returns to Python, so a handler that wants the
/// cancelled report returned must not raise `KeyboardInterrupt`. The loop polls
/// the flag between chunks (NOT mid-chunk) so a cancel never breaks the chunk's
/// atomicity — the in-flight chunk completes (commit or rollback) before the run
/// returns, the committed chunks stay durable.
///
/// This is preferred over a module-level `set_cancel()` accessor (a
/// `OnceLock<Arc<AtomicBool>>`): the handle is per-run (no global mutable
/// state, no race between concurrent runs, no stale global stuck "set" after
/// a run), + Python owns the lifetime (drop after the run). Mirrors the
/// `Arc<AtomicBool>` the updater cores take.
#[pyclass(name = "CancelHandle", module = "degenbot._ffi.cancel")]
pub struct CancelHandle {
    /// The shared flag the chunk loop polls between chunks. `Arc`-cloned into
    /// the core call (`run_aave_update` take
    /// `Arc<AtomicBool>`).
    pub(crate) flag: Arc<AtomicBool>,
}

#[pymethods]
impl CancelHandle {
    /// Construct a fresh cancel handle (flag initially `false`).
    #[new]
    fn new() -> Self {
        Self {
            flag: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Request cancellation. Honored at the next chunk boundary (after the
    /// current chunk completes atomically). Idempotent.
    fn cancel(&self) {
        self.flag.store(true, Ordering::Release);
    }

    /// Whether cancellation was requested. Useful for tests + for a CLI
    /// driver that wants to observe whether its own SIGINT handler fired.
    fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::Acquire)
    }

    /// Reset the flag to `false` (reuse the handle for a fresh run).
    /// Not normally needed (construct a fresh handle per run), but offered
    /// for the test harness + the "run, observe, re-run" CLI shell.
    fn reset(&self) {
        self.flag.store(false, Ordering::Release);
    }
}

impl Default for CancelHandle {
    fn default() -> Self {
        Self::new()
    }
}

/// The `degenbot._ffi.cancel` Python submodule (declarative `#[pymodule]`),
/// carrying the shared [`CancelHandle`] pyclass, registered by the parent
/// under `any(feature = "pool", feature = "aave-updater")` — whichever
/// updater seam is enabled needs the class registered.
#[pymodule(submodule)]
#[pyo3(module = "degenbot._ffi")]
pub mod cancel {
    #[pymodule_export]
    use super::CancelHandle;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `CancelHandle` round-trips: fresh → not cancelled; after `cancel()` →
    /// cancelled; after `reset()` → not. (No Python needed — pure Rust state.)
    #[test]
    fn cancel_handle_round_trip() {
        let h = CancelHandle::new();
        assert!(!h.is_cancelled());
        h.cancel();
        assert!(h.is_cancelled());
        h.reset();
        assert!(!h.is_cancelled());
    }
}
