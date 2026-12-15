"""Pool-updater surface retained for verification and shared cancellation.

The forward Python pool-run entry and its row-input/chunk doors are retired:
pools are driven by the Rust coordinator through the CLI. This package keeps
`verify_liquidity_map` (the on-chain spot check) and the shared `CancelHandle`
used by the retained Aave updater.

The re-exports are direct aliases of the `degenbot._ffi` functions/pyclasses,
never Python subclasses, so type identity holds at the FFI boundary.
"""

from degenbot._ffi.cancel import CancelHandle
from degenbot._ffi.pool import verify_liquidity_map

__all__ = [
    "CancelHandle",
    "verify_liquidity_map",
]
