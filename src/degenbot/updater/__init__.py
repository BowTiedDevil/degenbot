"""Pool-updater surface backed by the shared Rust coordinator.

`run_pool_update` drives every active exchange through the one coordinator with
one-shot (target ceiling) and continuous-follow policies; `verify_liquidity_map`
is the read-only on-chain spot check, and `CancelHandle` is shared with the
Aave updater. The re-exports are direct aliases of the `degenbot._ffi` functions
and pyclass, never Python subclasses, so type identity holds at the FFI boundary.

For `follow=True`, the binding installs a Unix SIGINT-to-cancel bridge around
the detached Rust loop, so Ctrl+C stops the run at the next safe boundary instead
of appearing stuck. The cancelled report is returned when the interpreter's
SIGINT handler returns normally (for example a handler that calls
`CancelHandle.cancel()`); with Python's default handler a `KeyboardInterrupt`
is raised after the run has stopped.
"""

from degenbot._ffi.cancel import CancelHandle
from degenbot._ffi.pool import run_pool_update, verify_liquidity_map

__all__ = [
    "CancelHandle",
    "run_pool_update",
    "verify_liquidity_map",
]
